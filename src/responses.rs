//! Agents' answers: `AgentResponse` and `StructuredAgentResponse`.

use std::fmt;
use std::ops::Index;

use serde_json::{Map, Value};

use crate::data::{Meta, Step, TextUsage, ToolCall, ToolResult};

/// An agent's answer: `Laravel\Ai\Responses\AgentResponse`. Structured agents also fill
/// [`structured`](Self::structured), which the response indexes into, as PHP's
/// `StructuredAgentResponse` is an array:
///
/// ```ignore
/// let response = SalesCoach.prompt("Analyze this transcript...").await?;
/// let score = &response["score"];
/// ```
#[derive(Debug, Clone, PartialEq)]
pub struct AgentResponse {
    /// The invocation's ID.
    pub invocation_id: String,
    /// The final text.
    pub text: String,
    /// The usage of every step together.
    pub usage: TextUsage,
    /// The provider and model.
    pub meta: Meta,
    /// Every step of the generation.
    pub steps: Vec<Step>,
    /// The structured output, for agents with a schema.
    pub structured: Option<Map<String, Value>>,
    /// The conversation the answer was stored in, for an agent that remembers conversations.
    pub conversation_id: Option<String>,
    /// The tool calls waiting for the user's approval: `pendingApprovals`.
    pub pending_approvals: Vec<crate::approvals::PendingApproval>,
    /// The results of the calls the user decided about, for a resumed run.
    pub approval_results: Vec<ToolResult>,
}

static NULL: Value = Value::Null;

impl AgentResponse {
    /// Whether tool calls wait for approval: `hasPendingApprovals()`.
    #[must_use]
    pub fn has_pending_approvals(&self) -> bool {
        !self.pending_approvals.is_empty()
    }

    /// The tool calls of every step.
    #[must_use]
    pub fn tool_calls(&self) -> Vec<ToolCall> {
        self.steps.iter().flat_map(|step| step.tool_calls.clone()).collect()
    }

    /// The tool results of every step.
    #[must_use]
    pub fn tool_results(&self) -> Vec<ToolResult> {
        self.steps.iter().flat_map(|step| step.tool_results.clone()).collect()
    }

    /// The structured output as JSON, or `{}`: `toArray()`.
    #[must_use]
    pub fn to_array(&self) -> Map<String, Value> {
        self.structured.clone().unwrap_or_default()
    }
}

impl Index<&str> for AgentResponse {
    type Output = Value;

    fn index(&self, key: &str) -> &Value {
        self.structured
            .as_ref()
            .and_then(|structured| structured.get(key))
            .unwrap_or(&NULL)
    }
}

impl fmt::Display for AgentResponse {
    /// The text, as casting a PHP response to a string.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}
