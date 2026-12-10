//! The providers Laravel AI knows, and how a prompt names the providers to use.

use std::fmt;

use crate::config::{AiConfig, ProviderConfig};
use crate::error::AiError;

/// The AI providers Laravel AI ships drivers for: `Laravel\Ai\Enums\Lab`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Lab {
    /// Anthropic.
    Anthropic,
    /// Azure OpenAI.
    Azure,
    /// Amazon Bedrock.
    Bedrock,
    /// Cohere.
    Cohere,
    /// DeepSeek.
    DeepSeek,
    /// ElevenLabs.
    ElevenLabs,
    /// Gemini.
    Gemini,
    /// Groq.
    Groq,
    /// Jina.
    Jina,
    /// Mistral.
    Mistral,
    /// Ollama.
    Ollama,
    /// OpenAI.
    OpenAI,
    /// Any OpenAI-compatible endpoint.
    OpenAICompatible,
    /// OpenRouter.
    OpenRouter,
    /// TypeSafe.
    TypeSafe,
    /// Voyage AI.
    VoyageAI,
    /// xAI.
    XAi,
}

impl Lab {
    /// Every lab.
    pub const ALL: [Self; 17] = [
        Self::Anthropic,
        Self::Azure,
        Self::Bedrock,
        Self::Cohere,
        Self::DeepSeek,
        Self::ElevenLabs,
        Self::Gemini,
        Self::Groq,
        Self::Jina,
        Self::Mistral,
        Self::Ollama,
        Self::OpenAI,
        Self::OpenAICompatible,
        Self::OpenRouter,
        Self::TypeSafe,
        Self::VoyageAI,
        Self::XAi,
    ];

    /// The lab's value, which is also its provider and driver name, such as `openai`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::Azure => "azure",
            Self::Bedrock => "bedrock",
            Self::Cohere => "cohere",
            Self::DeepSeek => "deepseek",
            Self::ElevenLabs => "eleven",
            Self::Gemini => "gemini",
            Self::Groq => "groq",
            Self::Jina => "jina",
            Self::Mistral => "mistral",
            Self::Ollama => "ollama",
            Self::OpenAI => "openai",
            Self::OpenAICompatible => "openai-compatible",
            Self::OpenRouter => "openrouter",
            Self::TypeSafe => "typesafe",
            Self::VoyageAI => "voyageai",
            Self::XAi => "xai",
        }
    }

    /// The lab of a value, such as `openai`: `Lab::tryFrom`.
    pub fn try_from_str(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|lab| lab.as_str() == value)
    }
}

impl fmt::Display for Lab {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The providers to try in order, each with an optional model, as `provider:` takes them in PHP:
/// a name, a [`Lab`], a list for failover, or a list of provider and model pairs.
///
/// ```
/// use laravel_ai::{Lab, Providers};
///
/// let one: Providers = Lab::Anthropic.into();
/// let failover: Providers = [Lab::OpenAI, Lab::Anthropic].into();
/// let with_models: Providers = [("openai", "gpt-6-luna"), ("anthropic", "claude-haiku-5-5")].into();
///
/// assert_eq!(failover.len(), 2);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Providers(pub(crate) Vec<(String, Option<String>)>);

impl Providers {
    /// The number of providers.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl From<&str> for Providers {
    fn from(name: &str) -> Self {
        Self(vec![(name.to_owned(), None)])
    }
}

impl From<String> for Providers {
    fn from(name: String) -> Self {
        Self(vec![(name, None)])
    }
}

impl From<Lab> for Providers {
    fn from(lab: Lab) -> Self {
        Self(vec![(lab.as_str().to_owned(), None)])
    }
}

impl<const N: usize> From<[Lab; N]> for Providers {
    fn from(labs: [Lab; N]) -> Self {
        Self(labs.into_iter().map(|lab| (lab.as_str().to_owned(), None)).collect())
    }
}

impl<const N: usize> From<[&str; N]> for Providers {
    fn from(names: [&str; N]) -> Self {
        Self(names.into_iter().map(|name| (name.to_owned(), None)).collect())
    }
}

impl<const N: usize> From<[(&str, &str); N]> for Providers {
    fn from(pairs: [(&str, &str); N]) -> Self {
        Self(
            pairs
                .into_iter()
                .map(|(name, model)| (name.to_owned(), Some(model.to_owned())))
                .collect(),
        )
    }
}

impl<const N: usize> From<[(Lab, &str); N]> for Providers {
    fn from(pairs: [(Lab, &str); N]) -> Self {
        Self(
            pairs
                .into_iter()
                .map(|(lab, model)| (lab.as_str().to_owned(), Some(model.to_owned())))
                .collect(),
        )
    }
}

impl From<Vec<String>> for Providers {
    fn from(names: Vec<String>) -> Self {
        Self(names.into_iter().map(|name| (name, None)).collect())
    }
}

/// A configured provider: `Laravel\Ai\Providers\Provider`.
#[derive(Debug, Clone, PartialEq)]
pub struct Provider {
    name: String,
    config: ProviderConfig,
}

/// The drivers this release talks to for text generation.
const TEXT_DRIVERS: [&str; 13] = [
    "openai",
    "anthropic",
    "gemini",
    "openai-compatible",
    "azure",
    "xai",
    "cohere",
    "deepseek",
    "groq",
    "mistral",
    "ollama",
    "openrouter",
    "bedrock",
];

impl Provider {
    /// The provider of this name in `ai.providers`. An unconfigured name is a provider whose
    /// driver is the name, as `AiManager::getInstanceConfig` does.
    pub fn named(config: &AiConfig, name: &str) -> Self {
        let config = config
            .providers
            .get(name)
            .cloned()
            .unwrap_or_else(|| ProviderConfig::new(name));
        Self {
            name: name.to_owned(),
            config,
        }
    }

