//! Prompt cache breakpoints: the `#[CacheInstructions]` and `#[CacheToolDefinitions]` attributes.

/// Cache the instructions: `#[CacheInstructions($ttl)]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheInstructions {
    /// The cache's lifetime, such as `"1h"`; the provider's default when `None`.
    pub ttl: Option<String>,
}

impl CacheInstructions {
    /// With the provider's default lifetime.
    pub fn new() -> Self {
        Self::default()
    }

    /// With a lifetime, such as `"1h"`.
    pub fn ttl(ttl: impl Into<String>) -> Self {
        Self { ttl: Some(ttl.into()) }
    }
}

/// Cache the tool definitions: `#[CacheToolDefinitions($ttl)]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheToolDefinitions {
    /// The cache's lifetime, such as `"1h"`; the provider's default when `None`.
    pub ttl: Option<String>,
}

impl CacheToolDefinitions {
    /// With the provider's default lifetime.
    pub fn new() -> Self {
        Self::default()
    }

    /// With a lifetime, such as `"1h"`.
    pub fn ttl(ttl: impl Into<String>) -> Self {
        Self { ttl: Some(ttl.into()) }
    }
}

/// `ensureValidPromptCacheOrder()`: a one-hour instructions cache needs a one-hour tools cache.
pub(crate) fn ensure_valid_order(
    instructions: Option<&CacheInstructions>,
    tools: Option<&CacheToolDefinitions>,
) -> laravel::Result<()> {
    if instructions.and_then(|cache| cache.ttl.as_deref()) == Some("1h")
        && tools.is_some_and(|cache| cache.ttl.as_deref() != Some("1h"))
    {
        return Err(crate::error::AiError::InvalidArgument(
            "A one-hour instructions cache requires the tool definitions cache to also use a one-hour TTL.".into(),
        )
        .into());
    }
    Ok(())
}
