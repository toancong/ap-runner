//! Groq: Chat Completions with built-in tools, streaming with executed tools, and Whisper.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::provider_tools::{CodeExecution, WebSearch};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Request, StreamEventKind, Tool, Tools, Transcription};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("GROQ_API_KEY", "gsk-key")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct Weather;

impl Tool for Weather {
    fn description(&self) -> String {
        "Weather.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Ok("Sunny".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("city".into(), schema.string().required())]
    }
}

struct Researcher;

impl Agent for Researcher {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("groq".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
        let mut options = Map::new();
        options.insert("search_context_size".into(), json!("low"));
        tools.provider(WebSearch::new().with_provider_options(options));
        tools.provider(CodeExecution::new());
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("answer".into(), schema.string().required())])
    }
}

struct Plain;

impl Agent for Plain {
    fn instructions(&self) -> String {
        "Answer.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("groq".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("answer".into(), schema.string().required())])
    }
}

struct Chatty;

impl Agent for Chatty {
    fn instructions(&self) -> String {
        String::new()
    }

    fn provider(&self) -> Option<String> {
        Some("groq".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

#[laravel::test(app = create)]
async fn a_tool_call_step_with_built_in_tools_and_an_inline_schema(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.groq.com/openai/v1/chat/completions",
        client::sequence()
            .push(client::response().json(json!({
                "model": "openai/gpt-oss-120b",
                "choices": [{ "finish_reason": "tool_calls", "message": {
                    "reasoning": "Look it up.",
                    "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }],
                } }],
                "usage": { "prompt_tokens": 9, "completion_tokens": 3, "completion_tokens_details": { "reasoning_tokens": 2 } },
            })))
            .push(client::response().json(json!({
                "model": "openai/gpt-oss-120b",
                "choices": [{ "finish_reason": "stop", "message": { "content": "{\"answer\":\"Sunny\"}" } }],
            }))),
    );

    let response = Researcher.prompt("Weather in Baku?").await?;

    assert_eq!(
        response.structured.as_ref().map(|data| data["answer"].clone()),
        Some(json!("Sunny"))
    );
    assert_eq!(response.steps[0].usage.reasoning_tokens, Some(2));
    http.assert_sent(|request| {
        let data = request.data();
        request.header("authorization") == Some("Bearer gsk-key")
            && data["model"] == "openai/gpt-oss-120b"
            && data["tool_choice"] == "auto"
            && data["tools"]
                == json!([
                    { "type": "function", "function": {
                        "name": "Weather",
                        "description": "Weather.",
                        "parameters": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"], "additionalProperties": false },
                    } },
                    { "type": "browser_search", "search_context_size": "low" },
                    { "type": "code_interpreter" },
                ])
            && data.get("response_format").is_none()
            && data["messages"][0]["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("Be brief.\n\nYou MUST respond EXCLUSIVELY"))
    });
    http.assert_sent(|request| {
        let messages = &request.data()["messages"];
        messages[2]["tool_calls"][0]["id"] == "call_1"
            && messages[2].get("reasoning").is_none()
            && messages[3] == json!({ "role": "tool", "tool_call_id": "call_1", "content": "Sunny" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn without_tools_the_schema_is_a_response_format(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.groq.com/openai/v1/chat/completions",
        json!({ "model": "openai/gpt-oss-120b", "choices": [{ "finish_reason": "stop", "message": { "content": "{\"answer\":\"Hi\"}", "reasoning": "Simple." } }] }),
    );

    Plain.prompt("Hi").await?;

    http.assert_sent(|request| {
        let data = request.data();
        data["messages"][0] == json!({ "role": "system", "content": "Answer." })
            && data["response_format"]["type"] == "json_schema"
            && data["response_format"]["json_schema"]["name"] == "schema_definition"
            && data["response_format"]["json_schema"]["strict"] == false
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn flex_capacity_errors_are_overloads(_app: Application) {
    let _http = client::fake().with(
        "api.groq.com/openai/v1/chat/completions",
        client::response()
            .status(498)
            .json(json!({ "error": { "message": "Capacity exceeded." } })),
    );

    let error = Chatty.prompt("Hi").await.unwrap_err();

    assert_eq!(error.to_string(), "AI provider [groq] is overloaded.");
}

#[laravel::test(app = create)]
async fn a_stream_with_executed_tools(_app: Application) -> laravel::Result<()> {
    let sse = [
        r#"{"model":"openai/gpt-oss-120b","choices":[{"delta":{"reasoning":"Searching."}}]}"#,
        r#"{"choices":[{"delta":{"executed_tools":[{"index":0,"type":"search","arguments":"{}"}]}}]}"#,
        r#"{"choices":[{"delta":{"executed_tools":[{"index":0,"type":"search","output":"Found."}]}}]}"#,
        r#"{"choices":[{"delta":{"content":"Sunny."},"finish_reason":"stop"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#,
        "[DONE]",
    ]
    .iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>();
    let http = client::fake().with(
        "api.groq.com/openai/v1/chat/completions",
        client::response().body(sse).header("Content-Type", "text/event-stream"),
    );

    let mut stream = Chatty.stream("Weather?")?;
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        kinds.push(event?.kind);
    }

    let tools: Vec<(String, String, String)> = kinds
        .iter()
        .filter_map(|kind| match kind {
            StreamEventKind::ProviderTool {
                item_id,
                tool_type,
                status,
                provider,
                ..
            } => {
                assert_eq!(provider, "groq");
                Some((item_id.clone(), tool_type.clone(), status.clone()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        tools,
        [
            ("0".into(), "search".into(), "in_progress".into()),
            ("0".into(), "search".into(), "completed".into()),
        ]
    );
    let reasoning_end = kinds
        .iter()
        .position(|kind| matches!(kind, StreamEventKind::ReasoningEnd { .. }));
    let first_tool = kinds
        .iter()
        .position(|kind| matches!(kind, StreamEventKind::ProviderTool { .. }));
    assert!(reasoning_end.is_some() && reasoning_end < first_tool);
    http.assert_sent(|request| request.data()["stream_options"] == json!({ "include_usage": true }));
    Ok(())
}

#[laravel::test(app = create)]
async fn transcriptions_are_verbose_json_and_never_diarized(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.groq.com/openai/v1/audio/transcriptions",
        json!({ "text": "Hello", "duration": 2.5, "segments": [{ "text": "Hello", "start": 0.0, "end": 2.5 }] }),
    );

    let transcription = Transcription::from_base64("SUQz", Some("audio/mpeg"))
        .language("en")
        .provider("groq")
        .await?;
    let error = Transcription::from_base64("SUQz", Some("audio/mpeg"))
        .diarize(true)
        .provider("groq")
        .await
        .unwrap_err();

    assert_eq!(transcription.text, "Hello");
    assert_eq!(transcription.segments[0].end_seconds, 2.5);
    assert_eq!(transcription.usage.audio_seconds, Some(2.5));
    assert_eq!(transcription.usage.text.input_tokens, 0);
    assert_eq!(
        error.to_string(),
        "Groq does not support diarized transcription. Use the ElevenLabs, Mistral, or Gemini provider for diarization."
    );
    http.assert_sent(|request| {
        request.header("authorization") == Some("Bearer gsk-key")
            && request.data()
                == json!({ "model": "whisper-large-v3-turbo", "language": "en", "response_format": "verbose_json" })
            && request.has_file("file", "audio.mp3")
    });
    Ok(())
}
