//! Embeddings: `Laravel\Ai\Embeddings` and `PendingEmbeddingsGeneration`, with failover, caching,
//! the queue, the events and the fake.

use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::config;
use crate::data::{Meta, Usage};
use crate::error::AiError;
use crate::events::{self, EmbeddingsGenerated, EmbeddingsPrompt, GeneratingEmbeddings};
use crate::files::{File, FileKind, FileSource};
use crate::gateway;
use crate::lab::{Provider, Providers};
use crate::media::{PerProvider, headers_of, with_failover};
use crate::queued::{Callbacks, QueuedResponse};
use crate::testing;

const DEFAULT_CACHE_SECONDS: u64 = 60 * 60 * 24 * 30;

/// Generated embeddings: `Laravel\Ai\Responses\EmbeddingsResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbeddingsResponse {
    /// One vector per input, in order.
    pub embeddings: Vec<Vec<f64>>,
    /// The tokens used.
    pub usage: Usage,
    /// The provider and model.
    pub meta: Meta,
}

impl EmbeddingsResponse {
    /// The first vector: `first()`.
    #[must_use]
    pub fn first(&self) -> Option<&Vec<f64>> {
        self.embeddings.first()
    }

    /// The number of vectors.
    #[must_use]
    pub fn len(&self) -> usize {
        self.embeddings.len()
    }

    /// Whether there are none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.embeddings.is_empty()
    }
}

/// An input to embed: text, or an image, audio, document or video file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum EmbeddingInput {
    /// Text.
    Text(String),
    /// A file.
    File(Box<File>),
}

impl EmbeddingInput {
    /// The text of a text input.
    pub fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::File(_) => None,
        }
    }
}

impl From<&str> for EmbeddingInput {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

impl From<String> for EmbeddingInput {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&String> for EmbeddingInput {
    fn from(text: &String) -> Self {
        Self::Text(text.clone())
    }
}

impl From<File> for EmbeddingInput {
    fn from(file: File) -> Self {
        Self::File(Box::new(file))
    }
}

/// A queued embeddings generation: `QueuedEmbeddingsPrompt`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueuedEmbeddingsPrompt {
    /// The inputs.
    pub inputs: Vec<EmbeddingInput>,
    /// The dimensions, when given.
    pub dimensions: Option<u32>,
    /// The providers and models, when given.
    pub providers: Option<Vec<(String, Option<String>)>>,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The provider options given as they are.
    pub provider_options: Map<String, Value>,
}

impl QueuedEmbeddingsPrompt {
    /// Whether a text input contains `text`: `contains()`.
    pub fn contains(&self, text: &str) -> bool {
        self.inputs
            .iter()
            .any(|input| input.text().is_some_and(|input| input.contains(text)))
    }
}

// ---------------------------------------------------------------------------------------------
// Fake
// ---------------------------------------------------------------------------------------------

/// What a faked generation returns: vectors, a whole response, or a function of the prompt.
#[derive(Clone)]
pub enum FakeEmbeddingsResponse {
    /// One vector per input.
    Vectors(Vec<Vec<f64>>),
    /// A whole response.
    Response(EmbeddingsResponse),
    /// A function of the prompt; `None` gives random vectors.
    Using(RespondToEmbeddings),
}

/// A function that answers a faked embeddings generation.
pub type RespondToEmbeddings = Arc<dyn Fn(&EmbeddingsPrompt) -> Option<FakeEmbeddingsResponse> + Send + Sync>;

impl std::fmt::Debug for FakeEmbeddingsResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Vectors(vectors) => formatter.debug_tuple("Vectors").field(vectors).finish(),
            Self::Response(response) => formatter.debug_tuple("Response").field(response).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl FakeEmbeddingsResponse {
    /// A response built from the prompt.
    pub fn using(respond: impl Fn(&EmbeddingsPrompt) -> Option<Self> + Send + Sync + 'static) -> Self {
        Self::Using(Arc::new(respond))
    }
}

impl From<Vec<Vec<f64>>> for FakeEmbeddingsResponse {
    fn from(vectors: Vec<Vec<f64>>) -> Self {
        Self::Vectors(vectors)
    }
}

impl From<EmbeddingsResponse> for FakeEmbeddingsResponse {
    fn from(response: EmbeddingsResponse) -> Self {
        Self::Response(response)
    }
}

enum Responses {
    List(Vec<FakeEmbeddingsResponse>),
    Using(RespondToEmbeddings),
}

struct FakeGateway {
    responses: Responses,
    index: usize,
    prevent_stray: bool,
}

/// The embeddings fakes of one application.
#[derive(Default)]
pub(crate) struct EmbeddingsFakes {
    gateway: Option<FakeGateway>,
    generated: Vec<EmbeddingsPrompt>,
    queued: Vec<QueuedEmbeddingsPrompt>,
}

fn with_fakes<T>(change: impl FnOnce(&mut EmbeddingsFakes) -> T) -> T {
    testing::state().with(|state| change(&mut state.embeddings))
}

/// Faked embeddings: `FakeEmbeddingGateway`, with PHP's assertions.
#[derive(Debug, Clone, Copy)]
pub struct EmbeddingsFake;

impl EmbeddingsFake {
    /// Whether a generation without a fake response left fails: `preventStrayEmbeddings()`.
    #[must_use]
    pub fn prevent_stray_embeddings(self, prevent: bool) -> Self {
        with_fakes(|fakes| {
            if let Some(gateway) = &mut fakes.gateway {
                gateway.prevent_stray = prevent;
            }
        });
        self
    }

