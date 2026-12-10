//! Reranking: `Laravel\Ai\Reranking`, with Cohere, Jina, VoyageAI and OpenRouter, the events and
//! the fake.

use std::sync::Arc;

use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config;
use crate::data::Meta;
use crate::error::AiError;
use crate::events;
use crate::gateway::{DEFAULT_ERROR_HANDLING, client, json_body, send};
use crate::lab::{Provider, Providers};
use crate::media::{PerProvider, headers_of, unsupported, with_failover};
use crate::testing;

/// A document and its relevance: `RankedDocument`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedDocument {
    /// Its position among the documents given.
    pub index: usize,
    /// The document.
    pub document: String,
    /// The relevance score.
    pub score: f64,
}

impl std::fmt::Display for RankedDocument {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.document)
    }
}

/// Usage of a reranking: `RerankingUsage`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct RerankingUsage {
    /// The input tokens.
    pub input_tokens: u64,
    /// The search units billed, for Cohere and OpenRouter.
    pub search_units: Option<f64>,
}

/// Documents ordered by relevance: `RerankingResponse`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RerankingResponse {
    /// The documents, most relevant first.
    pub results: Vec<RankedDocument>,
    /// The usage.
    pub usage: RerankingUsage,
    /// The provider and model.
    pub meta: Meta,
}

impl RerankingResponse {
    /// The most relevant document: `first()`.
    pub fn first(&self) -> Option<&RankedDocument> {
        self.results.first()
    }

    /// The documents' texts, most relevant first: `documents()`.
    pub fn documents(&self) -> Vec<&str> {
        self.results.iter().map(|result| result.document.as_str()).collect()
    }

    /// The number of results: `count()`.
    pub fn len(&self) -> usize {
        self.results.len()
    }

    /// Whether there are no results.
    pub fn is_empty(&self) -> bool {
        self.results.is_empty()
    }
}

impl<'a> IntoIterator for &'a RerankingResponse {
    type Item = &'a RankedDocument;
    type IntoIter = std::slice::Iter<'a, RankedDocument>;

    fn into_iter(self) -> Self::IntoIter {
        self.results.iter()
    }
}

/// A reranking, as listeners and fakes see it: `RerankingPrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct RerankingPrompt {
    /// The documents.
    pub documents: Vec<String>,
    /// The query.
    pub query: String,
    /// How many results at most.
    pub limit: Option<usize>,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The provider options.
    pub provider_options: Map<String, Value>,
}

impl RerankingPrompt {
    /// Whether the query contains `text`: `contains()`.
    pub fn contains(&self, text: &str) -> bool {
        self.query.contains(text)
    }

    /// Whether a document contains `text`: `documentsContain()`.
    pub fn documents_contain(&self, text: &str) -> bool {
        self.documents.iter().any(|document| document.contains(text))
    }

    /// The number of documents: `count()`.
    pub fn len(&self) -> usize {
        self.documents.len()
    }

