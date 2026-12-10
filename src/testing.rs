//! The fakes' state, kept per application on the configuration section.

use std::any::TypeId;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::Value;

use crate::events::AgentPrompt;

/// A fake agent's answer to a prompt.
pub(crate) type AgentResponder = Arc<dyn Fn(&AgentPrompt) -> FakeResponse + Send + Sync>;

/// What a fake agent answers: text, or structured data.
#[derive(Debug, Clone, PartialEq)]
pub enum FakeResponse {
    /// A text answer.
    Text(String),
    /// A structured answer.
    Structured(serde_json::Map<String, Value>),
}

impl From<&str> for FakeResponse {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<String> for FakeResponse {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<Value> for FakeResponse {
    fn from(value: Value) -> Self {
        match value {
            Value::Object(map) => Self::Structured(map),
            Value::String(text) => Self::Text(text),
            other => Self::Text(other.to_string()),
        }
    }
}

pub(crate) enum Responses {
    List(Vec<FakeResponse>, usize),
    Closure(AgentResponder),
}

#[derive(Default)]
pub(crate) struct State {
    pub agents: HashMap<TypeId, Responses>,
    pub prompts: HashMap<TypeId, Vec<AgentPrompt>>,
    pub queued: HashMap<TypeId, Vec<crate::broadcasting::QueuedAgentPrompt>>,
    pub embeddings: crate::embeddings::EmbeddingsFakes,
    pub media: crate::media::MediaFakes,
    pub files: crate::stored_files::FileFakes,
    pub stores: crate::stores::StoreFakes,
    pub reranking: crate::reranking::RerankingFakes,
    pub classification: crate::classification::ClassificationFakes,
}

/// The fakes of one application. Cloning shares them.
#[derive(Clone, Default)]
pub struct AiState(pub(crate) Arc<Mutex<State>>);

impl fmt::Debug for AiState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("AiState")
    }
}

impl PartialEq for AiState {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl AiState {
    pub(crate) fn with<R>(&self, change: impl FnOnce(&mut State) -> R) -> R {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// The running application's fakes.
pub(crate) fn state() -> AiState {
    crate::config::current().__state
}

/// Whether the agent is faked in the running application: `isFaked()`.
pub(crate) fn is_faked<A: 'static>() -> bool {
    laravel::context::Context::current().is_some()
        && state().with(|state| state.agents.contains_key(&std::any::TypeId::of::<A>()))
}
