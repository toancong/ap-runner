//! The package's tools: agents as tools, similarity search with reranking, and file storage.

use laravel::testing::prelude::*;
use laravel_ai::builtin_tools::{AgentTool, FileStorage, RerankBy, SimilaritySearch};
use laravel_ai::reranking::{FakeRerankingResponse, RankedDocument};
use laravel_ai::{Agent, AiServiceProvider, Request, Reranking, Tool};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn request(arguments: serde_json::Value) -> Request {
    Request::new(arguments.as_object().cloned().unwrap_or_else(Map::new))
}

struct Researcher;

impl Agent for Researcher {
    fn instructions(&self) -> String {
        "Research.".into()
    }
}

struct Writer;

impl Agent for Writer {
    fn instructions(&self) -> String {
        "Write.".into()
    }

    fn tool_name(&self) -> Option<String> {
        Some("copywriter".into())
    }

    fn tool_description(&self) -> Option<String> {
        Some("Writes copy.".into())
    }
}

#[laravel::test(app = create)]
async fn agents_act_as_tools(_app: Application) -> laravel::Result<()> {
    let _fake = Researcher::fake(["Found three sources."]);

    let tool = AgentTool::new(Researcher);
    assert_eq!(tool.name(), "Researcher");
    assert!(
        tool.description()
            .starts_with("Delegates a task to the Researcher sub-agent")
    );
    assert_eq!(
        tool.handle(request(json!({ "task": "Find sources" }))).await?,
        "Found three sources."
    );

    let named = AgentTool::new(Writer);
    assert_eq!(named.name(), "copywriter");
    assert_eq!(named.description(), "Writes copy.");
    Ok(())
}

#[laravel::test(app = create)]
async fn similarity_search_returns_reranked_results(_app: Application) -> laravel::Result<()> {
    let _fake = Reranking::fake([FakeRerankingResponse::from(vec![RankedDocument {
        index: 1,
        document: "b".into(),
        score: 1.0,
    }])]);
    let search = SimilaritySearch::using(|query: String| async move {
        Ok(vec![
            json!({ "title": "First", "query": query }),
            json!({ "title": "Second", "query": query }),
        ])
    })
    .rerank(RerankBy::Field("title".into()), Some(1));

    let result = search.handle(request(json!({ "query": "rust" }))).await?;

    assert_eq!(
        result,
        "Relevant results found. They are listed below in order of relevance:\n\n[\n    {\n        \"title\": \"Second\",\n        \"query\": \"rust\"\n    }\n]"
    );
    Reranking::assert_reranked(|prompt| prompt.documents == ["First", "Second"]);

    let empty = SimilaritySearch::using(|_query: String| async { Ok(Vec::new()) });
    assert_eq!(
        empty.handle(request(json!({ "query": "x" }))).await?,
        "No relevant results found."
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn file_storage_tools_work_on_a_disk(_app: Application) -> laravel::Result<()> {
    laravel::storage::fake("local")?;
    let tools = FileStorage::all(Some("local"));
    assert_eq!(
        tools.names(),
        [
            "ListFiles",
            "ReadFile",
            "FileExists",
            "GetFileMetadata",
            "GetFileUrl",
            "WriteFile",
            "DeleteFile",
            "CopyFile",
            "MoveFile"
        ]
    );

    let write = laravel_ai::builtin_tools::WriteFile(Some("local".into()));
    let read = laravel_ai::builtin_tools::ReadFile(Some("local".into()));
    let list = laravel_ai::builtin_tools::ListFiles(Some("local".into()));
    let copy = laravel_ai::builtin_tools::CopyFile(Some("local".into()));
    let delete = laravel_ai::builtin_tools::DeleteFile(Some("local".into()));

    assert_eq!(
        write
            .handle(request(json!({ "path": "notes/a.txt", "contents": "hello" })))
            .await?,
        "Wrote 5 bytes to [notes/a.txt]."
    );
    assert_eq!(read.handle(request(json!({ "path": "notes/a.txt" }))).await?, "hello");
    assert_eq!(
        copy.handle(request(json!({ "from": "notes/a.txt", "to": "notes/b.txt" })))
            .await?,
        "Copied [notes/a.txt] to [notes/b.txt]."
    );
    let listed: serde_json::Value = serde_json::from_str(
        &list
            .handle(request(json!({ "path": "notes", "recursive": false })))
            .await?,
    )?;
    let mut files: Vec<&str> = listed["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|file| file.as_str())
        .collect();
    files.sort_unstable();
    assert_eq!(files, ["notes/a.txt", "notes/b.txt"]);
    assert_eq!(listed["path"], "notes");
    assert_eq!(
        delete.handle(request(json!({ "path": "notes/b.txt" }))).await?,
        "Deleted [notes/b.txt]."
    );
    assert_eq!(
        read.handle(request(json!({ "path": "missing.txt" }))).await?,
        "File [missing.txt] does not exist."
    );
    Ok(())
}