    /// `assertGenerated()`.
    ///
    /// # Panics
    ///
    /// Panics when no generation matched.
    #[track_caller]
    pub fn assert_generated(&self, matches: impl Fn(&EmbeddingsPrompt) -> bool) {
        Embeddings::assert_generated(matches);
    }

    /// `assertNotGenerated()`.
    ///
    /// # Panics
    ///
    /// Panics when a generation matched.
    #[track_caller]
    pub fn assert_not_generated(&self, matches: impl Fn(&EmbeddingsPrompt) -> bool) {
        Embeddings::assert_not_generated(matches);
    }

    /// `assertNothingGenerated()`.
    ///
    /// # Panics
    ///
    /// Panics when something was generated.
    #[track_caller]
    pub fn assert_nothing_generated(&self) {
        Embeddings::assert_nothing_generated();
    }
}

/// `Embeddings::fakeEmbedding()`: a random vector of length 1.
pub fn fake_embedding(dimensions: u32) -> Vec<f64> {
    use rand::RngExt;
    let mut rng = rand::rng();
    let vector: Vec<f64> = (0..dimensions).map(|_| rng.random::<f64>() * 2.0 - 1.0).collect();
    let length = vector.iter().map(|value| value * value).sum::<f64>().sqrt();
    if length == 0.0 {
        return vector;
    }
    vector.into_iter().map(|value| value / length).collect()
}

// ---------------------------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------------------------

/// Generates embeddings for inputs: `Embeddings::for($inputs)` and `PendingEmbeddingsGeneration`.
///
/// ```ignore
/// use laravel_ai::Embeddings;
///
/// let response = Embeddings::for_inputs(["Napa Valley has great wine."]).dimensions(1536).await?;
/// let vector = response.first();
/// ```
#[derive(Debug, Clone)]
#[must_use = "embeddings are generated when awaited"]
pub struct Embeddings {
    inputs: Vec<EmbeddingInput>,
    dimensions: Option<u32>,
    timeout: u64,
    providers: Providers,
    provider_options: PerProvider,
    headers: PerProvider,
    should_cache: Option<bool>,
    cache_seconds: Option<u64>,
    cache_individually: Option<bool>,
}

impl Embeddings {
    /// Embeddings of these inputs, texts or files: `Embeddings::for`. A blank text fails when the
    /// embeddings are generated, as PHP's constructor does.
    pub fn for_inputs<I: Into<EmbeddingInput>>(inputs: impl IntoIterator<Item = I>) -> Self {
        Self {
            inputs: inputs.into_iter().map(Into::into).collect(),
            dimensions: None,
            timeout: 30,
            providers: Providers::default(),
            provider_options: PerProvider::None,
            headers: PerProvider::None,
            should_cache: None,
            cache_seconds: None,
            cache_individually: None,
        }
    }