    /// Whether there are no documents.
    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// Fake
// ---------------------------------------------------------------------------------------------

/// What a faked reranking returns: ranked documents, a whole response, or a function of the
/// prompt.
#[derive(Clone)]
pub enum FakeRerankingResponse {
    /// Ranked documents.
    Ranked(Vec<RankedDocument>),
    /// A whole response.
    Response(RerankingResponse),
    /// A function of the prompt; `None` gives a random ranking.
    Using(RespondToReranking),
}

/// A function that answers a faked reranking.
pub type RespondToReranking = Arc<dyn Fn(&RerankingPrompt) -> Option<FakeRerankingResponse> + Send + Sync>;

impl std::fmt::Debug for FakeRerankingResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ranked(ranked) => formatter.debug_tuple("Ranked").field(ranked).finish(),
            Self::Response(response) => formatter.debug_tuple("Response").field(response).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl FakeRerankingResponse {
    /// A response built from the prompt.
    pub fn using(respond: impl Fn(&RerankingPrompt) -> Option<Self> + Send + Sync + 'static) -> Self {
        Self::Using(Arc::new(respond))
    }
}

impl From<Vec<RankedDocument>> for FakeRerankingResponse {
    fn from(ranked: Vec<RankedDocument>) -> Self {
        Self::Ranked(ranked)
    }
}

impl From<RerankingResponse> for FakeRerankingResponse {
    fn from(response: RerankingResponse) -> Self {
        Self::Response(response)
    }
}

enum Responses {
    List(Vec<FakeRerankingResponse>),
    Using(RespondToReranking),
}

struct FakeGateway {
    responses: Responses,
    index: usize,
    prevent_stray: bool,
}

/// The reranking fakes of one application.
#[derive(Default)]
pub(crate) struct RerankingFakes {
    gateway: Option<FakeGateway>,
    recorded: Vec<RerankingPrompt>,
}

fn with_fakes<T>(change: impl FnOnce(&mut RerankingFakes) -> T) -> T {
    testing::state().with(|state| change(&mut state.reranking))
}

/// Faked reranking: `FakeRerankingGateway`.
#[derive(Debug, Clone, Copy)]
pub struct RerankingFake;

impl RerankingFake {
    /// Whether a reranking without a fake response left fails: `preventStrayRerankings()`.
    #[must_use]
    pub fn prevent_stray_rerankings(self, prevent: bool) -> Self {
        with_fakes(|fakes| {
            if let Some(gateway) = &mut fakes.gateway {
                gateway.prevent_stray = prevent;
            }
        });
        self
    }
}

/// Reranking: `Laravel\Ai\Reranking`.
#[derive(Debug, Clone, Copy)]
pub struct Reranking;

impl Reranking {
    /// Documents to rerank: `Reranking::of()`.
    ///
    /// # Errors
    ///
    /// Fails without documents or for a blank one.
    pub fn of<S: Into<String>>(documents: impl IntoIterator<Item = S>) -> laravel::Result<PendingReranking> {
        let documents: Vec<String> = documents.into_iter().map(Into::into).collect();
        if documents.is_empty() {
            return Err(AiError::InvalidArgument("At least one document is required to rerank.".into()).into());
        }
        if let Some(index) = documents.iter().position(|document| document.trim().is_empty()) {
            return Err(AiError::InvalidArgument(format!(
                "Each document to rerank must be a non-blank string (index {index})."
            ))
            .into());
        }
        Ok(PendingReranking {
            documents,
            limit: None,
            timeout: 30,
            providers: Providers::default(),
            provider_options: PerProvider::None,
            headers: PerProvider::None,
        })
    }

    /// Fakes reranking, answered with `responses` in order, then with random rankings:
    /// `Reranking::fake()`.
    pub fn fake<T: Into<FakeRerankingResponse>>(responses: impl IntoIterator<Item = T>) -> RerankingFake {
        Self::fake_with(Responses::List(responses.into_iter().map(Into::into).collect()))
    }

    /// Fakes reranking, answered by `respond`.
    pub fn fake_using(
        respond: impl Fn(&RerankingPrompt) -> Option<FakeRerankingResponse> + Send + Sync + 'static,
    ) -> RerankingFake {
        Self::fake_with(Responses::Using(Arc::new(respond)))
    }

    fn fake_with(responses: Responses) -> RerankingFake {
        with_fakes(|fakes| {
            fakes.gateway = Some(FakeGateway {
                responses,
                index: 0,
                prevent_stray: false,
            });
        });
        RerankingFake
    }

    /// Whether reranking is faked: `isFaked()`.
    pub fn is_faked() -> bool {
        laravel::context::Context::current().is_some() && with_fakes(|fakes| fakes.gateway.is_some())
    }

    /// `assertReranked()`.
    ///
    /// # Panics
    ///
    /// Panics when no reranking matched.
    #[track_caller]
    pub fn assert_reranked(matches: impl Fn(&RerankingPrompt) -> bool) {
        assert!(
            with_fakes(|fakes| fakes.recorded.iter().any(matches)),
            "An expected reranking was not recorded."
        );
    }

    /// `assertNotReranked()`.
    ///
    /// # Panics
    ///
    /// Panics when a reranking matched.
    #[track_caller]
    pub fn assert_not_reranked(matches: impl Fn(&RerankingPrompt) -> bool) {
        assert!(
            !with_fakes(|fakes| fakes.recorded.iter().any(matches)),
            "An unexpected reranking was recorded."
        );
    }

