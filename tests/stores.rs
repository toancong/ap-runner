//! Vector stores: OpenAI and Gemini requests, events and the fake.

use futures_util::TryStreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{FileAddedToStore, StoreCreated, StoreDeleted};
use laravel_ai::files::Document;
use laravel_ai::stores::{StoreDocument, StoreDocumentStatus};
use laravel_ai::{AiServiceProvider, Files, Stores};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai"), ("GEMINI_API_KEY", "gemini-key")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
async fn openai_vector_stores(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake()
        .with(
            "api.openai.com/v1/vector_stores/vs_1/files/file-9",
            json!({ "deleted": true }),
        )
        .with(
            "api.openai.com/v1/vector_stores/vs_1/files*",
            client::sequence()
                .push(client::response().json(json!({ "id": "file-9" })))
                .push(client::response().json(json!({
                    "data": [{ "id": "file-9", "status": "completed", "attributes": { "team": "a" } }],
                    "has_more": false,
                    "last_id": "file-9",
                }))),
        )
        .with(
            "api.openai.com/v1/vector_stores/vs_1",
            json!({
                "id": "vs_1", "name": "Docs", "status": "completed",
                "file_counts": { "completed": 2, "in_progress": 1, "failed": 0 },
            }),
        )
        .with("api.openai.com/v1/vector_stores", json!({ "id": "vs_1" }));

    let store = Stores::create(
        "Docs",
        Some("Manuals"),
        vec!["file-1".into()],
        Some(std::time::Duration::from_secs(3 * 86_400)),
        None,
    )
    .await?;
    let mut metadata = Map::new();
    metadata.insert("team".into(), json!("a"));
    let added = store.add("file-9", metadata).await?;
    let documents: Vec<StoreDocument> = store.documents().try_collect().await?;
    let removed = store.remove(&added, false).await?;

    assert_eq!(store.id, "vs_1");
    assert_eq!(store.file_counts.pending, 1);
    assert!(store.ready);
    assert_eq!(added.id, "file-9");
    assert_eq!(documents[0].status, Some(StoreDocumentStatus::Completed));
    assert_eq!(documents[0].metadata["team"], "a");
    assert!(removed);
    http.assert_sent(|request| {
        request.data()
            == json!({
                "name": "Docs",
                "metadata": { "description": "Manuals" },
                "file_ids": ["file-1"],
                "expires_after": { "anchor": "last_active_at", "days": 3 },
            })
    });
    events.assert_dispatched_where::<StoreCreated>(|event| event.store.id == "vs_1");
    events.assert_dispatched_where::<FileAddedToStore>(|event| event.document_id == "file-9");
    Ok(())
}

#[laravel::test(app = create)]
async fn gemini_file_search_stores(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "generativelanguage.googleapis.com/v1beta/fileSearchStores/abc:importFile",
            json!({ "name": "operations/1", "done": true, "response": { "documentName": "fileSearchStores/abc/documents/doc-1" } }),
        )
        .with("generativelanguage.googleapis.com/v1beta/fileSearchStores/abc/documents/doc-1*", json!({}))
        .with("generativelanguage.googleapis.com/v1beta/fileSearchStores/abc", json!({
            "name": "fileSearchStores/abc", "displayName": "Docs", "activeDocumentsCount": 4,
        }))
        .with("generativelanguage.googleapis.com/v1beta/fileSearchStores", json!({ "name": "fileSearchStores/abc" }));

    let store = Stores::create("Docs", None, Vec::new(), None, Some("gemini")).await?;
    let added = store.add("files/xyz", Map::new()).await?;
    let removed = store.remove("doc-1", false).await?;

    assert_eq!(store.id, "fileSearchStores/abc");
    assert_eq!(store.file_counts.completed, 4);
    assert_eq!(added.id, "doc-1");
    assert!(removed);
    http.assert_sent(|request| request.data() == json!({ "fileName": "files/xyz" }));
    http.assert_sent(|request| request.url().ends_with("documents/doc-1?force=true"));
    Ok(())
}

#[laravel::test(app = create)]
async fn stores_are_faked(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let _fake = Stores::fake(["Named store"], true);

    let fetched = Stores::get("vs_x", None).await?;
    let store = Stores::create("Knowledge", None, Vec::new(), None, None).await?;
    store
        .add(Document::from_string("Text", None).named("notes.txt"), Map::new())
        .await?;
    let documents: Vec<StoreDocument> = store.documents().try_collect().await?;
    store.remove(documents[0].id.as_str(), true).await?;
    Stores::delete(&store.id, None).await?;

    assert_eq!(fetched.name.as_deref(), Some("Named store"));
    assert_eq!(store.id, Stores::fake_id("Knowledge"));
    assert_eq!(documents[0].id, Files::fake_id("notes.txt"));
    Stores::assert_created("Knowledge");
    Stores::assert_created(|creation: &laravel_ai::stores::StoreCreation| creation.description.is_none());
    Stores::assert_not_created("Other");
    store.assert_added("notes.txt");
    store.assert_removed("notes.txt");
    Files::assert_stored(|file| file.name.as_deref() == Some("notes.txt"));
    Files::assert_deleted(Files::fake_id("notes.txt"));
    Stores::assert_deleted(store.id.as_str());
    events.assert_dispatched_where::<StoreDeleted>(|event| event.store_id == store.id);
    Ok(())
}