    fn validate(&self) -> laravel::Result<()> {
        if self.inputs.is_empty() {
            return Err(
                AiError::InvalidArgument("At least one input is required to generate embeddings.".into()).into(),
            );
        }
        for (index, input) in self.inputs.iter().enumerate() {
            if input.text().is_some_and(|text| text.trim().is_empty()) {
                return Err(AiError::InvalidArgument(format!(
                    "The input at index {index} must be a non-blank string."
                ))
                .into());
            }
        }
        Ok(())
    }

    /// The vectors' dimensions: `dimensions($dimensions)`. The provider's default otherwise.
    pub fn dimensions(mut self, dimensions: u32) -> Self {
        self.dimensions = Some(dimensions);
        self
    }

    /// The timeout in seconds: `timeout($seconds)`. 30 by default.
    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }

    /// Caches the embeddings for `seconds` (the configured time, 30 days by default, for
    /// `None`), each input on its own unless `individually` says otherwise; `Some(0)` turns
    /// caching off: `cache($seconds, $individually)`.
    pub fn cache(mut self, seconds: Option<u64>, individually: Option<bool>) -> Self {
        if seconds == Some(0) {
            self.should_cache = Some(false);
            self.cache_seconds = None;
            self.cache_individually = None;
            return self;
        }
        self.should_cache = Some(true);
        self.cache_seconds = Some(seconds.unwrap_or_else(|| {
            config::current()
                .caching
                .embeddings
                .seconds
                .unwrap_or(DEFAULT_CACHE_SECONDS)
        }));
        self.cache_individually = individually.or(self.cache_individually);
        self
    }

    /// The provider or providers: `generate($provider)`, `default_for_embeddings` otherwise.
    pub fn provider(mut self, providers: impl Into<Providers>) -> Self {
        self.providers = providers.into();
        self
    }

