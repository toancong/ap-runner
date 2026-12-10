//! The openai-compatible provider: Chat Completions, streaming, embeddings and transcriptions.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{
    Agent, AiServiceProvider, Embeddings, ProviderConfig, Request, StreamEventKind, Tool, Tools, Transcription,
};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let ai = config.section_mut::<laravel_ai::AiConfig>();
            ai.providers.insert(
                "local".into(),
                ProviderConfig::new("openai-compatible")
                    .url("http://localhost:1234/v1/")
                    .key("local-key")
                    .option("models", json!({ "text": { "default": "llama-4" }, "embeddings": { "default": "nomic", "dimensions": 0 }, "transcription": { "default": "whisper" } })),
            );
            ai.providers.insert("bare".into(), ProviderConfig::new("openai-compatible").url("http://localhost:9999/v1"));
        })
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

struct Local(&'static str);

impl Agent for Local {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some(self.0.into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

#[laravel::test(app = create)]
async fn chat_completions_with_tools(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "localhost:1234/v1/chat/completions",
        client::sequence()
            .push(client::response().json(json!({
                "model": "llama-4",
                "choices": [{ "finish_reason": "stop", "message": { "content": null, "tool_calls": [{ "id": "call_1", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }] } }],
                "usage": { "prompt_tokens": 9, "completion_tokens": 3 },
            })))
            .push(client::response().json(json!({
                "model": "llama-4",
                "choices": [{ "finish_reason": "stop", "message": { "content": "Sunny.", "reasoning_content": "Checked." } }],
                "usage": { "prompt_tokens": 12, "completion_tokens": 2 },
            }))),
    );

    let response = Local("local").prompt("Weather in Baku?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.steps.len(), 2);
    assert_eq!(response.usage.input_tokens, 21);
    http.assert_sent(|request| {
        let data = request.data();
        request.header("authorization") == Some("Bearer local-key")
            && data["model"] == "llama-4"
            && data["messages"][0] == json!({ "role": "system", "content": "Be brief." })
            && data["tools"][0]["function"]["name"] == "Weather"
            && data["tool_choice"] == "auto"
    });
    http.assert_sent(|request| {
        let messages = &request.data()["messages"];
        messages[2]["tool_calls"][0]["function"]["arguments"] == "{\"city\":\"Baku\"}"
            && messages[3] == json!({ "role": "tool", "tool_call_id": "call_1", "content": "Sunny" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn chat_completions_stream(_app: Application) -> laravel::Result<()> {
    let sse = [
        r#"{"model":"llama-4","choices":[{"delta":{"reasoning_content":"Hm."}}]}"#,
        r#"{"choices":[{"delta":{"content":"Hel"}}]}"#,
        r#"{"choices":[{"delta":{"content":"lo"},"finish_reason":"stop"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#,
        "[DONE]",
    ]
    .iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>();
    let http = client::fake().with(
        "localhost:1234/v1/chat/completions",
        client::response().body(sse).header("Content-Type", "text/event-stream"),
    );

    let mut stream = Local("local").stream("Hi")?;
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        kinds.push(event?.kind);
    }

    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, StreamEventKind::ReasoningDelta { delta, .. } if delta == "Hm."))
    );
    let text: String = kinds
        .iter()
        .filter_map(|kind| match kind {
            StreamEventKind::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hello");
    http.assert_sent(|request| request.data()["stream"] == true);
    Ok(())
}

#[laravel::test(app = create)]
async fn a_default_model_is_required(_app: Application) {
    let _http = client::fake();

    let error = Local("bare").prompt("Hi").await.unwrap_err();

    assert_eq!(
        error.to_string(),
        "The [bare] openai-compatible provider requires a default text model. Set [models.text.default] in its configuration or pass a model explicitly."
    );
}

#[laravel::test(app = create)]
async fn embeddings_and_transcriptions(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "localhost:1234/v1/embeddings",
            json!({ "data": [{ "embedding": [0.5, 0.25] }], "usage": { "prompt_tokens": 3 } }),
        )
        .with(
            "localhost:1234/v1/audio/transcriptions",
            json!({ "text": "Hello", "usage": { "prompt_tokens": 7 } }),
        );

    let embeddings = Embeddings::for_inputs(["hi"]).provider("local").await?;
    let transcription = Transcription::from_base64("SUQz", Some("audio/mpeg"))
        .provider("local")
        .await?;

    assert_eq!(embeddings.embeddings, vec![vec![0.5, 0.25]]);
    assert_eq!(transcription.text, "Hello");
    assert_eq!(transcription.usage.text.input_tokens, 7);
    http.assert_sent(|request| request.data() == json!({ "model": "nomic", "input": ["hi"] }));
    http.assert_sent(|request| request.data()["model"] == "whisper" && request.has_file("file", "audio.mp3"));
    Ok(())
}