    /// The provider's name, such as `openai`.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The provider's driver.
    pub fn driver(&self) -> &str {
        &self.config.driver
    }

    /// The provider's configuration.
    pub fn config(&self) -> &ProviderConfig {
        &self.config
    }

    /// The default image model: `defaultImageModel()`.
    pub fn default_image_model(&self) -> String {
        if self.driver() == "azure" {
            return self
                .model_option("image_deployment")
                .unwrap_or_else(|| "gpt-image-2.5-flare".to_owned());
        }
        self.model_option("models.image.default").unwrap_or_else(|| {
            match self.driver() {
                "xai" => "grok-imagine-image-2.0",
                "bedrock" => "amazon.nova-canvas-v1:0",
                "openrouter" => "google/gemini-3.1-flash-image",
                "gemini" => "gemini-3.1-flash-image",
                _ => "gpt-image-2.5-flare",
            }
            .to_owned()
        })
    }

    /// The default text-to-speech model: `defaultAudioModel()`.
    pub fn default_audio_model(&self) -> String {
        self.model_option("models.audio.default").unwrap_or_else(|| {
            match self.driver() {
                "eleven" => "eleven_multilingual_v2",
                "mistral" => "voxtral-mini-tts-3-0",
                "openrouter" => "google/gemini-3.8-flash-lite-tts",
                "gemini" => "gemini-3.8-flash-lite-tts",
                _ => "gpt-4o-mini-tts",
            }
            .to_owned()
        })
    }

    /// The default speech-to-text model: `defaultTranscriptionModel()`.
    pub fn default_transcription_model(&self) -> String {
        self.model_option("models.transcription.default").unwrap_or_else(|| {
            match self.driver() {
                "eleven" => "scribe_v2",
                "groq" => "whisper-large-v3-turbo",
                "mistral" => "voxtral-mini-transcribe-3-0",
                "openrouter" => "openai/gpt-transcribe",
                "openai-compatible" => "",
                "gemini" => "gemini-3.5-transcribe",
                _ => "gpt-transcribe",
            }
            .to_owned()
        })
    }

    /// The model, or the error PHP's `openai-compatible` provider throws when no model was given
    /// and none is configured.
    pub(crate) fn required_model(&self, kind: &str, model: String) -> laravel::Result<String> {
        if model.is_empty() && self.driver() == "openai-compatible" {
            return Err(AiError::InvalidArgument(format!(
                "The [{}] openai-compatible provider requires a default {kind} model. Set [models.{kind}.default] in its configuration or pass a model explicitly.",
                self.name
            ))
            .into());
        }
        Ok(model)
    }

    fn model_option(&self, path: &str) -> Option<String> {
        self.config
            .get(path)
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    }

    pub(crate) fn ensure_text(&self) -> Result<(), AiError> {
        if TEXT_DRIVERS.contains(&self.driver()) {
            return Ok(());
        }
        Err(AiError::Unsupported(format!(
            "Provider [{}] (driver [{}]) does not support text generation in this release of laravel-ai.",
            self.name,
            self.driver()
        )))
    }

