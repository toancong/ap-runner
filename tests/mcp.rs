//! Tools of a Laravel MCP server, called by an agent.
#![cfg(feature = "mcp")]

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::mcp::McpServerTool;
use laravel_ai::schema::JsonSchema as AiSchema;
use laravel_ai::{Agent, AiServiceProvider, Tool, Tools};
use laravel_mcp::schema::{JsonSchema, Properties};
use laravel_mcp::{Reply, Request, Response};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct CurrentWeatherTool;

impl laravel_mcp::Tool for CurrentWeatherTool {
    fn description(&self) -> String {
        "Gets the current weather.".into()
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![
            ("city".into(), schema.string().description("The city.").required()),
            ("days".into(), schema.integer()),
        ]
    }

    async fn handle(&self, request: Request) -> laravel::Result<Reply> {
        let city = request
            .get("city")
            .and_then(|city| city.as_str())
            .unwrap_or_default()
            .to_owned();
        if city == "Atlantis" {
            return Ok(Response::error("Unknown city.").into());
        }
        Ok(Response::text(format!("Sunny in {city}")).into())
    }
}

struct StructuredTool;

impl laravel_mcp::Tool for StructuredTool {
    async fn handle(&self, _request: Request) -> laravel::Result<Reply> {
        Ok(Response::structured(json!({ "temperature": 18, "url": "https://example.com/a/b" })).into())
    }
}

#[test]
fn the_tool_keeps_its_name_description_and_schema() {
    let tool = McpServerTool::new(CurrentWeatherTool);

    assert_eq!(tool.name(), "current-weather-tool");
    assert_eq!(tool.description(), "Gets the current weather.");
    let schema = AiSchema.object(tool.schema(&AiSchema)).to_value();
    assert_eq!(
        schema,
        json!({
            "type": "object",
            "properties": { "city": { "description": "The city.", "type": "string" }, "days": { "type": "integer" } },
            "required": ["city"],
        })
    );
}

struct Forecaster;

impl Agent for Forecaster {
    fn instructions(&self) -> String {
        "Forecast.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(McpServerTool::new(CurrentWeatherTool));
        tools.add(McpServerTool::new(StructuredTool));
    }
}

fn call(name: &str, arguments: &str) -> serde_json::Value {
    json!({
        "status": "completed",
        "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": name, "arguments": arguments }],
        "usage": {},
    })
}

fn text(text: &str) -> serde_json::Value {
    json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }], "usage": {} })
}

#[laravel::test(app = create)]
async fn agents_call_mcp_server_tools(_app: Application) -> laravel::Result<()> {
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(call("current-weather-tool", "{\"city\":\"Baku\"}"))
            .push(text("Done."))
            .push(call("current-weather-tool", "{\"city\":\"Atlantis\"}"))
            .push(text("Done."))
            .push(call("structured-tool", "{}"))
            .push(text("Done.")),
    );

    let sunny = Forecaster.prompt("Weather?").await?;
    let unknown = Forecaster.prompt("Weather?").await?;
    let structured = Forecaster.prompt("Weather?").await?;

    assert_eq!(sunny.steps[0].tool_results[0].result, "Sunny in Baku");
    assert_eq!(unknown.steps[0].tool_results[0].result, "MCP tool error: Unknown city.");
    assert_eq!(
        structured.steps[0].tool_results[0].result,
        "{\"temperature\":18,\"url\":\"https://example.com/a/b\"}"
    );
    Ok(())
}

mod remote {
    use std::sync::{Arc, Mutex};

    use futures_util::future::BoxFuture;
    use laravel_ai::mcp::McpTool;
    use laravel_ai::schema::JsonSchema as AiSchema;
    use laravel_ai::{Request, Tool};
    use laravel_mcp::client::{Client, Transport};
    use serde_json::{Map, Value, json};

    /// Answers `initialize`, `tools/list` and `tools/call` from a script.
    /// The queued answers, the last call's params and the call results to give.
    type Script = (Vec<String>, Option<Value>, Vec<Value>);

    #[derive(Clone)]
    struct Scripted(Arc<Mutex<Script>>);

    impl Transport for Scripted {
        fn connect(&mut self) -> BoxFuture<'_, laravel::Result<()>> {
            Box::pin(async { Ok(()) })
        }

        fn disconnect(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }

        fn send(&mut self, message: String, _headers: Vec<(String, String)>) -> BoxFuture<'_, laravel::Result<()>> {
            let frame: Value = serde_json::from_str(&message).unwrap();
            let mut state = self.0.lock().unwrap();
            if frame["method"] == "server/discover" {
                state.0.push(json!({ "jsonrpc": "2.0", "id": frame["id"], "error": { "code": -32601, "message": "Method not found." } }).to_string());
            } else if frame["method"] == "initialize" {
                state.0.push(json!({ "jsonrpc": "2.0", "id": frame["id"], "result": { "protocolVersion": "2025-11-25", "capabilities": {}, "serverInfo": { "name": "Remote", "version": "1" } } }).to_string());
            } else if frame["method"] == "tools/list" {
                state.0.push(json!({ "jsonrpc": "2.0", "id": frame["id"], "result": { "tools": [{
                    "name": "lookup",
                    "title": "Look up",
                    "inputSchema": { "type": "object", "properties": { "query": { "type": "string" }, "kind": { "const": "issue" } }, "required": ["query"] },
                }] } }).to_string());
            } else if frame["method"] == "tools/call" {
                state.1 = Some(frame["params"].clone());
                let result = state.2.remove(0);
                state
                    .0
                    .push(json!({ "jsonrpc": "2.0", "id": frame["id"], "result": result }).to_string());
            }
            Box::pin(async { Ok(()) })
        }

        fn receive(&mut self) -> BoxFuture<'_, laravel::Result<String>> {
            let message = self.0.lock().unwrap().0.remove(0);
            Box::pin(async move { Ok(message) })
        }

        fn set_timeout_seconds(&mut self, _seconds: f64) {}

        fn recipe(&self) -> Map<String, Value> {
            Map::new()
        }
    }

    #[laravel::test]
    async fn remote_tools_are_prefixed_normalized_and_called() -> laravel::Result<()> {
        let results = vec![
            json!({ "content": [{ "type": "text", "text": "Found 2." }], "isError": false }),
            json!({ "content": [], "isError": false, "structuredContent": { "count": 2 } }),
            json!({ "content": [{ "type": "text", "text": "No access." }], "isError": true }),
        ];
        let transport = Scripted(Arc::new(Mutex::new((Vec::new(), None, results))));
        let client = Client::new(transport.clone(), None);
        let tool = McpTool::all(client.tools(None, None).await?).remove(0);

        assert_eq!(tool.name(), "mcp_tools_lookup");
        assert_eq!(tool.description(), "Look up");
        assert_eq!(
            AiSchema.object(tool.schema(&AiSchema)).to_value(),
            json!({ "type": "object", "properties": { "query": { "type": "string" }, "kind": { "enum": ["issue"], "type": "string" } }, "required": ["query"] })
        );

        let mut arguments = Map::new();
        arguments.insert("query".into(), json!("bugs"));
        assert_eq!(tool.handle(Request::new(arguments)).await?, "Found 2.");
        assert_eq!(
            transport.0.lock().unwrap().1.clone().unwrap(),
            json!({ "name": "lookup", "arguments": { "query": "bugs" } })
        );
        assert_eq!(tool.handle(Request::new(Map::new())).await?, "{\"count\":2}");
        assert_eq!(
            tool.handle(Request::new(Map::new())).await?,
            "MCP tool error: No access."
        );
        Ok(())
    }
}
