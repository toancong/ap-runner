//! The data that responses carry: usage, metadata, tool calls and results, and steps.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Token usage: `Laravel\Ai\Responses\Data\Usage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// The input (prompt) tokens.
    pub input_tokens: u64,
    /// The output (completion) tokens.
    pub output_tokens: u64,
}

impl Usage {
    /// Usage of the given input and output tokens.
    pub const fn new(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            input_tokens,
            output_tokens,
        }
    }

    /// The input and output tokens together.
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }
}

/// Token usage of text generation, with cache and reasoning tokens:
/// `Laravel\Ai\Responses\Data\TextUsage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TextUsage {
    /// The input tokens, cached ones included.
    #[serde(default)]
    pub input_tokens: u64,
    /// The output tokens.
    #[serde(default)]
    pub output_tokens: u64,
    /// The input tokens read from the provider's prompt cache.
    #[serde(default)]
    pub cache_read_input_tokens: Option<u64>,
    /// The input tokens written to the provider's prompt cache.
    #[serde(default)]
    pub cache_write_input_tokens: Option<u64>,
    /// The tokens spent on reasoning.
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
}

impl TextUsage {
    /// Usage of the given input and output tokens.
    pub const fn new(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            input_tokens,
            output_tokens,
            cache_read_input_tokens: None,
            cache_write_input_tokens: None,
            reasoning_tokens: None,
        }
    }

    /// The input and output tokens together.
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens + self.output_tokens
    }

    /// The input tokens that didn't come from or go to the cache.
    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_sub(self.cache_read_input_tokens.unwrap_or_default())
            .saturating_sub(self.cache_write_input_tokens.unwrap_or_default())
    }

    /// This usage plus another.
    #[must_use]
    pub fn add(&self, usage: &Self) -> Self {
        let sum = |a: Option<u64>, b: Option<u64>| match (a, b) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or_default() + b.unwrap_or_default()),
        };
        Self {
            input_tokens: self.input_tokens + usage.input_tokens,
            output_tokens: self.output_tokens + usage.output_tokens,
            cache_read_input_tokens: sum(self.cache_read_input_tokens, usage.cache_read_input_tokens),
            cache_write_input_tokens: sum(self.cache_write_input_tokens, usage.cache_write_input_tokens),
            reasoning_tokens: sum(self.reasoning_tokens, usage.reasoning_tokens),
        }
    }
}

/// A URL the model cited: `Laravel\Ai\Responses\Data\UrlCitation`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlCitation {
    /// The cited URL.
    pub url: String,
    /// The page's title.
    pub title: Option<String>,
    /// Where the citation starts in the text.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub start_index: Option<u64>,
    /// Where the citation ends in the text.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub end_index: Option<u64>,
}

/// The provider and model that answered: `Laravel\Ai\Responses\Data\Meta`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    /// The provider's name.
    pub provider: Option<String>,
    /// The model.
    pub model: Option<String>,
    /// The URLs the answer cites.
    #[serde(default)]
    pub citations: Vec<UrlCitation>,
}

impl Meta {
    /// Meta of a provider and model.
    pub fn new(provider: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            provider: Some(provider.into()),
            model: Some(model.into()),
            citations: Vec::new(),
        }
    }
}

/// Why the model stopped: `Laravel\Ai\Responses\Data\FinishReason`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// It finished its answer.
    #[default]
    Stop,
    /// It called tools.
    ToolCalls,
    /// It paused and continues in the next step.
    Continue,
    /// It reached the token limit.
    Length,
    /// The provider filtered the answer.
    ContentFilter,
    /// It failed.
    Error,
    /// It was cancelled.
    Cancelled,
    /// The provider gave an unknown reason.
    Unknown,
}

impl FinishReason {
    /// The reason's name, such as `tool_calls`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::ToolCalls => "tool_calls",
            Self::Continue => "continue",
            Self::Length => "length",
            Self::ContentFilter => "content_filter",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
        }
    }
}

/// A tool call the model made: `Laravel\Ai\Responses\Data\ToolCall`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// The call's ID.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The arguments.
    #[serde(default, deserialize_with = "map_or_empty_list")]
    pub arguments: Map<String, Value>,
    /// The ID the tool's result answers, where the provider gives one apart from `id`.
    #[serde(default)]
    pub result_id: Option<String>,
    /// The reasoning item that preceded the call (OpenAI).
    #[serde(default)]
    pub reasoning_id: Option<String>,
    /// The summary of that reasoning (OpenAI).
    #[serde(default)]
    pub reasoning_summary: Option<Value>,
    /// The encrypted content of that reasoning (OpenAI).
    #[serde(default)]
    pub reasoning_encrypted_content: Option<String>,
    /// The thought signature of the call (Gemini).
    #[serde(default)]
    pub thought_signature: Option<String>,
}

impl ToolCall {
    /// A call of the named tool with these arguments.
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: Map<String, Value>) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            ..Self::default()
        }
    }

    /// Sets the ID the result answers.
    #[must_use]
    pub fn result_id(mut self, result_id: impl Into<String>) -> Self {
        self.result_id = Some(result_id.into());
        self
    }
}

/// The result of a tool call: `Laravel\Ai\Responses\Data\ToolResult`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolResult {
    /// The call's ID.
    pub id: String,
    /// The tool's name.
    pub name: String,
    /// The arguments it ran with.
    #[serde(default, deserialize_with = "map_or_empty_list")]
    pub arguments: Map<String, Value>,
    /// The result.
    pub result: Value,
    /// The ID the result answers.
    #[serde(default)]
    pub result_id: Option<String>,
    /// Whether the call was denied.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub denied: bool,
    /// Whether the call failed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub failed: bool,
}

impl ToolResult {
    /// Whether the call ran without being denied or failing.
    pub const fn successful(&self) -> bool {
        !self.denied && !self.failed
    }

    /// The error message of a call that wasn't successful.
    pub fn error(&self) -> Option<&str> {
        if self.successful() { None } else { self.result.as_str() }
    }

    /// The result as text for the model.
    pub fn text(&self) -> String {
        match &self.result {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        }
    }
}

/// One step of a generation: one request to the provider and its answer:
/// `Laravel\Ai\Responses\Data\Step`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Step {
    /// The text the step generated.
    pub text: String,
    /// The tool calls it made.
    pub tool_calls: Vec<ToolCall>,
    /// The results of those calls.
    pub tool_results: Vec<ToolResult>,
    /// Why it stopped.
    pub finish_reason: FinishReason,
    /// Its usage.
    pub usage: TextUsage,
    /// Its provider and model.
    pub meta: Meta,
    /// Its reasoning.
    pub reasoning: String,
    /// The provider's raw output, to replay in later requests.
    pub replay_blocks: Vec<Value>,
}

/// An object, or the empty list PHP encodes an empty array as.
pub(crate) fn map_or_empty_list<'de, D>(deserializer: D) -> Result<Map<String, Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(match Value::deserialize(deserializer)? {
        Value::Object(map) => map,
        _ => Map::new(),
    })
}
