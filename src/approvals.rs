//! Tool approvals: `Laravel\Ai\Approvals` and `Concerns\InteractsWithApprovals`. A tool asks for
//! approval with [`Tool::needs_approval`]; the run pauses with the
//! calls pending, and [`resume`](crate::Agent::resume) continues it with the user's
//! [`Decisions`].

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

use crate::error::AiError;
use crate::tools::{Request, Tool};

/// A tool call needs the user's approval: `Approval::required($reason)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Approval {
    /// Why, shown to the user.
    pub reason: Option<String>,
}

impl Approval {
    /// An approval with an optional reason: `Approval::required()`.
    pub fn required(reason: Option<&str>) -> Self {
        Self {
            reason: reason.map(str::to_owned),
        }
    }
}

/// A tool call waiting for approval: `PendingApproval`.
#[derive(Debug, Clone, PartialEq)]
pub struct PendingApproval {
    /// The tool call's ID.
    pub id: String,
    /// The tool's name.
    pub tool: String,
    /// The arguments.
    pub arguments: Map<String, Value>,
    /// Why approval is needed.
    pub reason: Option<String>,
}

impl PendingApproval {
    /// `toArray()`.
    pub fn to_json(&self) -> Value {
        json!({ "id": self.id, "tool": self.tool, "arguments": Value::Object(self.arguments.clone()), "reason": self.reason })
    }
}

/// What the user decided about a tool call: `Decision`.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Run it: `Decision::approve()`.
    Approve,
    /// Don't run it, telling the model `result` or "The user rejected this tool call.":
    /// `Decision::reject($result)`.
    Reject(Option<String>),
    /// Run it with these arguments: `Decision::edit($arguments)`.
    Edit(Map<String, Value>),
}

impl Decision {
    /// `Decision::reject()`, a blank result being none.
    pub fn reject(result: Option<&str>) -> Self {
        Self::Reject(result.filter(|result| !result.trim().is_empty()).map(str::to_owned))
    }
}

impl From<bool> for Decision {
    fn from(approved: bool) -> Self {
        if approved { Self::Approve } else { Self::Reject(None) }
    }
}

/// The user's decisions, by tool call ID, `*` for the rest: `Decisions`.
#[derive(Debug, Clone, PartialEq)]
pub struct Decisions(BTreeMap<String, Decision>);

impl Decisions {
    /// Decisions by tool call ID: `Decisions::from()`.
    ///
    /// # Errors
    ///
    /// Fails for no decisions, or an edit for `*`.
    pub fn from<D: Into<Decision>>(decisions: impl IntoIterator<Item = (String, D)>) -> laravel::Result<Self> {
        let decisions: BTreeMap<String, Decision> = decisions
            .into_iter()
            .map(|(id, decision)| (id, decision.into()))
            .collect();
        if decisions.is_empty() {
            return Err(AiError::InvalidArgument("Tool approval decisions may not be empty.".into()).into());
        }
        if matches!(decisions.get("*"), Some(Decision::Edit(_))) {
            return Err(AiError::InvalidArgument("The wildcard decision may not use the edit action.".into()).into());
        }
        Ok(Self(decisions))
    }

    /// Approves every pending call: `Decision::approveAll()`.
    pub fn approve_all() -> Self {
        Self(BTreeMap::from([("*".to_owned(), Decision::Approve)]))
    }

    /// Rejects every pending call: `Decision::rejectAll()`.
    pub fn reject_all(result: Option<&str>) -> Self {
        Self(BTreeMap::from([("*".to_owned(), Decision::reject(result))]))
    }

    /// Approves the calls without a decision: `approveRemaining()`.
    #[must_use]
    pub fn approve_remaining(mut self) -> Self {
        self.0.insert("*".into(), Decision::Approve);
        self
    }

    /// Rejects the calls without a decision: `rejectRemaining()`.
    #[must_use]
    pub fn reject_remaining(mut self, result: Option<&str>) -> Self {
        self.0.insert("*".into(), Decision::reject(result));
        self
    }

    /// The decision for a call: `get()`.
    pub fn get(&self, id: &str) -> Option<&Decision> {
        self.0.get(id)
    }

    pub(crate) fn ids(&self) -> impl Iterator<Item = &String> {
        self.0.keys().filter(|id| *id != "*")
    }

    pub(crate) fn has_wildcard(&self) -> bool {
        self.0.contains_key("*")
    }

    pub(crate) fn decision_for(&self, id: &str) -> Decision {
        self.0
            .get(id)
            .or_else(|| self.0.get("*"))
            .cloned()
            .unwrap_or(Decision::Reject(Some("The user rejected this tool call.".into())))
    }
}

/// A tool whose calls always need approval: `$tool->requireApproval($reason)`.
#[derive(Debug, Clone)]
pub struct RequiresApproval<T> {
    tool: T,
    approval: Option<Approval>,
}

impl<T: Tool> Tool for RequiresApproval<T> {
    fn name(&self) -> String {
        self.tool.name()
    }

    fn description(&self) -> String {
        self.tool.description()
    }

    fn handle(&self, request: Request) -> impl Future<Output = laravel::Result<String>> + Send {
        self.tool.handle(request)
    }

    fn schema(&self, schema: &crate::schema::JsonSchema) -> crate::schema::Properties {
        self.tool.schema(schema)
    }

    fn strict(&self) -> bool {
        self.tool.strict()
    }

    fn needs_approval(&self, _request: &Request) -> Option<Approval> {
        self.approval.clone()
    }
}

/// `requireApproval()` and `withoutApproval()` on any tool.
pub trait ToolApprovals: Tool + Sized {
    /// Every call needs approval: `requireApproval($reason)`.
    fn require_approval(self, reason: Option<&str>) -> RequiresApproval<Self> {
        RequiresApproval {
            tool: self,
            approval: Some(Approval::required(reason)),
        }
    }

    /// No call needs approval: `withoutApproval()`.
    fn without_approval(self) -> RequiresApproval<Self> {
        RequiresApproval {
            tool: self,
            approval: None,
        }
    }
}

impl<T: Tool> ToolApprovals for T {}
