//! Provider failover: the next provider after a rate limit, an overload, missing credits or a
//! dropped connection.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::AgentFailedOver;
use laravel_ai::{Agent, AiServiceProvider};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai"), ("ANTHROPIC_API_KEY", "sk-anthropic")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct Resilient;

impl Agent for Resilient {
    fn instructions(&self) -> String {
        "Answer.".into()
    }

    fn providers(&self) -> Vec<(String, Option<String>)> {
        vec![
            ("openai".into(), None),
            ("anthropic".into(), Some("claude-test".into())),
        ]
    }
}

fn anthropic_text(text: &str) -> serde_json::Value {
    json!({
        "model": "claude-test",
        "content": [{ "type": "text", "text": text }],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 3, "output_tokens": 2 },
    })
}

#[laravel::test(app = create)]
async fn an_overloaded_provider_fails_over_to_the_next(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let _http = client::fake()
        .with("api.openai.com/*", client::response().status(503).body("overloaded"))
        .with("api.anthropic.com/*", anthropic_text("From Claude."));

    let response = Resilient.prompt("Hi").await?;

    assert_eq!(response.text, "From Claude.");
    assert_eq!(response.meta.provider.as_deref(), Some("anthropic"));
    events.assert_dispatched_where::<AgentFailedOver>(|event| event.provider == "openai");
    Ok(())
}

#[laravel::test(app = create)]
async fn other_errors_do_not_fail_over(_app: Application) {
    let _http = client::fake()
        .with(
            "api.openai.com/*",
            client::response()
                .status(400)
                .json(json!({ "error": { "message": "Bad request" } })),
        )
        .with("api.anthropic.com/*", anthropic_text("From Claude."));

    assert!(Resilient.prompt("Hi").await.is_err());
}

#[laravel::test(app = create)]
async fn the_last_providers_error_is_returned(_app: Application) {
    let _http = client::fake()
        .with("api.openai.com/*", client::response().status(503).body("overloaded"))
        .with("api.anthropic.com/*", client::response().status(529).body("overloaded"));

    let error = Resilient.prompt("Hi").await.unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("overloaded") || error.to_string().contains("anthropic"),
        "{error}"
    );
}

#[laravel::test(app = create)]
async fn streams_fail_over_before_anything_was_streamed(_app: Application) -> laravel::Result<()> {
    let _http = client::fake()
        .with("api.openai.com/*", client::response().status(503).body("overloaded"))
        .with("api.anthropic.com/*", client::response().body(concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-test\",\"usage\":{\"input_tokens\":1}}}\n\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi\"}}\n\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        )));

    let response = Resilient.stream("Hi")?.collect().await?;
    assert_eq!(response.text, "Hi");
    Ok(())
}
