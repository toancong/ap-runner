//! The messages of a conversation: `Laravel\Ai\Messages`.

use serde_json::Value;

use crate::data::{ToolCall, ToolResult};

/// The role of a message: `Laravel\Ai\Messages\MessageRole`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageRole {
    /// The assistant (the model).
    Assistant,
    /// The user.
    User,
    /// The results of tool calls.
    ToolResult,
}

impl MessageRole {
    /// The role's name: `assistant`, `user`, or `tool_result`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Assistant => "assistant",
            Self::User => "user",
            Self::ToolResult => "tool_result",
        }
    }

    /// The role of a name, or `None` for an unknown one.
    pub fn try_from_str(role: &str) -> Option<Self> {
        match role {
            "assistant" => Some(Self::Assistant),
            "user" => Some(Self::User),
            "tool_result" => Some(Self::ToolResult),
            _ => None,
        }
    }
}

/// A message of a conversation: `Message`, `UserMessage`, `AssistantMessage`, and
/// `ToolResultMessage`.
///
/// ```
/// use laravel_ai::messages::Message;
///
/// let history = vec![Message::user("Hello!"), Message::assistant("Hi! How can I help?")];
/// ```
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// A message from the user.
    User {
        /// Its text.
        content: String,
        /// Its attachments: images, documents, audio or video.
        attachments: Vec<crate::files::File>,
    },
    /// A message from the assistant.
    Assistant {
        /// Its text.
        content: String,
        /// The tools it called.
        tool_calls: Vec<ToolCall>,
        /// The provider's raw output, replayed as it was to the same provider.
        replay_blocks: Vec<Value>,
        /// The provider whose output `replay_blocks` holds.
        replay_blocks_provider: Option<String>,
    },
    /// The results of tool calls.
    ToolResult {
        /// The results.
        tool_results: Vec<ToolResult>,
    },
}

impl Message {
    /// A message of the given role and content: `new Message($role, $content)`.
    ///
    /// # Panics
    ///
    /// Panics on an unknown role, as PHP throws `Invalid message role.`
    pub fn new(role: &str, content: impl Into<String>) -> Self {
        match MessageRole::try_from_str(role).expect("Invalid message role.") {
            MessageRole::User => Self::user(content),
            MessageRole::Assistant => Self::assistant(content),
            MessageRole::ToolResult => Self::ToolResult {
                tool_results: Vec::new(),
            },
        }
    }

    /// A message from the user.
    pub fn user(content: impl Into<String>) -> Self {
        Self::User {
            content: content.into(),
            attachments: Vec::new(),
        }
    }

    /// A message from the user with attachments: `new UserMessage($content, $attachments)`.
    pub fn user_with(content: impl Into<String>, attachments: Vec<crate::files::File>) -> Self {
        Self::User {
            content: content.into(),
            attachments,
        }
    }

    /// A message from the assistant.
    pub fn assistant(content: impl Into<String>) -> Self {
        Self::Assistant {
            content: content.into(),
            tool_calls: Vec::new(),
            replay_blocks: Vec::new(),
            replay_blocks_provider: None,
        }
    }

    /// The message's role.
    pub const fn role(&self) -> MessageRole {
        match self {
            Self::User { .. } => MessageRole::User,
            Self::Assistant { .. } => MessageRole::Assistant,
            Self::ToolResult { .. } => MessageRole::ToolResult,
        }
    }

    /// The message's text, or `None` for tool results.
    pub fn content(&self) -> Option<&str> {
        match self {
            Self::User { content, .. } | Self::Assistant { content, .. } => Some(content),
            Self::ToolResult { .. } => None,
        }
    }
}
