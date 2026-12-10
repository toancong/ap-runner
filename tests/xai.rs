//! xAI: the Responses API at api.x.ai, its tools, images and key errors.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::provider_tools::{CodeExecution, WebSearch};
use laravel_ai::{Agent, AiServiceProvider, Image, Tools};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("XAI_API_KEY", "xai-key")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct Grok;

impl Agent for Grok {
    fn instructions(&self) -> String {
        "Answer.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("xai".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.provider(WebSearch::new().allow(["x.com"]).max(2));
        tools.provider(CodeExecution::new());
    }
}

#[laravel::test(app = create)]
async fn xai_prompts_with_its_tools(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.x.ai/v1/responses",
        json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Yes." }] }], "usage": {} }),
    );

    let response = Grok.prompt("Is it?").await?;

    assert_eq!(response.text, "Yes.");
    http.assert_sent(|request| {
        request.header("authorization") == Some("Bearer xai-key")
            && request.data()["model"] == "grok-4.7"
            && request.data()["tools"]
                == json!([
                    { "type": "web_search", "allowed_domains": ["x.com"] },
                    { "type": "code_interpreter" },
                ])
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn a_wrong_key_is_an_invalid_key_error(_app: Application) {
    let _http = client::fake().with(
        "api.x.ai/*",
        client::response().status(400).json(
            json!({ "code": "Client specified an invalid argument", "error": "Incorrect API key provided: xa***ey." }),
        ),
    );

    let error = Grok.prompt("Hi").await.unwrap_err();

    assert!(
        matches!(
            error.downcast_ref::<laravel_ai::AiError>(),
            Some(laravel_ai::AiError::InvalidApiKey { .. })
        ),
        "{error}"
    );
}

#[laravel::test(app = create)]
async fn xai_generates_images(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.x.ai/v1/images/generations",
        json!({ "data": [{ "b64_json": "anBn" }] }),
    );

    let response = Image::of("A rocket")?
        .landscape()
        .quality("high")
        .provider("xai")
        .await?;

    assert_eq!(response.first_image()?.mime(), "image/jpeg");
    http.assert_sent(|request| {
        request.data()
            == json!({ "model": "grok-imagine-image-2.0", "prompt": "A rocket", "response_format": "b64_json", "aspect_ratio": "3:2", "resolution": "2k" })
    });
    Ok(())
}
