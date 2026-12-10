//! MCP tools given to an agent: the tools of an MCP server your application serves
//! (`Laravel\Ai\Tools\McpServerTool`) and the tools of another MCP server, reached through the
//! MCP client (`Laravel\Ai\Tools\McpTool`).
//!
//! Needs the `mcp` feature.
//!
//! ```ignore
//! use laravel_ai::mcp::{McpServerTool, McpTool};
//!
//! fn tools(&self, tools: &mut Tools) {
//!     tools.add(McpServerTool::new(CurrentWeatherTool));
//! }
//!
//! // The tools of a remote server, listed before the agent runs.
//! let github = laravel_mcp::client::client("github").await?;
//! let remote = McpTool::all(github.client().tools(None, None).await?);
//! ```

use futures_util::StreamExt;
use laravel_mcp::{Reply, Response};
use serde_json::Value;

use crate::schema::{JsonSchema, Properties, Type};
use crate::tools::{Request, Tool};

/// A [`laravel_mcp::Tool`] the agent may call: `McpServerTool`.
pub struct McpServerTool<T> {
    tool: T,
}

impl<T: laravel_mcp::Tool> McpServerTool<T> {
    /// Wraps the MCP server's tool.
    pub const fn new(tool: T) -> Self {
        Self { tool }
    }

    /// The MCP tool.
    pub const fn tool(&self) -> &T {
        &self.tool
    }
}

impl<T: laravel_mcp::Tool> Tool for McpServerTool<T> {
    fn name(&self) -> String {
        self.tool.name()
    }

    fn description(&self) -> String {
        self.tool.description()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let reply = self
            .tool
            .handle(laravel_mcp::Request::new(request.all().clone(), None))
            .await?;
        convert_reply(reply).await
    }

    fn schema(&self, _schema: &JsonSchema) -> Properties {
        let properties = self.tool.schema(&laravel_mcp::schema::JsonSchema);
        let object = laravel_mcp::schema::JsonSchema.object(properties).to_value();
        Type::from_value(&object)
            .map(|object| object.properties().clone())
            .unwrap_or_default()
    }
}

/// `convertResponse()`.
async fn convert_reply(reply: Reply) -> laravel::Result<String> {
    let responses = match reply {
        Reply::Factory(factory) => {
            if let Some(structured) = factory.structured_content().filter(|content| !content.is_empty()) {
                return Ok(json(structured));
            }
            factory.responses().to_vec()
        }
        Reply::Response(response) => vec![response],
        Reply::Responses(responses) => responses,
        Reply::Stream(mut stream) => {
            let mut responses = Vec::new();
            while let Some(reply) = stream.next().await {
                match reply? {
                    Reply::Response(response) => responses.push(response),
                    Reply::Responses(more) => responses.extend(more),
                    Reply::Factory(factory) => responses.extend(factory.responses().iter().cloned()),
                    Reply::Stream(_) => {}
                }
            }
            responses
        }
    };
    Ok(final_response(&responses))
}

/// `finalResponse()`: the last response that isn't a notification.
fn final_response(responses: &[Response]) -> String {
    let Some(last) = responses.iter().rev().find(|response| !response.is_notification()) else {
        return String::new();
    };
    let text = last.content().to_string();
    if last.is_error() { error_message(&text) } else { text }
}

/// `errorMessage()`.
fn error_message(text: &str) -> String {
    if text.is_empty() {
        "MCP tool error.".to_owned()
    } else {
        format!("MCP tool error: {text}")
    }
}

/// A tool of another MCP server, listed by the MCP client: `McpTool`. Its name gets the
/// `mcp_tools_` prefix.
#[derive(Debug, Clone)]
pub struct McpTool {
    tool: laravel_mcp::client::Tool,
}

impl McpTool {
    /// The prefix of the tools' names: `NAME_PREFIX`.
    pub const NAME_PREFIX: &'static str = "mcp_tools_";

    /// Wraps a listed tool.
    #[must_use]
    pub const fn new(tool: laravel_mcp::client::Tool) -> Self {
        Self { tool }
    }

    /// Wraps every listed tool, as `tools()` returns them.
    pub fn all(tools: impl IntoIterator<Item = (String, laravel_mcp::client::Tool)>) -> Vec<Self> {
        tools.into_iter().map(|(_, tool)| Self::new(tool)).collect()
    }

    /// The listed tool.
    #[must_use]
    pub const fn tool(&self) -> &laravel_mcp::client::Tool {
        &self.tool
    }

    /// The tool's annotations: `annotations()`.
    #[must_use]
    pub fn annotations(&self) -> &serde_json::Map<String, Value> {
        &self.tool.annotations
    }
}

impl Tool for McpTool {
    fn name(&self) -> String {
        format!("{}{}", Self::NAME_PREFIX, self.tool.name)
    }

    fn description(&self) -> String {
        self.tool
            .description
            .clone()
            .or_else(|| self.tool.title.clone())
            .unwrap_or_else(|| self.tool.name.clone())
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        let result = self.tool.call(request.all().clone()).await?;
        Ok(convert_result(&result))
    }

    fn schema(&self, _schema: &JsonSchema) -> Properties {
        if self.tool.input_schema.is_empty() {
            return Vec::new();
        }
        let Ok(normalized) = crate::schema::normalizer::normalize(&self.tool.input_schema) else {
            return Vec::new();
        };
        match Type::from_value(&Value::Object(normalized)) {
            Some(object) if object.to_value()["type"] == "object" => object.properties().clone(),
            _ => Vec::new(),
        }
    }
}

/// `convertResult()`.
fn convert_result(result: &laravel_mcp::client::ToolResult) -> String {
    if result.is_error {
        let mut text = result.text();
        if text.is_empty()
            && let Some(structured) = &result.structured_content
        {
            text = json(structured);
        }
        return error_message(&text);
    }
    if let Some(structured) = &result.structured_content {
        return json(structured);
    }
    result.text()
}

/// `json()`: unescaped slashes and unicode, as `serde_json` writes them.
fn json(content: &serde_json::Map<String, Value>) -> String {
    serde_json::to_string(content).unwrap_or_default()
}