    /// The model of a single provider: `generate(model: ...)`.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        if self.providers.is_empty() {
            self.providers = Providers::from(config::current().default_for_embeddings.clone());
        }
        for provider in &mut self.providers.0 {
            provider.1 = Some(model.clone());
        }
        self
    }

    /// Options merged into the request: `withProviderOptions()`.
    pub fn provider_options(self, options: impl Into<PerProvider>) -> Self {
        self.with_provider_options(options)
    }

    /// Options merged into the request: `withProviderOptions()`.
    pub fn with_provider_options(mut self, options: impl Into<PerProvider>) -> Self {
        self.provider_options = options.into();
        self
    }

    /// Headers sent with the request: `withHeaders()`.
    pub fn with_headers(mut self, headers: impl Into<PerProvider>) -> Self {
        self.headers = headers.into();
        self
    }

    /// Generates the embeddings: `generate()`.
    ///
    /// # Errors
    ///
    /// Fails for invalid inputs, when the provider can't embed them, or every provider failed.
    pub async fn generate(self) -> laravel::Result<EmbeddingsResponse> {
        self.validate()?;
        let default = config::current().default_for_embeddings.clone();
        with_failover(self.providers.clone(), default, |provider, model| {
            let pending = self.clone();
            async move {
                // `embeddings()`: a model given without dimensions needs a provider that picks them.
                let dimensions = match (&model, pending.dimensions) {
                    (Some(_), None) if matches!(provider.driver(), "openai-compatible" | "ollama") => 0,
                    (Some(_), None) => {
                        let error =
                            AiError::InvalidArgument("Dimensions must be provided when model is specified.".into());
                        return Err((error.into(), String::new()));
                    }
                    (_, Some(dimensions)) if dimensions > 0 => dimensions,
                    _ => provider.default_embeddings_dimensions(),
                };
                let model = model.unwrap_or_else(|| provider.default_embeddings_model());
                let model = provider
                    .required_model("embeddings", model)
                    .map_err(|error| (error, String::new()))?;
                let options = pending.provider_options.resolve(&provider);
                let headers = headers_of(&pending.headers.resolve(&provider));
                let result = if pending.should_cache_individually() {
                    pending
                        .generate_individually(&provider, &model, dimensions, &options, &headers)
                        .await
                } else {
                    pending
                        .generate_shared(&provider, &model, dimensions, &options, &headers)
                        .await
                };
                result.map_err(|error| (error, model))
            }
        })
        .await
    }

    /// Generates the embeddings on the queue, once the returned [`QueuedResponse`] is awaited:
    /// `queue()`.
    pub fn queue(self) -> QueuedResponse<EmbeddingsResponse> {
        let prompt = QueuedEmbeddingsPrompt {
            inputs: self.inputs.clone(),
            dimensions: self.dimensions,
            providers: (!self.providers.is_empty()).then(|| self.providers.0.clone()),
            timeout: self.timeout,
            provider_options: match &self.provider_options {
                PerProvider::Fixed(map) => map.clone(),
                _ => Map::new(),
            },
        };
        if Self::is_faked() {
            with_fakes(|fakes| fakes.queued.push(prompt.clone()));
        }
        let headers = match &self.headers {
            PerProvider::Fixed(map) => map.clone(),
            _ => Map::new(),
        };
        let cache = (self.should_cache, self.cache_seconds, self.cache_individually);
        QueuedResponse::dispatching(move |callbacks| async move {
            GenerateEmbeddings {
                prompt,
                headers,
                cache,
                callbacks,
            }
            .dispatch()
            .await?;
            Ok(())
        })
    }

    fn should_cache(&self) -> bool {
        self.should_cache
            .unwrap_or_else(|| config::current().caching.embeddings.cache)
    }

    fn should_cache_individually(&self) -> bool {
        self.should_cache()
            && self
                .cache_individually
                .unwrap_or_else(|| config::current().caching.embeddings.individually)
    }

    fn cache_ttl(&self) -> std::time::Duration {
        std::time::Duration::from_secs(
            self.cache_seconds
                .or(config::current().caching.embeddings.seconds)
                .unwrap_or(DEFAULT_CACHE_SECONDS),
        )
    }

    fn cache_store() -> laravel::Result<laravel::cache::Repository> {
        laravel::cache::store(&config::current().caching.embeddings.store)
    }

    async fn generate_shared(
        &self,
        provider: &Provider,
        model: &str,
        dimensions: u32,
        options: &Map<String, Value>,
        headers: &[(String, String)],
    ) -> laravel::Result<EmbeddingsResponse> {
        let key = if self.should_cache() {
            let mut inputs = Vec::new();
            for input in &self.inputs {
                inputs.push(normalize_input(input).await?);
            }
            Some(cache_key(
                provider,
                model,
                dimensions,
                options,
                "inputs",
                Value::Array(inputs),
            ))
        } else {
            None
        };
        if let Some(key) = &key
            && let Some(cached) = Self::cache_store()?.get::<String>(key).await?
        {
            let cached: Value = serde_json::from_str(&cached)?;
            return Ok(EmbeddingsResponse {
                embeddings: serde_json::from_value(cached["embeddings"].clone()).unwrap_or_default(),
                usage: Usage::default(),
                meta: Meta::new(
                    cached["meta"]["provider"].as_str().unwrap_or_default(),
                    cached["meta"]["model"].as_str().unwrap_or_default(),
                ),
            });
        }
        let response = embeddings(
            provider,
            &self.inputs,
            dimensions,
            model,
            self.timeout,
            options,
            headers,
        )
        .await?;
        if let Some(key) = &key {
            let encoded = json!({
                "embeddings": response.embeddings,
                "usage": { "prompt_tokens": response.usage.input_tokens, "completion_tokens": response.usage.output_tokens },
                "meta": { "provider": response.meta.provider, "model": response.meta.model, "citations": [] },
            });
            Self::cache_store()?
                .put(key, encoded.to_string(), self.cache_ttl())
                .await?;
        }
        Ok(response)
    }

    async fn generate_individually(
        &self,
        provider: &Provider,
        model: &str,
        dimensions: u32,
        options: &Map<String, Value>,
        headers: &[(String, String)],
    ) -> laravel::Result<EmbeddingsResponse> {
        let mut keys = Vec::new();
        for input in &self.inputs {
            keys.push(cache_key(
                provider,
                model,
                dimensions,
                options,
                "input",
                normalize_input(input).await?,
            ));
        }
        let store = Self::cache_store()?;
        let mut unique: Vec<String> = Vec::new();
        for key in &keys {
            if !unique.contains(key) {
                unique.push(key.clone());
            }
        }
        let values: Vec<Option<String>> = store.many(&unique).await?;
        let found: std::collections::HashMap<&String, Vec<f64>> = unique
            .iter()
            .zip(values)
            .filter_map(|(key, value)| Some((key, serde_json::from_str(&value?).ok()?)))
            .collect();
        let mut vectors: Vec<Option<Vec<f64>>> = keys.iter().map(|key| found.get(key).cloned()).collect();
        if vectors.iter().all(Option::is_some) {
            return Ok(EmbeddingsResponse {
                embeddings: vectors.into_iter().flatten().collect(),
                usage: Usage::default(),
                meta: Meta::new(provider.name(), model),
            });
        }
        let missing: Vec<usize> = (0..vectors.len()).filter(|index| vectors[*index].is_none()).collect();
        let uncached: Vec<EmbeddingInput> = missing.iter().map(|index| self.inputs[*index].clone()).collect();
        let response = embeddings(provider, &uncached, dimensions, model, self.timeout, options, headers).await?;
        if response.embeddings.len() != uncached.len() {
            // `EmbeddingsCountMismatchException`.
            return Err(AiError::Provider(format!(
                "Provider returned {} embeddings for {} inputs.",
                response.embeddings.len(),
                uncached.len()
            ))
            .into());
        }
        let values: Vec<(String, String)> = missing
            .iter()
            .zip(&response.embeddings)
            .map(|(index, embedding)| (keys[*index].clone(), json!(embedding).to_string()))
            .collect();
        store.put_many(values, self.cache_ttl()).await?;
        for (index, embedding) in missing.into_iter().zip(response.embeddings) {
            vectors[index] = Some(embedding);
        }
        Ok(EmbeddingsResponse {
            embeddings: vectors.into_iter().flatten().collect(),
            usage: response.usage,
            meta: response.meta,
        })
    }

    /// Fakes embeddings, answered with `responses` in order, then random unit vectors:
    /// `Embeddings::fake()`.
    pub fn fake() -> EmbeddingsFake {
        Self::fake_with(Responses::List(Vec::new()))
    }

    /// Fakes embeddings, answered with `responses` in order, then random vectors.
    pub fn fake_with_responses<T: Into<FakeEmbeddingsResponse>>(
        responses: impl IntoIterator<Item = T>,
    ) -> EmbeddingsFake {
        Self::fake_with(Responses::List(responses.into_iter().map(Into::into).collect()))
    }

    /// Fakes embeddings, answered by `respond`.
    pub fn fake_using(
        respond: impl Fn(&EmbeddingsPrompt) -> Option<FakeEmbeddingsResponse> + Send + Sync + 'static,
    ) -> EmbeddingsFake {
        Self::fake_with(Responses::Using(Arc::new(respond)))
    }

    fn fake_with(responses: Responses) -> EmbeddingsFake {
        with_fakes(|fakes| {
            fakes.gateway = Some(FakeGateway {
                responses,
                index: 0,
                prevent_stray: false,
            });
        });
        EmbeddingsFake
    }

    /// Whether embeddings are faked: `isFaked()`.
    pub fn is_faked() -> bool {
        laravel::context::Context::current().is_some() && with_fakes(|fakes| fakes.gateway.is_some())
    }

    /// `assertGenerated()`.
    ///
    /// # Panics
    ///
    /// Panics when no generation matched.
    #[track_caller]
    pub fn assert_generated(matches: impl Fn(&EmbeddingsPrompt) -> bool) {
        assert!(
            with_fakes(|fakes| fakes.generated.iter().any(matches)),
            "An expected embeddings generation was not recorded."
        );
    }

    /// `assertNotGenerated()`.
    ///
    /// # Panics
    ///
    /// Panics when a generation matched.
    #[track_caller]
    pub fn assert_not_generated(matches: impl Fn(&EmbeddingsPrompt) -> bool) {
        assert!(
            !with_fakes(|fakes| fakes.generated.iter().any(matches)),
            "An unexpected embeddings generation was recorded."
        );
    }

    /// `assertNothingGenerated()`.
    ///
    /// # Panics
    ///
    /// Panics when something was generated.
    #[track_caller]
    pub fn assert_nothing_generated() {
        assert!(
            with_fakes(|fakes| fakes.generated.is_empty()),
            "Unexpected embeddings generations were recorded."
        );
    }

    /// `assertQueued()`.
    ///
    /// # Panics
    ///
    /// Panics when no queued generation matched.
    #[track_caller]
    pub fn assert_queued(matches: impl Fn(&QueuedEmbeddingsPrompt) -> bool) {
        assert!(
            with_fakes(|fakes| fakes.queued.iter().any(matches)),
            "An expected queued embeddings generation was not recorded."
        );
    }

    /// `assertNotQueued()`.
    ///
    /// # Panics
    ///
    /// Panics when a queued generation matched.
    #[track_caller]
    pub fn assert_not_queued(matches: impl Fn(&QueuedEmbeddingsPrompt) -> bool) {
        assert!(
            !with_fakes(|fakes| fakes.queued.iter().any(matches)),
            "An unexpected queued embeddings generation was recorded."
        );
    }

    /// `assertNothingQueued()`.
    ///
    /// # Panics
    ///
    /// Panics when something was queued.
    #[track_caller]
    pub fn assert_nothing_queued() {
        assert!(
            with_fakes(|fakes| fakes.queued.is_empty()),
            "Unexpected queued embeddings generations were recorded."
        );
    }
}

