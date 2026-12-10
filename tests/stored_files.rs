//! Files stored with providers: uploads, retrieval, deletion, events and the fake.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{FileDeleted, FileStored, StoringFile};
use laravel_ai::files::Document;
use laravel_ai::stored_files::{FakeFileResponse, FileResponse};
use laravel_ai::{AiServiceProvider, Files};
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

fn path(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[laravel::test(app = create)]
async fn openai_stores_files_for_user_data(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake().with("api.openai.com/v1/files", json!({ "id": "file-abc" }));

    let stored = Files::put_from_path(path("report.pdf"), None, None, None).await?;

    assert_eq!(stored.id(), "file-abc");
    http.assert_sent(|request| {
        request.has_file("file", "report.pdf")
            && request.files()[0].content_type() == "application/pdf"
            && request.data() == json!({ "purpose": "user_data" })
    });
    events.assert_dispatched::<StoringFile>();
    events.assert_dispatched_where::<FileStored>(|event| event.response.id == "file-abc");
    Ok(())
}

#[laravel::test(app = create)]
async fn anthropic_and_gemini_store_get_and_delete_files(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake()
        .with(
            "api.anthropic.com/v1/files/file%2F1",
            json!({ "id": "file/1", "mime_type": "text/plain" }),
        )
        .with("api.anthropic.com/v1/files", json!({ "id": "file_01" }))
        .with(
            "generativelanguage.googleapis.com/upload/v1beta/files",
            json!({ "file": { "name": "files/abc" } }),
        )
        .with(
            "generativelanguage.googleapis.com/v1beta/files/abc",
            json!({ "name": "files/abc", "mimeType": "text/plain" }),
        );

    let anthropic = Files::put_content("Hello", Some("text/plain"), Some("hello.txt"), Some("anthropic")).await?;
    let fetched = Files::get("file/1", Some("anthropic")).await?;
    let gemini = Document::from_string("Hi", None)
        .named("hi.txt")
        .put(None, None, Some("gemini"))
        .await?;
    let record = Files::get("files/abc", Some("gemini")).await?;
    Files::delete("abc", Some("gemini")).await?;

    assert_eq!(anthropic.id(), "file_01");
    assert_eq!(fetched.mime_type(), Some("text/plain"));
    assert_eq!(gemini.id(), "files/abc");
    assert_eq!(record.id, "files/abc");
    http.assert_sent(|request| {
        request.url().contains("api.anthropic.com") && request.header("anthropic-beta") == Some("files-api-2025-04-14")
    });
    http.assert_sent(|request| request.data()["file[display_name]"] == "hi.txt");
    events.assert_dispatched_where::<FileDeleted>(|event| event.file_id == "abc" && event.provider == "gemini");
    Ok(())
}

#[laravel::test(app = create)]
async fn resource_ids_are_checked(_app: Application) {
    let error = Files::get("..", None).await.unwrap_err();
    assert_eq!(error.to_string(), "[..] is not a valid provider resource ID.");
}

#[laravel::test(app = create)]
async fn files_are_faked(_app: Application) -> laravel::Result<()> {
    let _fake = Files::fake([
        FakeFileResponse::from("first"),
        FakeFileResponse::from(FileResponse::new("custom", Some("application/pdf"), None)),
    ]);

    let stored = Files::put_content("Hello", None, Some("hello.txt"), None).await?;
    let first = Files::get("file_1", None).await?;
    let second = Files::get("file_2", None).await?;
    let third = Files::get("file_3", None).await?;
    Files::delete("file_1", None).await?;

    assert_eq!(stored.id(), Files::fake_id("hello.txt"));
    assert_eq!(first.content.as_deref(), Some("first"));
    assert_eq!(second.id, "custom");
    assert_eq!(third.content.as_deref(), Some("fake-content"));
    Files::assert_stored(|file| file.name.as_deref() == Some("hello.txt"));
    Files::assert_not_stored(|file| file.name.as_deref() == Some("other.txt"));
    Files::assert_deleted("file_1");
    Files::assert_deleted(|id: &str| id.starts_with("file_"));
    Files::assert_not_deleted("file_2");

    let _strict = Files::fake(Vec::<String>::new()).prevent_stray_operations(true);
    let error = Files::get("x", None).await.unwrap_err();
    assert_eq!(error.to_string(), "Attempted file retrieval without a fake response.");
    Ok(())
}

#[test]
fn fake_ids_are_md5_like_php() {
    assert_eq!(
        Files::fake_id("hello.txt"),
        "fake_file_2e54144ba487ae25d03a3caba233da71"
    );
}
