//! What PHP adds to `Str`, `Stringable` and `Collection` as macros: `toEmbeddings`, `toAudio`,
//! `summarize`, `decide` and `rerank`, as extension traits.
//!
//! ```ignore
//! use laravel_ai::support::{AiCollection, AiStr};
//!
//! let summary = article.summarize(3).await?;
//! let spam = message.decide("Is this spam?").threshold(0.8).await?;
//! let vector = "Napa Valley has great wine.".to_embeddings().await?;
//! let ranked = posts.rerank(|post| post.body.clone(), "Rust web frameworks").limit(3).await?;
//! ```

use std::future::{Future, IntoFuture};
use std::pin::Pin;

use serde_json::{Map, Value};

use crate::agent::Agent;
use crate::classification::{Classification, CollectionChoice, Question};
use crate::embeddings::Embeddings;
use crate::lab::Providers;
use crate::media::{Audio, PendingAudioGeneration};
use crate::reranking::Reranking;

type Pending<'a, T> = Pin<Box<dyn Future<Output = laravel::Result<T>> + Send + 'a>>;

/// Summarizes text in a few sentences, with the cheapest model: `Laravel\Ai\Agents\SummarizeAgent`.
#[derive(Debug, Clone, Copy)]
pub struct SummarizeAgent {
    sentences: u32,
}

impl SummarizeAgent {
    /// In no more than `sentences` sentences, at least one.
    pub fn new(sentences: u32) -> Self {
        Self {
            sentences: sentences.max(1),
        }
    }
}

impl Default for SummarizeAgent {
    fn default() -> Self {
        Self::new(3)
    }
}

impl Agent for SummarizeAgent {
    fn instructions(&self) -> String {
        let noun = if self.sentences == 1 { "sentence" } else { "sentences" };
        format!(
            "Summarize the given text in no more than {} {noun}. Respond with only the summary and nothing else.",
            self.sentences
        )
    }

    fn use_cheapest_model(&self) -> bool {
        true
    }
}

/// The `Str` and `Stringable` macros.
pub trait AiStr {
    /// The text's embedding vector: `Str::of($text)->toEmbeddings()`.
    fn to_embeddings(&self) -> ToEmbeddings;

    /// The text spoken: `Str::of($text)->toAudio()`.
    ///
    /// # Errors
    ///
    /// Fails for empty text.
    fn to_audio(&self) -> laravel::Result<PendingAudioGeneration>;

    /// A summary in no more than `sentences` sentences: `Str::summarize($text, $sentences)`.
    fn summarize(&self, sentences: u32) -> Summarize;

    /// Whether the answer to a yes or no question about the text is yes: `Str::decide($text, $question)`.
    fn decide(&self, question: impl Into<String>) -> Decide;
}

impl AiStr for str {
    fn to_embeddings(&self) -> ToEmbeddings {
        ToEmbeddings {
            request: Embeddings::for_inputs([self.to_owned()]),
        }
    }

    fn to_audio(&self) -> laravel::Result<PendingAudioGeneration> {
        Audio::of(self)
    }

    fn summarize(&self, sentences: u32) -> Summarize {
        Summarize {
            text: self.to_owned(),
            sentences,
            provider: None,
            model: None,
            timeout: None,
        }
    }

    fn decide(&self, question: impl Into<String>) -> Decide {
        Decide {
            text: self.to_owned(),
            question: question.into(),
            criteria: Map::new(),
            threshold: 0.5,
            provider: None,
            model: None,
            timeout: None,
        }
    }
}

/// The embedding vector of a text: `toEmbeddings()`. Await it.
pub struct ToEmbeddings {
    request: Embeddings,
}

impl ToEmbeddings {
    /// `toEmbeddings(dimensions: ...)`.
    #[must_use]
    pub fn dimensions(self, dimensions: u32) -> Self {
        Self {
            request: self.request.dimensions(dimensions),
        }
    }

    /// `toEmbeddings(provider: ...)`.
    #[must_use]
    pub fn provider(self, providers: impl Into<Providers>) -> Self {
        Self {
            request: self.request.provider(providers),
        }
    }

    /// `toEmbeddings(model: ...)`.
    #[must_use]
    pub fn model(self, model: impl Into<String>) -> Self {
        Self {
            request: self.request.model(model),
        }
    }

    /// `toEmbeddings(cache: ...)`: `Some(seconds)`, `None` for the configured time.
    #[must_use]
    pub fn cache(self, seconds: Option<u64>) -> Self {
        Self {
            request: self.request.cache(seconds, None),
        }
    }

    /// `toEmbeddings(timeout: ...)`.
    #[must_use]
    pub fn timeout(self, seconds: u64) -> Self {
        Self {
            request: self.request.timeout(seconds),
        }
    }

    /// `toEmbeddings(providerOptions: ...)`.
    #[must_use]
    pub fn provider_options(self, options: impl Into<crate::media::PerProvider>) -> Self {
        Self {
            request: self.request.provider_options(options),
        }
    }
}

impl IntoFuture for ToEmbeddings {
    type Output = laravel::Result<Vec<f64>>;
    type IntoFuture = Pending<'static, Vec<f64>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            Ok(self
                .request
                .generate()
                .await?
                .embeddings
                .into_iter()
                .next()
                .unwrap_or_default())
        })
    }
}

/// A summary of a text: `summarize()`. Await it.
pub struct Summarize {
    text: String,
    sentences: u32,
    provider: Option<String>,
    model: Option<String>,
    timeout: Option<u64>,
}