impl IntoFuture for Embeddings {
    type Output = laravel::Result<EmbeddingsResponse>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(self.generate())
    }
}

/// `GeneratesEmbeddings::embeddings()`: the gateway, or the fake, between the events.
async fn embeddings(
    provider: &Provider,
    inputs: &[EmbeddingInput],
    dimensions: u32,
    model: &str,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    let invocation_id = laravel::str::uuid7().to_string();
    let prompt = EmbeddingsPrompt {
        inputs: inputs.to_vec(),
        dimensions,
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        timeout,
        provider_options: options.clone(),
    };
    let faked = Embeddings::is_faked();
    if faked {
        with_fakes(|fakes| fakes.generated.push(prompt.clone()));
    } else {
        validate_inputs(provider, inputs, model)?;
    }
    events::dispatch(GeneratingEmbeddings {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        prompt: prompt.clone(),
    })
    .await?;
    let result = if faked {
        fake_embeddings(provider, model, &prompt)
    } else {
        gateway::generate_embeddings(provider, model, inputs, dimensions, timeout, options, headers).await
    };
    match result {
        Ok(response) => {
            events::dispatch(EmbeddingsGenerated {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                response: response.clone(),
            })
            .await?;
            Ok(response)
        }
        Err(error) => {
            events::dispatch(events::EmbeddingsFailed {
                invocation_id,
                provider: provider.name().to_owned(),
                model: model.to_owned(),
                prompt,
                error: error.to_string(),
            })
            .await?;
            Err(error)
        }
    }
}