    /// The model agents use by default: `models.text.default`, or the driver's default.
    pub fn default_text_model(&self) -> String {
        if self.driver() == "azure" {
            return self
                .model_option("deployment")
                .unwrap_or_else(|| "gpt-6.2-sol".to_owned());
        }
        self.model_option("models.text.default").unwrap_or_else(|| {
            match self.driver() {
                "cohere" => "command-a-03-2025",
                "bedrock" => "global.anthropic.claude-sonnet-5-5",
                "deepseek" => "deepseek-flash",
                "groq" => "openai/gpt-oss-120b",
                "mistral" => "mistral-large-4-0",
                "ollama" => "qwen3.5:4b",
                "openrouter" => "anthropic/claude-sonnet-5.5",
                "xai" => "grok-4.7",
                "openai-compatible" => "",
                "anthropic" => "claude-sonnet-5-5",
                "gemini" => "gemini-4-hydrogen",
                _ => "gpt-6.2-sol",
            }
            .to_owned()
        })
    }

    /// The cheapest model: `models.text.cheapest`, or the driver's cheapest.
    pub fn cheapest_text_model(&self) -> String {
        if self.driver() == "azure" {
            return self
                .model_option("deployment")
                .unwrap_or_else(|| "gpt-6-luna".to_owned());
        }
        self.model_option("models.text.cheapest").unwrap_or_else(|| {
            if self.driver() == "openai-compatible" {
                return self.default_text_model();
            }
            match self.driver() {
                "cohere" => "command-r7b-12-2024",
                "bedrock" => "global.anthropic.claude-haiku-5-5",
                "deepseek" => "deepseek-flash",
                "groq" => "openai/gpt-oss-20b",
                "mistral" => "mistral-small-2603",
                "ollama" => "qwen3.5:0.8b",
                "openrouter" => "anthropic/claude-haiku-5.5",
                "xai" => "grok-4.20-non-reasoning",
                "anthropic" => "claude-haiku-5-5",
                "gemini" => "gemini-3.1-flash-lite",
                _ => "gpt-6-luna",
            }
            .to_owned()
        })
    }

    /// The smartest model: `models.text.smartest`, or the driver's smartest.
    pub fn smartest_text_model(&self) -> String {
        if self.driver() == "azure" {
            return self
                .model_option("deployment")
                .unwrap_or_else(|| "gpt-6.2-astra".to_owned());
        }
        self.model_option("models.text.smartest").unwrap_or_else(|| {
            if self.driver() == "openai-compatible" {
                return self.default_text_model();
            }
            match self.driver() {
                "cohere" => "command-a-plus-05-2026",
                "bedrock" => "global.anthropic.claude-opus-5-5",
                "deepseek" => "deepseek-v4-pro",
                "groq" => "openai/gpt-oss-120b",
                "mistral" => "mistral-large-4-0",
                "ollama" => "gemma4:cloud",
                "openrouter" => "anthropic/claude-fable-5.2",
                "xai" => "grok-4.7",
                "anthropic" => "claude-fable-5-2",
                "gemini" => "gemini-4-carbon",
                _ => "gpt-6.2-astra",
            }
            .to_owned()
        })
    }

    /// The embeddings model: `models.embeddings.default`, or the driver's default.
    pub fn default_embeddings_model(&self) -> String {
        if self.driver() == "azure" {
            return self
                .model_option("embedding_deployment")
                .unwrap_or_else(|| "text-embedding-3-small".to_owned());
        }
        self.model_option("models.embeddings.default").unwrap_or_else(|| {
            match self.driver() {
                "cohere" => "embed-v4.0",
                "bedrock" => "amazon.titan-embed-text-v2:0",
                "mistral" => "mistral-embed-2312",
                "ollama" => "nomic-embed-text",
                "openrouter" => "google/gemini-embedding-001",
                "jina" => "jina-embeddings-v4",
                "voyageai" => "voyage-4",
                "openai-compatible" => "",
                "gemini" => "gemini-embedding-2",
                _ => "text-embedding-3-small",
            }
            .to_owned()
        })
    }

    /// The embedding dimensions: `models.embeddings.dimensions`, or the driver's default.
    pub fn default_embeddings_dimensions(&self) -> u32 {
        self.config
            .get("models.embeddings.dimensions")
            .and_then(serde_json::Value::as_u64)
            .and_then(|dimensions| u32::try_from(dimensions).ok())
            .unwrap_or(match self.driver() {
                "openai-compatible" | "ollama" => 0,
                "jina" => 2048,
                "bedrock" => 1024,
                "mistral" => 1024,
                "voyageai" => 1024,
                "gemini" => 3072,
                _ => 1536,
            })
    }
}

impl fmt::Display for Provider {
    /// The driver, as PHP casts a configured provider to its driver.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.driver())
    }
}