impl Summarize {
    /// `summarize(provider: ...)`.
    #[must_use]
    pub fn provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// `summarize(model: ...)`.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// `summarize(timeout: ...)`.
    #[must_use]
    pub const fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = Some(seconds);
        self
    }
}

impl IntoFuture for Summarize {
    type Output = laravel::Result<String>;
    type IntoFuture = Pending<'static, String>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let agent = SummarizeAgent::new(self.sentences);
            let mut prompt = agent.prompt(self.text);
            if let Some(provider) = self.provider {
                prompt = prompt.provider(provider);
            }
            if let Some(model) = self.model {
                prompt = prompt.model(model);
            }
            if let Some(timeout) = self.timeout {
                prompt = prompt.timeout(timeout);
            }
            Ok(prompt.await?.text)
        })
    }
}

/// A yes or no decision about a text: `decide()`. Await it.
pub struct Decide {
    text: String,
    question: String,
    criteria: Map<String, Value>,
    threshold: f64,
    provider: Option<Providers>,
    model: Option<String>,
    timeout: Option<u64>,
}

impl Decide {
    /// What yes and no mean: `decide(criteria: ['true' => ..., 'false' => ...])`.
    #[must_use]
    pub fn criteria(mut self, yes: impl Into<String>, no: impl Into<String>) -> Self {
        self.criteria.insert("true".into(), Value::String(yes.into()));
        self.criteria.insert("false".into(), Value::String(no.into()));
        self
    }

    /// The probability of yes needed: `decide(threshold: ...)`, 0.5 by default.
    #[must_use]
    pub const fn threshold(mut self, threshold: f64) -> Self {
        self.threshold = threshold;
        self
    }

    /// `decide(provider: ...)`.
    #[must_use]
    pub fn provider(mut self, providers: impl Into<Providers>) -> Self {
        self.provider = Some(providers.into());
        self
    }

    /// `decide(model: ...)`.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// `decide(timeout: ...)`.
    #[must_use]
    pub const fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = Some(seconds);
        self
    }
}

impl IntoFuture for Decide {
    type Output = laravel::Result<bool>;
    type IntoFuture = Pending<'static, bool>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let question = if self.criteria.is_empty() {
                Question::boolean(self.question)
            } else {
                Question::boolean_with(self.question, self.criteria)?
            };
            let mut request = Classification::of(self.text)?.question("decision", question);
            if let Some(timeout) = self.timeout {
                request = request.timeout(timeout);
            }
            if let Some(provider) = self.provider {
                request = request.provider(provider);
            }
            if let Some(model) = self.model {
                request = request.model(model);
            }
            Ok(request.classify().await?.answer("decision")?.is_true(self.threshold))
        })
    }
}

/// The `Collection` macros.
pub trait AiCollection<T> {
    /// The item the model chooses for `question` about `text`, named by `by`:
    /// `$collection->decide($question, $text, $by)`. See [`CollectionChoice`] for descriptions,
    /// a threshold, the provider and the model.
    fn decide(
        &self,
        question: &str,
        text: impl Into<Value> + Send,
        by: impl Fn(&T) -> String,
    ) -> impl Future<Output = laravel::Result<Option<T>>> + Send;

    /// The items ordered by relevance to `query`, read by `by`: `$collection->rerank($by, $query)`.
    fn rerank(&self, by: impl Fn(&T) -> String, query: impl Into<String>) -> Rerank<T>;
}

impl<T: Clone + Send + Sync + 'static> AiCollection<T> for [T] {
    fn decide(
        &self,
        question: &str,
        text: impl Into<Value> + Send,
        by: impl Fn(&T) -> String,
    ) -> impl Future<Output = laravel::Result<Option<T>>> + Send {
        let choice = CollectionChoice::new(self.iter().cloned(), by, None);
        let question = question.to_owned();
        let text = text.into();
        async move { choice?.decide(&question, text, None, None, None, None).await }
    }

    fn rerank(&self, by: impl Fn(&T) -> String, query: impl Into<String>) -> Rerank<T> {
        Rerank {
            items: self.to_vec(),
            documents: self.iter().map(by).collect(),
            query: query.into(),
            limit: None,
            provider: None,
            model: None,
            timeout: 30,
        }
    }
}

/// Items reranked by relevance: `rerank()`. Await it.
pub struct Rerank<T> {
    items: Vec<T>,
    documents: Vec<String>,
    query: String,
    limit: Option<usize>,
    provider: Option<Providers>,
    model: Option<String>,
    timeout: u64,
}

impl<T> Rerank<T> {
    /// At most `limit` items: `rerank(limit: ...)`.
    #[must_use]
    pub const fn limit(mut self, limit: usize) -> Self {
        self.limit = Some(limit);
        self
    }

    /// `rerank(provider: ...)`.
    #[must_use]
    pub fn provider(mut self, providers: impl Into<Providers>) -> Self {
        self.provider = Some(providers.into());
        self
    }

    /// `rerank(model: ...)`.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// `rerank(timeout: ...)`, 30 seconds by default.
    #[must_use]
    pub const fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }
}

impl<T: Clone + Send + 'static> IntoFuture for Rerank<T> {
    type Output = laravel::Result<Vec<T>>;
    type IntoFuture = Pending<'static, Vec<T>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(async move {
            let mut request = Reranking::of(self.documents)?.limit(self.limit).timeout(self.timeout);
            if let Some(provider) = self.provider {
                request = request.provider(provider);
            }
            if let Some(model) = self.model {
                request = request.model(model);
            }
            let response = request.rerank(self.query).await?;
            Ok(response
                .results
                .iter()
                .filter_map(|result| self.items.get(result.index).cloned())
                .collect())
        })
    }
}