/// `validateEmbeddingInputs()`: only Gemini's and VoyageAI's multimodal models take files.
fn validate_inputs(provider: &Provider, inputs: &[EmbeddingInput], model: &str) -> laravel::Result<()> {
    if provider.driver() == "voyageai" {
        for input in inputs {
            let EmbeddingInput::File(file) = input else { continue };
            match (&file.kind, &file.source) {
                (FileKind::Image, source) if !matches!(source, FileSource::Provider { .. }) => {
                    if !matches!(model, "voyage-multimodal-3.5" | "voyage-multimodal-3") {
                        return Err(AiError::InvalidArgument(format!(
                            "Model [{model}] does not support Voyage AI image embeddings. Use [voyage-multimodal-3.5] or [voyage-multimodal-3]."
                        ))
                        .into());
                    }
                }
                (FileKind::Video, _) => {
                    if model != "voyage-multimodal-3.5" {
                        return Err(AiError::InvalidArgument(format!(
                            "Model [{model}] does not support Voyage AI video embeddings. Use [voyage-multimodal-3.5]."
                        ))
                        .into());
                    }
                }
                _ => {
                    return Err(AiError::InvalidArgument(
                        "Provider [voyageai] only supports text, image, and video embeddings inputs.".into(),
                    )
                    .into());
                }
            }
        }
        return Ok(());
    }
    if provider.driver() == "gemini" {
        let model = model.strip_prefix("models/").unwrap_or(model);
        if inputs.iter().any(|input| input.text().is_none())
            && !matches!(model, "gemini-embedding-2" | "gemini-embedding-2-preview")
        {
            return Err(AiError::InvalidArgument(format!(
                "Model [{model}] does not support Gemini multimodal embeddings. Use [gemini-embedding-2] or [gemini-embedding-2-preview]."
            ))
            .into());
        }
        return Ok(());
    }
    if inputs.iter().any(|input| input.text().is_none()) {
        return Err(AiError::InvalidArgument(format!(
            "Provider [{}] only supports text embeddings inputs.",
            provider.driver()
        ))
        .into());
    }
    Ok(())
}