    /// `assertNothingReranked()`.
    ///
    /// # Panics
    ///
    /// Panics when something was reranked.
    #[track_caller]
    pub fn assert_nothing_reranked() {
        assert!(
            with_fakes(|fakes| fakes.recorded.is_empty()),
            "Unexpected rerankings were recorded."
        );
    }
}

/// A reranking: `PendingReranking`.
#[derive(Debug, Clone)]
pub struct PendingReranking {
    documents: Vec<String>,
    limit: Option<usize>,
    timeout: u64,
    providers: Providers,
    provider_options: PerProvider,
    headers: PerProvider,
}

impl PendingReranking {
    /// How many results at most: `limit()`.
    #[must_use]
    pub fn limit(mut self, limit: Option<usize>) -> Self {
        self.limit = limit;
        self
    }

    /// The timeout in seconds, 30 by default: `timeout()`.
    #[must_use]
    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }

    /// The provider or providers: `rerank($query, $provider)`.
    #[must_use]
    pub fn provider(mut self, providers: impl Into<Providers>) -> Self {
        self.providers = providers.into();
        self
    }

    /// The model of a single provider: `rerank(model: ...)`.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        if self.providers.is_empty() {
            self.providers = Providers::from(config::current().default_for_reranking.clone());
        }
        for provider in &mut self.providers.0 {
            provider.1 = Some(model.clone());
        }
        self
    }

    /// `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: impl Into<PerProvider>) -> Self {
        self.provider_options = options.into();
        self
    }

    /// `withHeaders()`.
    #[must_use]
    pub fn with_headers(mut self, headers: impl Into<PerProvider>) -> Self {
        self.headers = headers.into();
        self
    }

    /// Orders the documents by relevance to `query`: `rerank()`.
    ///
    /// # Errors
    ///
    /// Fails when the provider can't rerank, or every provider failed.
    pub async fn rerank(self, query: impl Into<String>) -> laravel::Result<RerankingResponse> {
        let query = query.into();
        let default = config::current().default_for_reranking.clone();
        with_failover(self.providers.clone(), default, |provider, model| {
            let pending = self.clone();
            let query = query.clone();
            async move {
                let options = pending.provider_options.resolve(&provider);
                let headers = headers_of(&pending.headers.resolve(&provider));
                let model = model.unwrap_or_else(|| default_reranking_model(&provider));
                rerank(&provider, &model, pending, query, options, headers)
                    .await
                    .map_err(|error| (error, model))
            }
        })
        .await
    }
}

fn default_reranking_model(provider: &Provider) -> String {
    provider
        .config()
        .get("models.reranking.default")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            match provider.driver() {
                "jina" => "jina-reranker-v3.5",
                "voyageai" => "rerank-3",
                "openrouter" => "cohere/rerank-4-pro",
                "bedrock" => "cohere.rerank-v3-5:0",
                _ => "rerank-v4.0-pro",
            }
            .to_owned()
        })
}

