//! Ollama: the `api/chat` API, NDJSON streaming, and `api/embed`.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::files::Image;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Embeddings, Request, StreamEventKind, Tool, Tools};
use serde_json::{Map, Value, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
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

struct Local;

impl Agent for Local {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("ollama".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }

    fn temperature(&self) -> Option<f64> {
        Some(0.5)
    }

    fn max_tokens(&self) -> Option<u32> {
        Some(100)
    }

    fn provider_options(&self, _driver: &str) -> Map<String, Value> {
        let mut options = Map::new();
        options.insert("keep_alive".into(), json!("5m"));
        options.insert("num_ctx".into(), json!(4096));
        options
    }
}

struct Structured;

impl Agent for Structured {
    fn instructions(&self) -> String {
        String::new()
    }

    fn provider(&self) -> Option<String> {
        Some("ollama".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("score".into(), schema.integer().required())])
    }
}

#[laravel::test(app = create)]
async fn a_tool_call_step(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "localhost:11434/api/chat",
        client::sequence()
            .push(client::response().json(json!({
                "model": "qwen3.5:4b",
                "message": { "role": "assistant", "content": "", "thinking": "Need weather.", "tool_calls": [{ "function": { "name": "Weather", "arguments": { "city": "Baku" } } }] },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 9,
                "eval_count": 3,
            })))
            .push(client::response().json(json!({
                "model": "qwen3.5:4b",
                "message": { "role": "assistant", "content": "Sunny." },
                "done": true,
                "done_reason": "stop",
                "prompt_eval_count": 12,
                "eval_count": 2,
                "prompt_eval_cached_count": 8,
            }))),
    );

    let response = Local.prompt("Weather in Baku?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(
        response.steps[0].finish_reason,
        laravel_ai::data::FinishReason::ToolCalls
    );
    assert_eq!(response.steps[0].reasoning, "Need weather.");
    assert_eq!(response.steps[1].usage.cache_read_input_tokens, Some(8));
    assert_eq!(response.usage.input_tokens, 21);
    http.assert_sent(|request| {
        request.header("authorization").is_none()
            && request.data()
                == json!({
                    "model": "qwen3.5:4b",
                    "messages": [
                        { "role": "system", "content": "Be brief." },
                        { "role": "user", "content": "Weather in Baku?" },
                    ],
                    "stream": false,
                    "tools": [{ "type": "function", "function": {
                        "name": "Weather",
                        "description": "Weather.",
                        "parameters": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] },
                    } }],
                    "keep_alive": "5m",
                    "options": { "temperature": 0.5, "num_predict": 100, "num_ctx": 4096 },
                })
    });
    http.assert_sent(|request| {
        let messages = &request.data()["messages"];
        messages[2] == json!({ "role": "assistant", "content": "", "tool_calls": [{ "function": { "name": "Weather", "arguments": { "city": "Baku" } } }] })
            && messages[3] == json!({ "role": "tool", "tool_name": "Weather", "content": "Sunny" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn structured_output_uses_format_and_images_are_base64(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "localhost:11434/api/chat",
        json!({ "model": "qwen3.5:4b", "message": { "content": "{\"score\":3}" }, "done": true, "done_reason": "stop" }),
    );

    let response = Structured
        .prompt("Rate it")
        .attachments([Image::from_base64("aGk=", Some("image/png"))])
        .await?;
    let error = Structured
        .prompt("Rate it")
        .attachments([Image::from_url("https://example.com/cat.jpg")])
        .await
        .unwrap_err();

    assert_eq!(
        response.structured.as_ref().map(|data| data["score"].clone()),
        Some(json!(3))
    );
    assert_eq!(
        error.to_string(),
        "Ollama does not support remote image URLs. Use a local or base64 image instead."
    );
    http.assert_sent(|request| {
        let data = request.data();
        data["format"] == json!({ "type": "object", "properties": { "score": { "type": "integer" } }, "required": ["score"], "additionalProperties": false })
            && data["messages"][0]["content"]
                .as_str()
                .is_some_and(|content| content.starts_with("You MUST respond EXCLUSIVELY"))
            && data["messages"][1] == json!({ "role": "user", "content": "Rate it", "images": ["aGk="] })
            && data.get("options").is_none()
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn errors_in_the_body_fail(_app: Application) {
    let _http = client::fake().with("localhost:11434/api/chat", json!({ "error": "model not found" }));

    let error = Structured.prompt("Hi").await.unwrap_err();

    assert_eq!(error.to_string(), "Ollama Error: model not found");
}

#[laravel::test(app = create)]
async fn an_ndjson_stream(_app: Application) -> laravel::Result<()> {
    let first = [
        r#"{"model":"qwen3.5:4b","message":{"role":"assistant","content":"","thinking":"Hm."},"done":false}"#,
        r#"{"model":"qwen3.5:4b","message":{"role":"assistant","content":"","tool_calls":[{"function":{"name":"Weather","arguments":{"city":"Baku"}}}]},"done":false}"#,
        r#"{"model":"qwen3.5:4b","message":{"role":"assistant","content":""},"done":true,"done_reason":"stop","prompt_eval_count":5,"eval_count":2}"#,
    ]
    .join("\n");
    let second = [
        r#"{"model":"qwen3.5:4b","message":{"content":"Sun"},"done":false}"#,
        r#"{"model":"qwen3.5:4b","message":{"content":"ny."},"done":true,"done_reason":"stop"}"#,
    ]
    .join("\n");
    let http = client::fake().with(
        "localhost:11434/api/chat",
        client::sequence()
            .push(
                client::response()
                    .body(first)
                    .header("Content-Type", "application/x-ndjson"),
            )
            .push(
                client::response()
                    .body(second)
                    .header("Content-Type", "application/x-ndjson"),
            ),
    );

    let mut stream = Local.stream("Weather?")?;
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        kinds.push(event?.kind);
    }

    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, StreamEventKind::ReasoningDelta { delta, .. } if delta == "Hm."))
    );
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, StreamEventKind::ReasoningEnd { .. }))
    );
    assert!(kinds.iter().any(|kind| matches!(kind, StreamEventKind::ToolCall { tool_call } if tool_call.arguments["city"] == "Baku" && tool_call.result_id.is_none())));
    let text: String = kinds
        .iter()
        .filter_map(|kind| match kind {
            StreamEventKind::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Sunny.");
    http.assert_sent(|request| request.data()["stream"] == true);
    Ok(())
}

#[laravel::test(app = create)]
async fn embeddings_use_api_embed(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "localhost:11434/api/embed",
        json!({ "model": "nomic-embed-text", "embeddings": [[0.5, 0.25], [0.1, 0.2]], "prompt_eval_count": 4 }),
    );

    let embeddings = Embeddings::for_inputs(["one", "two"]).provider("ollama").await?;

    assert_eq!(embeddings.embeddings, vec![vec![0.5, 0.25], vec![0.1, 0.2]]);
    assert_eq!(embeddings.usage.input_tokens, 4);
    http.assert_sent(|request| request.data() == json!({ "model": "nomic-embed-text", "input": ["one", "two"] }));
    Ok(())
}
