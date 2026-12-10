//! Azure OpenAI: the Responses API on the resource's `/openai/v1`, with deployments as models.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Embeddings, Files, Image, Request, Tool, Tools};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("AZURE_OPENAI_API_KEY", "azure-key"),
            ("AZURE_OPENAI_URL", "https://rivervo.openai.azure.com/"),
            ("AZURE_OPENAI_DEPLOYMENT", "chat-prod"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct Lookup;

impl Tool for Lookup {
    fn description(&self) -> String {
        "Looks up an order.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Ok("found".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("id".into(), schema.string().required())]
    }

    fn strict(&self) -> bool {
        true
    }
}

struct Support;

impl Agent for Support {
    fn instructions(&self) -> String {
        "Help.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("azure".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Lookup);
    }
}

#[laravel::test(app = create)]
async fn azure_uses_the_deployment_and_api_key(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "rivervo.openai.azure.com/openai/v1/responses",
        json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Hi" }] }], "usage": {} }),
    );

    let response = Support.prompt("Hello").await?;

    assert_eq!(response.text, "Hi");
    http.assert_sent(|request| {
        request.header("api-key") == Some("azure-key")
            && request.header("authorization").is_none()
            && request.data()["model"] == "chat-prod"
            && request.data()["tools"][0]
                == json!({
                    "type": "function",
                    "name": "Lookup",
                    "description": "Looks up an order.",
                    "parameters": { "type": "object", "properties": { "id": { "type": "string" } }, "required": ["id"] },
                })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn azure_embeddings_images_and_files(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "rivervo.openai.azure.com/openai/v1/embeddings",
            json!({ "data": [{ "index": 0, "embedding": [0.1] }] }),
        )
        .with(
            "rivervo.openai.azure.com/openai/v1/images/generations",
            json!({ "data": [{ "b64_json": "cG5n" }] }),
        )
        .with(
            "rivervo.openai.azure.com/openai/v1/files",
            json!({ "id": "assistant-file" }),
        );

    Embeddings::for_inputs(["hi"]).provider("azure").dimensions(1).await?;
    Image::of("A cat")?.provider("azure").model("dall-e-3").await?;
    Files::put_content("text", Some("text/plain"), Some("a.txt"), Some("azure")).await?;
    let editing = Image::of("Edit")?
        .attachments([laravel_ai::files::Image::from_base64("cG5n", Some("image/png"))])
        .provider("azure")
        .await
        .unwrap_err();

    http.assert_sent(|request| {
        request.url().ends_with("/embeddings") && request.data()["model"] == "text-embedding-3-small"
    });
    http.assert_sent(|request| {
        request.url().ends_with("/images/generations")
            && request.data()["moderation"] == "low"
            && request.data().get("response_format").is_none()
    });
    http.assert_sent(|request| request.url().ends_with("/files") && request.data()["purpose"] == "assistants");
    assert_eq!(editing.to_string(), "Azure OpenAI does not support image editing.");
    Ok(())
}