/// `Reranks::rerank()`: the gateway, or the fake, between the events.
async fn rerank(
    provider: &Provider,
    model: &str,
    pending: PendingReranking,
    query: String,
    provider_options: Map<String, Value>,
    headers: Vec<(String, String)>,
) -> laravel::Result<RerankingResponse> {
    let invocation_id = laravel::str::uuid7().to_string();
    let prompt = RerankingPrompt {
        documents: pending.documents,
        query,
        limit: pending.limit,
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        timeout: pending.timeout,
        provider_options,
    };
    let faked = Reranking::is_faked();
    if faked {
        with_fakes(|fakes| fakes.recorded.push(prompt.clone()));
    }
    events::dispatch(events::Reranking {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        prompt: prompt.clone(),
    })
    .await?;
    let result = if faked {
        fake_rerank(provider, model, &prompt)
    } else {
        gateway_rerank(provider, &prompt, headers).await
    };
    match result {
        Ok(response) => {
            events::dispatch(events::Reranked {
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
            events::dispatch(events::RerankingFailed {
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

fn fake_rerank(provider: &Provider, model: &str, prompt: &RerankingPrompt) -> laravel::Result<RerankingResponse> {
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
    while let Some(FakeRerankingResponse::Using(respond)) = response {
        response = respond(prompt);
    }
    let ranked = match response {
        Some(FakeRerankingResponse::Response(response)) => return Ok(response),
        Some(FakeRerankingResponse::Ranked(ranked)) => ranked,
        Some(FakeRerankingResponse::Using(_)) => unreachable!("functions are called above"),
        None if prevent => {
            return Err(AiError::Unsupported("Attempted reranking without a fake response.".into()).into());
        }
        None => {
            // `generateFakeRanking()`: a shuffled ranking with falling scores.
            let mut indices: Vec<usize> = (0..prompt.documents.len()).collect();
            indices.shuffle(&mut rand::rng());
            indices.truncate(prompt.limit.unwrap_or(prompt.documents.len()));
            let count = indices.len();
            indices
                .into_iter()
                .enumerate()
                .map(|(position, index)| RankedDocument {
                    index,
                    document: prompt.documents[index].clone(),
                    #[allow(clippy::cast_precision_loss)]
                    score: 1.0 - (position as f64 * (1.0 / count as f64)),
                })
                .collect()
        }
    };
    Ok(RerankingResponse {
        results: ranked,
        usage: RerankingUsage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

/// The reranking gateways of Cohere, Jina, VoyageAI and OpenRouter.
async fn gateway_rerank(
    provider: &Provider,
    prompt: &RerankingPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<RerankingResponse> {
    if provider.driver() == "bedrock" {
        return crate::gateway::bedrock::rerank(provider, prompt, &headers).await;
    }
    let (base, limit_key, path) = match provider.driver() {
        "cohere" => ("https://api.cohere.com/v2", "top_n", "/rerank"),
        "jina" => ("https://api.jina.ai/v1", "top_n", "/rerank"),
        "voyageai" => ("https://api.voyageai.com/v1", "top_k", "/rerank"),
        "openrouter" => ("https://openrouter.ai/api/v1", "top_n", "rerank"),
        _ => return Err(unsupported(provider, "reranking")),
    };
    let url = provider.config().url.clone().unwrap_or_else(|| base.to_owned());
    let key = provider.config().key.clone().unwrap_or_default();
    let mut default_headers = vec![("Authorization".to_owned(), format!("Bearer {key}"))];
    if provider.driver() == "openrouter" {
        for (option, header) in [("http_referer", "HTTP-Referer"), ("x_title", "X-OpenRouter-Title")] {
            if let Some(value) = provider.config().get(option).and_then(Value::as_str) {
                default_headers.push((header.to_owned(), value.to_owned()));
            }
        }
    }
    let mut body = prompt.provider_options.clone();
    body.insert("model".into(), json!(prompt.model));
    body.insert("query".into(), json!(prompt.query));
    body.insert("documents".into(), json!(prompt.documents));
    match prompt.limit.filter(|limit| *limit > 0) {
        Some(limit) => {
            body.insert(limit_key.into(), json!(limit));
        }
        None => {
            body.remove(limit_key);
        }
    }
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        let mut request = client(provider, &url, default_headers.clone(), prompt.timeout);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        request.post(path).json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    let results_key = if provider.driver() == "voyageai" {
        "data"
    } else {
        "results"
    };
    let results = data[results_key]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|result| {
            let index = usize::try_from(result["index"].as_u64()?).ok()?;
            Some(RankedDocument {
                index,
                document: prompt.documents.get(index)?.clone(),
                score: result["relevance_score"].as_f64().unwrap_or(0.0),
            })
        })
        .collect();
    let usage = match provider.driver() {
        "cohere" => RerankingUsage {
            input_tokens: data["meta"]["billed_units"]["input_tokens"].as_u64().unwrap_or(0),
            search_units: data["meta"]["billed_units"]["search_units"].as_f64(),
        },
        "openrouter" => RerankingUsage {
            input_tokens: data["usage"]["total_tokens"].as_u64().unwrap_or(0),
            search_units: data["usage"]["search_units"].as_f64(),
        },
        _ => RerankingUsage {
            input_tokens: data["usage"]["total_tokens"].as_u64().unwrap_or(0),
            search_units: None,
        },
    };
    Ok(RerankingResponse {
        results,
        usage,
        meta: Meta::new(provider.name(), &prompt.model),
    })
}
