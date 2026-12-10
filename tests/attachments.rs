//! Attachments in prompts, as each provider receives them.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::files::{Document, Image};
use laravel_ai::{Agent, AiServiceProvider};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("OPENAI_API_KEY", "sk-openai"),
            ("ANTHROPIC_API_KEY", "sk-anthropic"),
            ("GEMINI_API_KEY", "gemini-key"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct Analyst;

impl Agent for Analyst {
    fn instructions(&self) -> String {
        "Describe it.".into()
    }
}

fn path(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[laravel::test(app = create)]
async fn openai_gets_input_images_and_files(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "A chart." }] }], "usage": {} }),
    );

    Analyst
        .prompt("What is this?")
        .attachments([
            Image::from_path(path("photo.png")),
            Image::from_url("https://example.com/cat.jpg"),
            Document::from_path(path("report.pdf")),
            Document::from_id("file_123"),
        ])
        .await?;

    http.assert_sent(|request| {
        let content = &request.data()["input"][1]["content"];
        content[0] == json!({ "type": "input_text", "text": "What is this?" })
            && content[1]["type"] == "input_image"
            && content[1]["image_url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/png;base64,"))
            && content[2] == json!({ "type": "input_image", "image_url": "https://example.com/cat.jpg" })
            && content[3]["type"] == "input_file"
            && content[3]["filename"] == "document.pdf"
            && content[3]["file_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("data:application/pdf;base64,"))
            && content[4] == json!({ "type": "input_file", "file_id": "file_123" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn anthropic_gets_attachments_before_the_text(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.anthropic.com/v1/messages",
        json!({ "content": [{ "type": "text", "text": "Ok" }], "stop_reason": "end_turn", "usage": {} }),
    );

    Analyst
        .prompt("Summarize")
        .provider("anthropic")
        .attachments([
            Document::from_string("Quarterly numbers", None).named("Q3"),
            Image::from_url("https://example.com/a.png"),
        ])
        .await?;

    http.assert_sent(|request| {
        let content = &request.data()["messages"][0]["content"];
        content[0] == json!({ "type": "document", "source": { "type": "text", "media_type": "text/plain", "data": "Quarterly numbers" }, "title": "Q3" })
            && content[1] == json!({ "type": "image", "source": { "type": "url", "url": "https://example.com/a.png" } })
            && content[2] == json!({ "type": "text", "text": "Summarize" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn gemini_gets_inlined_parts(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "generativelanguage.googleapis.com/v1beta/interactions",
        json!({ "status": "completed", "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": "Ok" }] }] }),
    );

    Analyst
        .prompt("")
        .provider("gemini")
        .attachments([Image::from_path(path("photo.png"))])
        .await?;

    http.assert_sent(|request| {
        let content = &request.data()["input"][0]["content"];
        content.as_array().is_some_and(|parts| parts.len() == 1)
            && content[0]["type"] == "image"
            && content[0]["mime_type"] == "image/png"
    });
    Ok(())
}
