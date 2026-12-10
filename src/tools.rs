//! Tools that agents may call: `Laravel\Ai\Contracts\Tool` and `Laravel\Ai\Tools\Request`.

use std::any::type_name;
use std::future::Future;
use std::ops::Index;
use std::sync::Arc;

use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};

use crate::schema::{JsonSchema, Properties};

/// A tool an agent may call.
///
/// ```
/// use laravel_ai::schema::{JsonSchema, Properties};
/// use laravel_ai::tools::{Request, Tool};
///
/// struct RandomNumberGenerator;
///
/// impl Tool for RandomNumberGenerator {
///     fn description(&self) -> String {
///         "This tool may be used to generate cryptographically secure random numbers.".into()
///     }
///
///     async fn handle(&self, request: Request) -> laravel::Result<String> {
///         let min = request.get("min").and_then(|min| min.as_i64()).unwrap_or(0);
///         let max = request.get("max").and_then(|max| max.as_i64()).unwrap_or(100);
///
///         Ok(((min + max) / 2).to_string())
///     }
///
///     fn schema(&self, schema: &JsonSchema) -> Properties {
///         vec![
///             ("min".into(), schema.integer().min(0).required()),
///             ("max".into(), schema.integer().required()),
///         ]
///     }
/// }
/// ```
pub trait Tool: Send + Sync + 'static {
    /// The tool's name, which the model calls it by. Defaults to the type's name, as PHP uses
    /// the class's base name.
    fn name(&self) -> String {
        short_type_name(type_name::<Self>()).to_owned()
    }

    /// What the tool is for.
    fn description(&self) -> String;

    /// Runs the tool. An error fails the call, and the model is told it failed.
    fn handle(&self, request: Request) -> impl Future<Output = laravel::Result<String>> + Send;

    /// The tool's arguments.
    fn schema(&self, _schema: &JsonSchema) -> Properties {
        Vec::new()
    }

    /// Whether the provider should validate the arguments strictly: the `#[Strict]` attribute.
    fn strict(&self) -> bool {
        false
    }

    /// Whether this call needs the user's approval first: `Approvable::shouldRequestApproval()`.
    /// `None`, the default, runs it.
    fn needs_approval(&self, _request: &Request) -> Option<crate::approvals::Approval> {
        None
    }
}

/// The last segment of a type's path, without generic arguments.
pub(crate) fn short_type_name(name: &str) -> &str {
    let name = name.split('<').next().unwrap_or(name);
    name.rsplit("::").next().unwrap_or(name)
}

/// A tool of any type, as agents hold them.
pub(crate) trait DynTool: Send + Sync {
    fn name(&self) -> String;
    fn description(&self) -> String;
    fn handle(&self, request: Request) -> BoxFuture<'_, laravel::Result<String>>;
    fn schema(&self, schema: &JsonSchema) -> Properties;
    fn strict(&self) -> bool;
    fn needs_approval(&self, request: &Request) -> Option<crate::approvals::Approval>;
    fn as_any(&self) -> &dyn std::any::Any;
}

impl<T: Tool> DynTool for T {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn needs_approval(&self, request: &Request) -> Option<crate::approvals::Approval> {
        Tool::needs_approval(self, request)
    }

    fn name(&self) -> String {
        Tool::name(self)
    }

    fn description(&self) -> String {
        Tool::description(self)
    }

    fn handle(&self, request: Request) -> BoxFuture<'_, laravel::Result<String>> {
        Tool::handle(self, request).boxed()
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        Tool::schema(self, schema)
    }

    fn strict(&self) -> bool {
        Tool::strict(self)
    }
}

/// The tools an agent offers the model, which [`Agent::tools`](crate::Agent::tools) adds to.
#[derive(Clone, Default)]
pub struct Tools {
    pub(crate) tools: Vec<Arc<dyn DynTool>>,
    pub(crate) provider_tools: Vec<crate::provider_tools::ProviderTool>,
}

