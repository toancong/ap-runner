//! Cohere's v2 Chat API.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Request, StreamEventKind, Tool, Tools};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("COHERE_API_KEY", "co-key")])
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

struct Command;

impl Agent for Command {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("cohere".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

#[laravel::test(app = create)]
async fn cohere_chats_with_tools(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.cohere.com/v2/chat",
        client::sequence()
            .push(client::response().json(json!({
                "message": { "role": "assistant", "tool_calls": [{ "id": "c1", "type": "function", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }] },
                "finish_reason": "TOOL_CALL",
                "usage": { "tokens": { "input_tokens": 5, "output_tokens": 2 } },
            })))
            .push(client::response().json(json!({
                "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": "Easy." }, { "type": "text", "text": "Sunny." }] },
                "finish_reason": "COMPLETE",
                "usage": { "tokens": { "input_tokens": 8, "output_tokens": 1 } },
            }))),
    );

    let response = Command.prompt("Weather?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.usage.input_tokens, 13);
    http.assert_sent(|request| {
        request.header("authorization") == Some("Bearer co-key")
            && request.data()["model"] == "command-a-03-2025"
            && request.data()["tools"][0]["function"]["name"] == "Weather"
            && request.data()["messages"][0] == json!({ "role": "system", "content": "Be brief." })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn cohere_streams(_app: Application) -> laravel::Result<()> {
    let sse = [
        r#"{"type":"message-start"}"#,
        r#"{"type":"content-delta","index":0,"delta":{"message":{"content":{"text":"Hel"}}}}"#,
        r#"{"type":"content-delta","index":0,"delta":{"message":{"content":{"text":"lo"}}}}"#,
        r#"{"type":"message-end","delta":{"finish_reason":"COMPLETE","usage":{"tokens":{"input_tokens":3,"output_tokens":2}}}}"#,
    ]
    .iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>();
    let _http = client::fake().with(
        "api.cohere.com/v2/chat",
        client::response().body(sse).header("Content-Type", "text/event-stream"),
    );

    let mut stream = Command.stream("Hi")?;
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        if let StreamEventKind::TextDelta { delta, .. } = event?.kind {
            text.push_str(&delta);
        }
    }

    assert_eq!(text, "Hello");
    Ok(())
}
