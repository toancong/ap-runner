//! Laravel AI's errors: `Laravel\Ai\Exceptions`.

/// An error from Laravel AI or a provider.
///
/// The `RateLimited`, `ProviderOverloaded`, `ProviderConnection` and `InsufficientCredits`
/// errors are failoverable: a prompt given several providers tries the next one after them.
#[derive(Debug, Clone, thiserror::Error)]
pub enum AiError {
    /// The provider answered with an error: `AiException`.
    #[error("{0}")]
    Provider(String),

    /// The provider rejected the API key: `InvalidApiKeyException`.
    #[error("Missing or invalid API key for AI provider [{provider}]. {message}")]
    InvalidApiKey {
        /// The provider's name.
        provider: String,
        /// The HTTP status and body.
        message: String,
    },

    /// The provider rate limited the application: `RateLimitedException`, with its message.
    /// [`AiError::rate_limited`] gives `forProvider()`'s.
    #[error("{0}")]
    RateLimited(String),

    /// The provider is overloaded: `ProviderOverloadedException`, with its message.
    /// [`AiError::provider_overloaded`] gives `forProvider()`'s.
    #[error("{0}")]
    ProviderOverloaded(String),

    /// The provider couldn't be reached: `ProviderConnectionException`, with its message.
    /// [`AiError::provider_connection`] gives `forProvider()`'s.
    #[error("{0}")]
    ProviderConnection(String),

    /// The provider's account has no credits left: `InsufficientCreditsException`, with its
    /// message. [`AiError::insufficient_credits`] gives `forProvider()`'s.
    #[error("{0}")]
    InsufficientCredits(String),

    /// The model called a tool the agent doesn't have: `NoSuchToolException`.
    #[error("Model tried to call unavailable tool '{0}'.")]
    NoSuchTool(String),

    /// The provider's stream reported an error: `StreamErrorException`.
    #[error("{0}")]
    Stream(String),

    /// An argument was invalid: PHP's `InvalidArgumentException`.
    #[error("{0}")]
    InvalidArgument(String),

    /// The approval decisions don't fit the pending tool calls: `ApprovalMismatchException`.
    #[error("{0}")]
    ApprovalMismatch(String),
    /// The operation isn't supported: PHP's `LogicException` and `RuntimeException`.
    #[error("{0}")]
    Unsupported(String),
}

impl AiError {
    /// `RateLimitedException::forProvider($provider)`.
    pub fn rate_limited(provider: &str) -> Self {
        Self::RateLimited(format!("Application rate limited by AI provider [{provider}]."))
    }

    /// `ProviderOverloadedException::forProvider($provider)`.
    pub fn provider_overloaded(provider: &str) -> Self {
        Self::ProviderOverloaded(format!("AI provider [{provider}] is overloaded."))
    }

    /// `ProviderConnectionException::forProvider($provider)`.
    pub fn provider_connection(provider: &str) -> Self {
        Self::ProviderConnection(format!("Could not connect to AI provider [{provider}]."))
    }

    /// `InsufficientCreditsException::forProvider($provider)`.
    pub fn insufficient_credits(provider: &str) -> Self {
        Self::InsufficientCredits(format!("AI provider [{provider}] has insufficient credits or quota."))
    }

    /// Whether a prompt given several providers should try the next one after this error:
    /// `FailoverableException`.
    pub const fn is_failoverable(&self) -> bool {
        matches!(
            self,
            Self::RateLimited(_)
                | Self::ProviderOverloaded(_)
                | Self::ProviderConnection(_)
                | Self::InsufficientCredits(_)
        )
    }
}