fn fake_embeddings(provider: &Provider, model: &str, prompt: &EmbeddingsPrompt) -> laravel::Result<EmbeddingsResponse> {
    let (response, prevent) = with_fakes(|fakes| {
        let Some(gateway) = fakes.gateway.as_mut() else {
            return (None, false);
        };
        let response = match &gateway.responses {
            Responses::List(list) => list.get(gateway.index).cloned(),
            Responses::Using(respond) => respond(prompt),
        };
        gateway.index += 1;
        (response, gateway.prevent_stray)
    });
    let mut response = response;
    while let Some(FakeEmbeddingsResponse::Using(respond)) = response {
        response = respond(prompt);
    }
    let vectors = match response {
        Some(FakeEmbeddingsResponse::Response(response)) => return Ok(response),
        Some(FakeEmbeddingsResponse::Vectors(vectors)) => vectors,
        Some(FakeEmbeddingsResponse::Using(_)) => unreachable!("functions are called above"),
        None if prevent => {
            return Err(AiError::Unsupported("Attempted embedding generation without a fake response.".into()).into());
        }
        None => {
            if prompt.dimensions == 0 {
                return Err(AiError::Unsupported(
                    "Unable to generate fake embeddings without positive dimensions. Configure embedding dimensions or provide a fake response.".into(),
                )
                .into());
            }
            prompt
                .inputs
                .iter()
                .map(|_| fake_embedding(prompt.dimensions))
                .collect()
        }
    };
    Ok(EmbeddingsResponse {
        embeddings: vectors,
        usage: Usage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

// ---------------------------------------------------------------------------------------------
// Cache keys
// ---------------------------------------------------------------------------------------------

/// `json_encode()`: slashes and non-ASCII escaped, as PHP writes them by default.
fn php_json(value: &Value) -> String {
    let mut out = String::new();
    for character in value.to_string().chars() {
        match character {
            '/' => out.push_str("\\/"),
            c if (c as u32) > 0x7F => {
                let mut units = [0u16; 2];
                for unit in c.encode_utf16(&mut units) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
            c => out.push(c),
        }
    }
    out
}

fn sha256(text: &[u8]) -> String {
    Sha256::digest(text).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `normalizeForFingerprint()`: object keys sorted, recursively.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|key| (key.clone(), sorted(&map[key]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// `cacheKey()` and `individualCacheKey()`.
fn cache_key(
    provider: &Provider,
    model: &str,
    dimensions: u32,
    options: &Map<String, Value>,
    field: &str,
    inputs: Value,
) -> String {
    let fingerprint = if options.is_empty() {
        String::new()
    } else {
        sha256(php_json(&sorted(&Value::Object(options.clone()))).as_bytes())
    };
    let mut key = Map::new();
    key.insert("driver".into(), json!(provider.driver()));
    key.insert("model".into(), json!(model));
    key.insert("dimensions".into(), json!(dimensions));
    key.insert("options".into(), json!(fingerprint));
    key.insert(field.into(), inputs);
    format!(
        "laravel-embeddings:{}",
        sha256(php_json(&Value::Object(key)).as_bytes())
    )
}

/// `normalizeInputForCache()`.
async fn normalize_input(input: &EmbeddingInput) -> laravel::Result<Value> {
    let file = match input {
        EmbeddingInput::Text(text) => return Ok(json!({ "type": "text", "value": text })),
        EmbeddingInput::File(file) => file,
    };
    let kind = match file.kind {
        FileKind::Image => "image",
        FileKind::Audio => "audio",
        FileKind::Document => "document",
        FileKind::Video => "video",
    };
    Ok(match &file.source {
        FileSource::Provider { id } => json!({ "type": kind, "source": "provider", "id": id, "name": file.name }),
        FileSource::Remote { url } => {
            json!({ "type": kind, "source": "remote", "url": url, "mime": file.mime, "name": file.file_name() })
        }
        _ => {
            let content = file.content().await?;
            json!({
                "type": kind,
                "source": "content",
                "hash": sha256(&content),
                "mime": file.mime_type(Some(&content)),
                "name": file.file_name(),
            })
        }
    })
}

// ---------------------------------------------------------------------------------------------
// Queue
// ---------------------------------------------------------------------------------------------

/// Generates queued embeddings: the `GenerateEmbeddings` job.
#[derive(Debug, Clone, Serialize, Deserialize, laravel::queue::Queueable)]
pub struct GenerateEmbeddings {
    callbacks: Callbacks,
    prompt: QueuedEmbeddingsPrompt,
    headers: Map<String, Value>,
    cache: (Option<bool>, Option<u64>, Option<bool>),
}

#[laravel::queue::job(name = "laravel-ai.generate-embeddings")]
impl GenerateEmbeddings {
    async fn handle(self) -> laravel::Result<()> {
        let prompt = self.prompt;
        let mut pending = Embeddings::for_inputs(prompt.inputs)
            .timeout(prompt.timeout)
            .with_provider_options(prompt.provider_options)
            .with_headers(self.headers);
        pending.dimensions = prompt.dimensions;
        (pending.should_cache, pending.cache_seconds, pending.cache_individually) = self.cache;
        if let Some(providers) = prompt.providers {
            pending.providers = Providers(providers);
        }
        let response = pending.generate().await?;
        self.callbacks.then(&response).await
    }

    async fn failed(self, error: &laravel::Error) -> laravel::Result<()> {
        self.callbacks.catch(error).await
    }
}
