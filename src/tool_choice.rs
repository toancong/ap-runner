//! Whether and which tools the model must call: `Laravel\Ai\ToolChoice`.

use crate::error::AiError;

/// How the model chooses tools: `ToolChoice`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolChoice {
    mode: String,
    tool_name: Option<String>,
}

impl ToolChoice {
    /// `auto`: the model decides.
    pub const AUTO: &'static str = "auto";
    /// `none`: no tools.
    pub const NONE: &'static str = "none";
    /// `required`: some tool.
    pub const REQUIRED: &'static str = "required";
    /// `tool`: a named tool.
    pub const TOOL: &'static str = "tool";

    /// A choice: `new ToolChoice($mode, $toolName)`.
    ///
    /// # Errors
    ///
    /// Fails for an unknown mode, a `tool` without a name, or a name with another mode.
    pub fn new(mode: &str, tool_name: Option<&str>) -> laravel::Result<Self> {
        if !matches!(mode, "auto" | "none" | "required" | "tool") {
            return Err(AiError::InvalidArgument(format!("Unrecognized tool choice mode \"{mode}\".")).into());
        }
        if mode == "tool" && tool_name.is_none_or(str::is_empty) {
            return Err(AiError::InvalidArgument("Tool choice mode \"tool\" requires a tool name.".into()).into());
        }
        if mode != "tool" && tool_name.is_some() {
            return Err(
                AiError::InvalidArgument("Tool choice \"toolName\" is only valid for mode \"tool\".".into()).into(),
            );
        }
        Ok(Self {
            mode: mode.to_owned(),
            tool_name: tool_name.map(str::to_owned),
        })
    }

    /// `ToolChoice::auto`.
    pub fn auto() -> Self {
        Self {
            mode: "auto".into(),
            tool_name: None,
        }
    }

    /// `ToolChoice::none`.
    pub fn none() -> Self {
        Self {
            mode: "none".into(),
            tool_name: None,
        }
    }

    /// `ToolChoice::required`.
    pub fn required() -> Self {
        Self {
            mode: "required".into(),
            tool_name: None,
        }
    }

    /// A named tool: `ToolChoice::tool($name)`.
    pub fn tool(name: impl Into<String>) -> Self {
        Self {
            mode: "tool".into(),
            tool_name: Some(name.into()),
        }
    }

    /// The mode.
    pub fn mode(&self) -> &str {
        &self.mode
    }

    /// The tool's name, for `tool`.
    pub fn tool_name(&self) -> Option<&str> {
        self.tool_name.as_deref()
    }

    /// Whether the model must call a tool: `required` or `tool`.
    pub fn forces_a_call(&self) -> bool {
        matches!(self.mode.as_str(), "required" | "tool")
    }
}

impl std::str::FromStr for ToolChoice {
    type Err = laravel::Error;

    /// `ToolChoice::from($string)`.
    fn from_str(mode: &str) -> Result<Self, Self::Err> {
        Self::new(mode, None)
    }
}