impl Tools {
    /// No tools.
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a tool.
    pub fn add<T: Tool>(&mut self, tool: T) -> &mut Self {
        self.tools.push(Arc::new(tool));
        self
    }

    /// The number of tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    /// Whether there are no tools.
    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    /// The names of the tools.
    pub fn names(&self) -> Vec<String> {
        self.tools.iter().map(|tool| tool.name()).collect()
    }

    pub(crate) fn extend(&mut self, other: &Self) {
        self.tools.extend(other.tools.iter().cloned());
        self.provider_tools.extend(other.provider_tools.iter().cloned());
    }

    /// Adds a tool the provider runs, such as [`WebSearch`](crate::provider_tools::WebSearch).
    pub fn provider(&mut self, tool: impl Into<crate::provider_tools::ProviderTool>) -> &mut Self {
        self.provider_tools.push(tool.into());
        self
    }

    /// The tools a [`ToolSearch`](crate::provider_tools::ToolSearch) defers.
    pub(crate) fn deferred(&self) -> impl Iterator<Item = &Arc<dyn DynTool>> {
        self.provider_tools.iter().flat_map(|tool| match tool {
            crate::provider_tools::ProviderTool::ToolSearch(search) => search.tools.tools.iter().collect::<Vec<_>>(),
            _ => Vec::new(),
        })
    }

    /// `LoadSkill::mergeInto()`: merges skills into a `LoadSkill` the tools have, and reports
    /// whether there was one.
    pub(crate) fn merge_skills(&mut self, sources: &[crate::skills::SkillSource]) -> bool {
        for tool in &mut self.tools {
            if let Some(load) = tool.as_any().downcast_ref::<crate::skills::LoadSkill>() {
                *tool = Arc::new(load.with_skills(sources.to_vec()));
                return true;
            }
        }
        false
    }

    pub(crate) fn find(&self, name: &str) -> Option<Arc<dyn DynTool>> {
        self.tools
            .iter()
            .chain(self.deferred())
            .find(|tool| tool.name() == name)
            .cloned()
    }
}

impl std::fmt::Debug for Tools {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.names()).finish()
    }
}

/// The arguments of a tool call: `Laravel\Ai\Tools\Request`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Request {
    arguments: Map<String, Value>,
    tool_call_id: Option<String>,
    tool_invocation_id: Option<String>,
}

impl Request {
    /// A request with these arguments.
    pub fn new(arguments: Map<String, Value>) -> Self {
        Self {
            arguments,
            ..Self::default()
        }
    }

    /// The request for a tool call.
    pub(crate) fn for_call(arguments: Map<String, Value>, tool_call_id: &str) -> Self {
        Self {
            arguments,
            tool_call_id: Some(tool_call_id.to_owned()),
            ..Self::default()
        }
    }

    /// The ID of the model's tool call.
    pub fn tool_call_id(&self) -> Option<&str> {
        self.tool_call_id.as_deref()
    }

    /// The ID of this invocation of the tool, which `InvokingTool` and `ToolInvoked` carry.
    pub fn tool_invocation_id(&self) -> Option<&str> {
        self.tool_invocation_id.as_deref()
    }

    /// An argument.
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.arguments.get(key)
    }

    /// A string argument.
    pub fn string(&self, key: &str) -> Option<&str> {
        self.arguments.get(key).and_then(Value::as_str)
    }

    /// Whether the argument was given.
    pub fn has(&self, key: &str) -> bool {
        self.arguments.contains_key(key)
    }

    /// Every argument.
    pub fn all(&self) -> &Map<String, Value> {
        &self.arguments
    }

    /// The arguments decoded into a type.
    ///
    /// # Errors
    ///
    /// Fails when the arguments don't match the type.
    pub fn decode<T: DeserializeOwned>(&self) -> serde_json::Result<T> {
        serde_json::from_value(Value::Object(self.arguments.clone()))
    }
}

impl Index<&str> for Request {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        self.arguments.get(key).unwrap_or(&Value::Null)
    }
}
