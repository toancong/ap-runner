//! Tools the provider runs: how OpenAI, Anthropic and Gemini receive them.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::provider_tools::{CodeExecution, FileSearch, ToolSearch, WebFetch, WebSearch};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Request, Tool, Tools};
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
}

struct Researcher(&'static str);

impl Agent for Researcher {
    fn instructions(&self) -> String {
        "Research.".into()
    }

    fn provider(&self) -> Option<String> {
        Some(self.0.into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.provider(
            WebSearch::new()
                .max(3)
                .allow(["laravel.com"])
                .location(Some("Baku"), None, Some("AZ")),
        );
        if self.0 != "openai" {
            tools.provider(WebFetch::new());
        }
        tools.provider(CodeExecution::new());
        if self.0 == "gemini" {
            tools.provider(FileSearch::new(["fileSearchStores/docs"]).where_using(|query| {
                query.where_("team", "billing").where_in("year", [2025, 2026]);
            }));
        }
        if self.0 == "anthropic" {
            let mut deferred = Tools::new();
            deferred.add(Lookup);
            tools.provider(ToolSearch::new(deferred, Some("bm25")).unwrap());
        }
    }
}

fn text_reply() -> client::FakeResponse {
    client::response().json(json!({}))
}

#[laravel::test(app = create)]
async fn openai_gets_web_search_and_code_interpreter(_app: Application) {
    let http = client::fake().with("*", text_reply());

    let _ = Researcher("openai").prompt("Find it").await;

    http.assert_sent(|request| {
        let tools = &request.data()["tools"];
        tools[0]
            == json!({
                "type": "web_search",
                "filters": { "allowed_domains": ["laravel.com"] },
                "user_location": { "type": "approximate", "city": "Baku", "country": "AZ" },
            })
            && tools[1] == json!({ "type": "code_interpreter", "container": { "type": "auto" } })
    });
}

#[laravel::test(app = create)]
async fn anthropic_gets_server_tools_and_tool_search(_app: Application) {
    let http = client::fake().with("*", text_reply());

    let _ = Researcher("anthropic").prompt("Find it").await;

    http.assert_sent(|request| {
        let tools = request.data()["tools"].as_array().cloned().unwrap_or_default();
        tools
            .iter()
            .any(|tool| tool["name"] == "Lookup" && tool["defer_loading"] == true)
            && tools.contains(&json!({
                "type": "web_search_20250305",
                "name": "web_search",
                "max_uses": 3,
                "allowed_domains": ["laravel.com"],
                "user_location": { "type": "approximate", "city": "Baku", "country": "AZ" },
            }))
            && tools.contains(&json!({ "type": "web_fetch_20250910", "name": "web_fetch" }))
            && tools.contains(&json!({ "type": "code_execution_20260120", "name": "code_execution" }))
            && tools.contains(&json!({ "type": "tool_search_tool_bm25_20251119", "name": "tool_search_tool_bm25" }))
    });
}

#[laravel::test(app = create)]
async fn gemini_gets_its_tools_and_metadata_filters(_app: Application) {
    let http = client::fake().with("*", text_reply());

    let _ = Researcher("gemini").prompt("Find it").await;

    http.assert_sent(|request| {
        request.data()["tools"]
            == json!([
                { "type": "google_search" },
                { "type": "url_context" },
                { "type": "code_execution" },
                {
                    "type": "file_search",
                    "file_search_store_names": ["fileSearchStores/docs"],
                    "metadata_filter": "(team=\"billing\") AND (year=2025 OR year=2026)",
                },
            ])
    });
}

struct Fetcher;

impl Agent for Fetcher {
    fn instructions(&self) -> String {
        "Fetch.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.provider(WebFetch::new());
    }
}

#[laravel::test(app = create)]
async fn unsupported_provider_tools_are_left_out(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("*", text_reply());

    Fetcher.prompt("Fetch it").await?;

    http.assert_sent(|request| request.data().get("tools").is_none_or(|tools| tools == &json!([])));
    assert_eq!(
        ToolSearch::new(Tools::new(), Some("fuzzy")).unwrap_err().to_string(),
        "Invalid tool search strategy [fuzzy]. Supported strategies: regex, bm25."
    );
    Ok(())
}
