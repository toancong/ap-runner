//! Classification: `Laravel\Ai\Classification`, its questions and answers, the TypeSafe, OpenAI
//! and Gemini decision gateways, the events and the fake.

use std::collections::BTreeMap;
use std::sync::Arc;

use rand::RngExt;
use serde_json::{Map, Value, json};

use crate::config;
use crate::data::{Meta, TextUsage};
use crate::error::AiError;
use crate::events;
use crate::files::{File, FileKind, FileSource};
use crate::gateway::{DEFAULT_ERROR_HANDLING, ErrorHandling, client, json_body, send};
use crate::lab::{Provider, Providers};
use crate::media::{PerProvider, headers_of, unsupported, with_failover};
use crate::testing;

fn invalid(message: impl Into<String>) -> laravel::Error {
    AiError::InvalidArgument(message.into()).into()
}

/// `toText()`: a string as it is, anything else as JSON without escaped slashes or Unicode.
fn to_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------------------------
// Questions
// ---------------------------------------------------------------------------------------------

/// A question about the state: `Boolean`, `Choice` or `Score`.
#[derive(Debug, Clone, PartialEq)]
pub enum Question {
    /// A yes or no question: `Boolean`.
    Boolean {
        /// The instructions, a string or structured.
        instructions: Value,
        /// What the `true` and `false` cases mean.
        criteria: Option<Map<String, Value>>,
    },
    /// One of named options: `Choice`.
    Choice {
        /// The instructions.
        instructions: Value,
        /// The options by name, each with a description or `null`.
        options: Map<String, Value>,
    },
    /// A level of a scale: `Score`.
    Score {
        /// The instructions.
        instructions: Value,
        /// The levels, lowest first.
        levels: Vec<Value>,
    },
}

impl Question {
    /// A yes or no question: `new Boolean($instructions)`.
    pub fn boolean(instructions: impl Into<Value>) -> Self {
        Self::Boolean {
            instructions: instructions.into(),
            criteria: None,
        }
    }

    /// A yes or no question with what each case means: `new Boolean($instructions, $criteria)`.
    ///
    /// # Errors
    ///
    /// Fails for criteria other than `true` and `false`.
    pub fn boolean_with(instructions: impl Into<Value>, criteria: Map<String, Value>) -> laravel::Result<Self> {
        if criteria.keys().any(|key| key != "true" && key != "false") {
            return Err(invalid(
                "Boolean criteria may only describe the \"true\" and \"false\" cases.",
            ));
        }
        Ok(Self::Boolean {
            instructions: instructions.into(),
            criteria: Some(criteria),
        })
    }

    /// One of the options: `new Choice($instructions, $options)`.
    ///
    /// # Errors
    ///
    /// Fails for fewer than two options.
    pub fn choice(instructions: impl Into<Value>, options: Map<String, Value>) -> laravel::Result<Self> {
        if options.len() < 2 {
            return Err(invalid("A choice question requires at least two options."));
        }
        Ok(Self::Choice {
            instructions: instructions.into(),
            options,
        })
    }

    /// One of the options, without descriptions.
    ///
    /// # Errors
    ///
    /// Fails for fewer than two options.
    pub fn choice_of<S: Into<String>>(
        instructions: impl Into<Value>,
        options: impl IntoIterator<Item = S>,
    ) -> laravel::Result<Self> {
        Self::choice(
            instructions,
            options.into_iter().map(|option| (option.into(), Value::Null)).collect(),
        )
    }

    /// A level of the scale: `new Score($instructions, $levels)`.
    ///
    /// # Errors
    ///
    /// Fails for fewer than two levels.
    pub fn score<V: Into<Value>>(
        instructions: impl Into<Value>,
        levels: impl IntoIterator<Item = V>,
    ) -> laravel::Result<Self> {
        let levels: Vec<Value> = levels.into_iter().map(Into::into).collect();
        if levels.len() < 2 {
            return Err(invalid("A score question requires a list of at least two levels."));
        }
        Ok(Self::Score {
            instructions: instructions.into(),
            levels,
        })
    }

    /// `toArray()`.
    pub fn to_array(&self) -> Value {
        match self {
            Self::Boolean { instructions, criteria } => {
                let mut array = Map::new();
                array.insert("type".into(), json!("boolean"));
                array.insert("instructions".into(), instructions.clone());
                if let Some(criteria) = criteria {
                    array.insert("criteria".into(), Value::Object(criteria.clone()));
                }
                Value::Object(array)
            }
            Self::Choice { instructions, options } => {
                json!({ "type": "choice", "instructions": instructions, "options": options })
            }
            Self::Score { instructions, levels } => {
                json!({ "type": "score", "instructions": instructions, "levels": levels })
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Answers
// ---------------------------------------------------------------------------------------------

/// An answer: `BooleanAnswer`, `ChoiceAnswer` or `ScoreAnswer`.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// `BooleanAnswer`.
    Boolean {
        /// The probability that the answer is yes.
        probability: f64,
    },
    /// `ChoiceAnswer`.
    Choice {
        /// The chosen option.
        choice: String,
        /// Each option's probability.
        probabilities: Map<String, Value>,
        /// The confidence.
        confidence: Option<f64>,
    },
    /// `ScoreAnswer`.
    Score {
        /// The score.
        score: f64,
        /// Each level's probability.
        probabilities: BTreeMap<i64, f64>,
        /// Each level's label.
        legend: BTreeMap<i64, Value>,
        /// The confidence.
        confidence: Option<f64>,
    },
}

impl Answer {
    /// Whether a yes or no answer is yes: `isTrue($threshold)`, `false` for other answers.
    pub fn is_true(&self, threshold: f64) -> bool {
        matches!(self, Self::Boolean { probability } if *probability >= threshold)
    }

    /// The probability of an option: `probabilityOf()`.
    pub fn probability_of(&self, option: &str) -> f64 {
        match self {
            Self::Choice { probabilities, .. } => probabilities.get(option).and_then(Value::as_f64).unwrap_or(0.0),
            _ => 0.0,
        }
    }

    /// The chosen option of a choice.
    pub fn choice(&self) -> Option<&str> {
        match self {
            Self::Choice { choice, .. } => Some(choice),
            _ => None,
        }
    }

    /// The most probable level of a score, or its rounded score: `level()`.
    pub fn level(&self) -> Option<i64> {
        match self {
            Self::Score {
                score, probabilities, ..
            } => Some(if probabilities.is_empty() {
                #[allow(clippy::cast_possible_truncation)]
                let level = score.round() as i64;
                level
            } else {
                probabilities
                    .iter()
                    .fold(None, |best: Option<(i64, f64)>, (level, probability)| match best {
                        Some((_, best_probability)) if best_probability >= *probability => best,
                        _ => Some((*level, *probability)),
                    })
                    .map_or(0, |(level, _)| level)
            }),
            _ => None,
        }
    }

    /// The label of the level: `label()`.
    pub fn label(&self) -> Option<&Value> {
        match self {
            Self::Score { legend, .. } => legend.get(&self.level()?),
            _ => None,
        }
    }

    /// The score from 0 to 1: `normalized()`.
    pub fn normalized(&self) -> Option<f64> {
        match self {
            #[allow(clippy::cast_precision_loss)]
            Self::Score { score, legend, .. } => Some(if legend.len() > 1 {
                score / (legend.len() - 1) as f64
            } else {
                0.0
            }),
            _ => None,
        }
    }

    /// `toArray()`.
    pub fn to_array(&self) -> Value {
        match self {
            Self::Boolean { probability } => json!({ "probability": probability }),
            Self::Choice {
                choice,
                probabilities,
                confidence,
            } => {
                json!({ "choice": choice, "probabilities": probabilities, "confidence": confidence })
            }
            Self::Score {
                score,
                probabilities,
                legend,
                confidence,
            } => json!({
                "score": score,
                "probabilities": probabilities,
                "legend": legend,
                "confidence": confidence,
            }),
        }
    }
}

/// The answers: `ClassificationResponse`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassificationResponse {
    /// The answers by question key, in order.
    pub answers: Vec<(String, Answer)>,
    /// The usage.
    pub usage: TextUsage,
    /// The provider and the model that answered.
    pub meta: Meta,
}

impl ClassificationResponse {
    /// An answer: `answer($key)` and `$response[$key]`.
    ///
    /// # Errors
    ///
    /// Fails when no answer was returned for the question.
    pub fn answer(&self, key: &str) -> laravel::Result<&Answer> {
        self.answers
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, answer)| answer)
            .ok_or_else(|| invalid(format!("No answer was returned for question [{key}].")))
    }

    /// Whether the question was answered: `isset($response[$key])`.
    pub fn has(&self, key: &str) -> bool {
        self.answers.iter().any(|(name, _)| name == key)
    }

    /// The number of answers: `count()`.
    pub fn len(&self) -> usize {
        self.answers.len()
    }

    /// Whether there are no answers.
    pub fn is_empty(&self) -> bool {
        self.answers.is_empty()
    }
}

/// A classification, as listeners and fakes see it: `ClassificationPrompt`.
#[derive(Debug, Clone, PartialEq)]
pub struct ClassificationPrompt {
    /// The state: a string or structured.
    pub state: Value,
    /// The questions by key.
    pub questions: Vec<(String, Question)>,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The provider options.
    pub provider_options: Map<String, Value>,
    /// Images, each with an optional name.
    pub attachments: Vec<(Option<String>, File)>,
}

impl ClassificationPrompt {
    /// Whether the state contains `text`: `contains()`.
    pub fn contains(&self, text: &str) -> bool {
        to_text(&self.state).contains(text)
    }

    /// Whether a question has the key: `asks()`.
    pub fn asks(&self, key: &str) -> bool {
        self.questions.iter().any(|(name, _)| name == key)
    }

    /// The number of questions: `count()`.
    pub fn len(&self) -> usize {
        self.questions.len()
    }

    /// Whether there are no questions.
    pub fn is_empty(&self) -> bool {
        self.questions.is_empty()
    }
}

// ---------------------------------------------------------------------------------------------
// Fake
// ---------------------------------------------------------------------------------------------

/// What a faked classification returns: answers by key (the rest are random), a whole response,
/// or a function of the prompt.
#[derive(Clone)]
pub enum FakeClassificationResponse {
    /// Answers by question key.
    Answers(Vec<(String, Answer)>),
    /// A whole response.
    Response(ClassificationResponse),
    /// A function of the prompt; `None` gives random answers.
    Using(RespondToClassification),
}

/// A function that answers a faked classification.
pub type RespondToClassification =
    Arc<dyn Fn(&ClassificationPrompt) -> Option<FakeClassificationResponse> + Send + Sync>;

impl std::fmt::Debug for FakeClassificationResponse {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answers(answers) => formatter.debug_tuple("Answers").field(answers).finish(),
            Self::Response(response) => formatter.debug_tuple("Response").field(response).finish(),
            Self::Using(_) => formatter.write_str("Using(..)"),
        }
    }
}

impl FakeClassificationResponse {
    /// A response built from the prompt.
    pub fn using(respond: impl Fn(&ClassificationPrompt) -> Option<Self> + Send + Sync + 'static) -> Self {
        Self::Using(Arc::new(respond))
    }
}

impl<S: Into<String>> From<Vec<(S, Answer)>> for FakeClassificationResponse {
    fn from(answers: Vec<(S, Answer)>) -> Self {
        Self::Answers(answers.into_iter().map(|(key, answer)| (key.into(), answer)).collect())
    }
}

impl From<ClassificationResponse> for FakeClassificationResponse {
    fn from(response: ClassificationResponse) -> Self {
        Self::Response(response)
    }
}

enum Responses {
    List(Vec<FakeClassificationResponse>),
    Using(RespondToClassification),
}

struct FakeGateway {
    responses: Responses,
    index: usize,
    prevent_stray: bool,
}

/// The classification fakes of one application.
#[derive(Default)]
pub(crate) struct ClassificationFakes {
    gateway: Option<FakeGateway>,
    recorded: Vec<ClassificationPrompt>,
}

fn with_fakes<T>(change: impl FnOnce(&mut ClassificationFakes) -> T) -> T {
    testing::state().with(|state| change(&mut state.classification))
}

/// Faked classification: `FakeClassificationGateway`.
#[derive(Debug, Clone, Copy)]
pub struct ClassificationFake;

impl ClassificationFake {
    /// Whether a classification without a fake response left fails:
    /// `preventStrayClassifications()`.
    #[must_use]
    pub fn prevent_stray_classifications(self, prevent: bool) -> Self {
        with_fakes(|fakes| {
            if let Some(gateway) = &mut fakes.gateway {
                gateway.prevent_stray = prevent;
            }
        });
        self
    }
}

// ---------------------------------------------------------------------------------------------
// Classification
// ---------------------------------------------------------------------------------------------

/// Classification: `Laravel\Ai\Classification`.
#[derive(Debug, Clone, Copy)]
pub struct Classification;

impl Classification {
    /// A classification of a state, a string or structured: `Classification::of()`.
    ///
    /// # Errors
    ///
    /// Fails for a blank state: "A non-blank state is required to classify."
    pub fn of(state: impl Into<Value>) -> laravel::Result<PendingClassification> {
        Self::of_with(state, Vec::new())
    }

    /// A classification of a state with images, each with an optional name:
    /// `Classification::of($state, $attachments)`.
    ///
    /// # Errors
    ///
    /// Fails for a blank state.
    pub fn of_with(
        state: impl Into<Value>,
        attachments: Vec<(Option<String>, File)>,
    ) -> laravel::Result<PendingClassification> {
        let state = state.into();
        let blank = match &state {
            Value::Null => true,
            Value::String(text) => text.trim().is_empty(),
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => map.is_empty(),
            _ => false,
        };
        if blank {
            return Err(invalid("A non-blank state is required to classify."));
        }
        Ok(PendingClassification {
            state,
            attachments,
            questions: Vec::new(),
            timeout: 30,
            providers: Providers::default(),
            provider_options: PerProvider::None,
            headers: PerProvider::None,
        })
    }

    /// Fakes classification, answered with `responses` in order, then randomly:
    /// `Classification::fake()`.
    pub fn fake<T: Into<FakeClassificationResponse>>(responses: impl IntoIterator<Item = T>) -> ClassificationFake {
        Self::fake_with(Responses::List(responses.into_iter().map(Into::into).collect()))
    }

    /// Fakes classification, answered by `respond`.
    pub fn fake_using(
        respond: impl Fn(&ClassificationPrompt) -> Option<FakeClassificationResponse> + Send + Sync + 'static,
    ) -> ClassificationFake {
        Self::fake_with(Responses::Using(Arc::new(respond)))
    }

    fn fake_with(responses: Responses) -> ClassificationFake {
        with_fakes(|fakes| {
            fakes.gateway = Some(FakeGateway {
                responses,
                index: 0,
                prevent_stray: false,
            });
        });
        ClassificationFake
    }

    /// Whether classification is faked: `isFaked()`.
    pub fn is_faked() -> bool {
        laravel::context::Context::current().is_some() && with_fakes(|fakes| fakes.gateway.is_some())
    }

    /// `assertClassified()`.
    ///
    /// # Panics
    ///
    /// Panics when no classification matched.
    #[track_caller]
    pub fn assert_classified(matches: impl Fn(&ClassificationPrompt) -> bool) {
        assert!(
            with_fakes(|fakes| fakes.recorded.iter().any(matches)),
            "An expected classification was not recorded."
        );
    }

    /// `assertNotClassified()`.
    ///
    /// # Panics
    ///
    /// Panics when a classification matched.
    #[track_caller]
    pub fn assert_not_classified(matches: impl Fn(&ClassificationPrompt) -> bool) {
        assert!(
            !with_fakes(|fakes| fakes.recorded.iter().any(matches)),
            "An unexpected classification was recorded."
        );
    }

    /// `assertNothingClassified()`.
    ///
    /// # Panics
    ///
    /// Panics when something was classified.
    #[track_caller]
    pub fn assert_nothing_classified() {
        assert!(
            with_fakes(|fakes| fakes.recorded.is_empty()),
            "Unexpected classifications were recorded."
        );
    }
}

/// A classification: `PendingClassification`.
#[derive(Debug, Clone)]
pub struct PendingClassification {
    state: Value,
    attachments: Vec<(Option<String>, File)>,
    questions: Vec<(String, Question)>,
    timeout: u64,
    providers: Providers,
    provider_options: PerProvider,
    headers: PerProvider,
}

impl PendingClassification {
    /// Adds a question under `key`: `question()`.
    #[must_use]
    pub fn question(mut self, key: impl Into<String>, question: Question) -> Self {
        let key = key.into();
        self.questions.retain(|(name, _)| *name != key);
        self.questions.push((key, question));
        self
    }

    /// Adds questions by key: `questions()`.
    #[must_use]
    pub fn questions<S: Into<String>>(mut self, questions: impl IntoIterator<Item = (S, Question)>) -> Self {
        for (key, question) in questions {
            self = self.question(key, question);
        }
        self
    }

    /// The timeout in seconds, 30 by default: `timeout()`.
    #[must_use]
    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = seconds;
        self
    }

    /// The provider or providers: `classify($provider)`.
    #[must_use]
    pub fn provider(mut self, providers: impl Into<Providers>) -> Self {
        self.providers = providers.into();
        self
    }

    /// The model of a single provider: `classify(model: ...)`.
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        if self.providers.is_empty() {
            self.providers = Providers::from(config::current().default_for_classification.clone());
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

    /// Answers the questions: `classify()`.
    ///
    /// # Errors
    ///
    /// Fails without questions, when the provider can't classify, or every provider failed.
    pub async fn classify(self) -> laravel::Result<ClassificationResponse> {
        if self.questions.is_empty() {
            return Err(invalid("At least one question is required to classify."));
        }
        let default = config::current().default_for_classification.clone();
        with_failover(self.providers.clone(), default, |provider, model| {
            let pending = self.clone();
            async move {
                let options = pending.provider_options.resolve(&provider);
                let headers = headers_of(&pending.headers.resolve(&provider));
                let model = model.unwrap_or_else(|| default_classification_model(&provider));
                classify(&provider, &model, pending, options, headers)
                    .await
                    .map_err(|error| (error, model))
            }
        })
        .await
    }
}

fn default_classification_model(provider: &Provider) -> String {
    provider
        .config()
        .get("models.classification.default")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            match provider.driver() {
                "gemini" => "gemini-decision-1",
                "openai" => "gpt-6-luna",
                "openrouter" => "~typesafe/jev-latest",
                _ => "jev-latest",
            }
            .to_owned()
        })
}

/// `Classifies::classify()`: the gateway, or the fake, between the events.
async fn classify(
    provider: &Provider,
    model: &str,
    pending: PendingClassification,
    provider_options: Map<String, Value>,
    headers: Vec<(String, String)>,
) -> laravel::Result<ClassificationResponse> {
    if !matches!(provider.driver(), "typesafe" | "openai" | "gemini" | "openrouter") {
        return Err(unsupported(provider, "classification"));
    }
    let invocation_id = laravel::str::uuid7().to_string();
    let prompt = ClassificationPrompt {
        state: pending.state,
        questions: pending.questions,
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        timeout: pending.timeout,
        provider_options,
        attachments: pending.attachments,
    };
    let faked = Classification::is_faked();
    if faked {
        with_fakes(|fakes| fakes.recorded.push(prompt.clone()));
    }
    events::dispatch(events::Classifying {
        invocation_id: invocation_id.clone(),
        provider: provider.name().to_owned(),
        model: model.to_owned(),
        prompt: prompt.clone(),
    })
    .await?;
    let result = if faked {
        fake_classify(provider, model, &prompt)
    } else {
        gateway_classify(provider, &prompt, headers).await
    };
    match result {
        Ok(response) => {
            events::dispatch(events::Classified {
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
            events::dispatch(events::ClassificationFailed {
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

fn fake_classify(
    provider: &Provider,
    model: &str,
    prompt: &ClassificationPrompt,
) -> laravel::Result<ClassificationResponse> {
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
    while let Some(FakeClassificationResponse::Using(respond)) = response {
        response = respond(prompt);
    }
    let given = match response {
        Some(FakeClassificationResponse::Response(response)) => return Ok(response),
        Some(FakeClassificationResponse::Answers(answers)) => answers,
        Some(FakeClassificationResponse::Using(_)) => unreachable!("functions are called above"),
        None if prevent => {
            return Err(AiError::Unsupported("Attempted classification without a fake response.".into()).into());
        }
        None => Vec::new(),
    };
    let answers = prompt
        .questions
        .iter()
        .map(|(key, question)| {
            let answer = given
                .iter()
                .find(|(name, _)| name == key)
                .map_or_else(|| fake_answer(question), |(_, answer)| answer.clone());
            (key.clone(), answer)
        })
        .collect();
    Ok(ClassificationResponse {
        answers,
        usage: TextUsage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

fn round3(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

/// `randomDistribution()`.
fn random_distribution(count: usize) -> Vec<f64> {
    let mut rng = rand::rng();
    let weights: Vec<u32> = (0..count).map(|_| rng.random_range(1..=100)).collect();
    let total: u32 = weights.iter().sum();
    weights
        .iter()
        .map(|weight| round3(f64::from(*weight) / f64::from(total)))
        .collect()
}

/// `generateFakeAnswer()`.
fn fake_answer(question: &Question) -> Answer {
    match question {
        Question::Boolean { .. } => Answer::Boolean {
            probability: round3(rand::rng().random::<f64>()),
        },
        Question::Choice { options, .. } => {
            let probabilities = random_distribution(options.len());
            let best = probabilities.iter().copied().fold(f64::MIN, f64::max);
            let choice = options
                .keys()
                .zip(&probabilities)
                .find(|(_, probability)| (**probability - best).abs() < f64::EPSILON)
                .map(|(option, _)| option.clone())
                .unwrap_or_default();
            Answer::Choice {
                choice,
                probabilities: options
                    .keys()
                    .cloned()
                    .zip(probabilities.iter().map(|p| json!(p)))
                    .collect(),
                confidence: Some(round3(best)),
            }
        }
        Question::Score { levels, .. } => {
            let probabilities = random_distribution(levels.len());
            #[allow(clippy::cast_precision_loss)]
            let score: f64 = probabilities
                .iter()
                .enumerate()
                .map(|(level, p)| level as f64 * p)
                .sum();
            let best = probabilities.iter().copied().fold(f64::MIN, f64::max);
            Answer::Score {
                score: round3(score),
                probabilities: (0..).zip(probabilities).collect(),
                legend: (0..).zip(levels.iter().cloned()).collect(),
                confidence: Some(round3(best)),
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Gateways
// ---------------------------------------------------------------------------------------------

/// `ResolvesInlineImages::resolveInlineImage()`: the image's content and MIME type.
async fn inline_image(file: &File, endpoint: &str, formats: &[(&str, &str)]) -> laravel::Result<(Vec<u8>, String)> {
    if file.kind != FileKind::Image || matches!(file.source, FileSource::Provider { .. }) {
        return Err(invalid(format!(
            "{endpoint} only accept images with inline content; [{}] given.",
            describe(file)
        )));
    }
    let inlined = file.inlined(true).await?;
    let content = inlined.content().await?;
    let mime = inlined
        .mime_type(Some(&content))
        .unwrap_or_else(|| "application/octet-stream".to_owned());
    if !formats.iter().any(|(format, _)| *format == mime) {
        let names: Vec<&str> = formats.iter().map(|(_, name)| *name).collect();
        let joined = match names.as_slice() {
            [] => String::new(),
            [one] => (*one).to_owned(),
            [first, second] => format!("{first} or {second}"),
            [rest @ .., last] => format!("{}, or {last}", rest.join(", ")),
        };
        return Err(invalid(format!(
            "{endpoint} only accept {joined} images; [{mime}] given."
        )));
    }
    Ok((content, mime))
}

fn describe(file: &File) -> String {
    let source = match file.source {
        FileSource::Base64 { .. } => "Base64",
        FileSource::Local { .. } => "Local",
        FileSource::Stored { .. } => "Stored",
        FileSource::Remote { .. } => "Remote",
        FileSource::Provider { .. } => "Provider",
    };
    let kind = match file.kind {
        FileKind::Image => "Image",
        FileKind::Document => "Document",
        FileKind::Audio => "Audio",
        FileKind::Video => "Video",
    };
    format!("Laravel\\Ai\\Files\\{source}{kind}")
}

const TYPESAFE_ERRORS: ErrorHandling = ErrorHandling {
    overloaded_status_codes: &[529, 502, 503, 504, 520, 522, 524],
    insufficient_credit_patterns: &[],
};

async fn gateway_classify(
    provider: &Provider,
    prompt: &ClassificationPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<ClassificationResponse> {
    let mut headers = headers;
    let (mut body, request) = match provider.driver() {
        "openai" => (
            openai_payload(prompt).await?,
            crate::gateway::openai::request(provider, prompt.timeout).post("decisions"),
        ),
        "gemini" => (
            gemini_payload(prompt).await?,
            crate::gateway::gemini::request(provider, prompt.timeout).post("decisions"),
        ),
        "openrouter" => {
            // `OpenRouterClassificationGateway::baseUrl()`: the Decisions API is served outside
            // of the versioned API.
            let base = provider
                .config()
                .url
                .clone()
                .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned());
            let base = base.trim_end_matches('/');
            let base = base.strip_suffix("/v1").unwrap_or(base).to_owned();
            let request = client(
                provider,
                &base,
                crate::gateway::completions::bearer_headers(provider, true),
                prompt.timeout,
            )
            .post("/alpha/decisions");
            (openrouter_payload(prompt).await?, request)
        }
        _ => {
            let (body, images) = typesafe_payload(prompt).await?;
            if images {
                headers.push(("TypeSafe-Danger-Zone-Images".into(), "true".into()));
            }
            let url = provider
                .config()
                .url
                .clone()
                .unwrap_or_else(|| "https://api.typesafe.ai/v1".to_owned());
            let key = provider.config().key.clone().unwrap_or_default();
            let request = client(
                provider,
                url.trim_end_matches('/'),
                vec![("Authorization".into(), format!("Bearer {key}"))],
                prompt.timeout,
            )
            .post("/systemone");
            (body, request)
        }
    };
    // `array_merge($providerOptions, $payload)`.
    let mut merged = prompt.provider_options.clone();
    for (key, value) in std::mem::take(&mut body) {
        merged.insert(key, value);
    }
    let handling = if provider.driver() == "typesafe" {
        &TYPESAFE_ERRORS
    } else {
        &DEFAULT_ERROR_HANDLING
    };
    let response = send(provider.name(), handling, || {
        let mut request = request.clone().json(&merged);
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        request
    })
    .await?;
    let data = json_body(&response)?;
    let question = |key: &str| {
        prompt
            .questions
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, question)| question)
    };
    let mut answers = Vec::new();
    let (usage, model) = if provider.driver() == "openai" {
        for answer in data["answers"].as_array().cloned().unwrap_or_default() {
            if let Some(key) = answer["name"].as_str()
                && let Some(mapped) = openai_answer(&answer, question(key))
            {
                answers.push((key.to_owned(), mapped));
            }
        }
        (
            TextUsage::new(
                data["usage"]["input_tokens"].as_u64().unwrap_or(0),
                data["usage"]["output_tokens"].as_u64().unwrap_or(0),
            ),
            data["model"].as_str().unwrap_or(&prompt.model).to_owned(),
        )
    } else {
        for (key, answer) in data["answers"].as_object().cloned().unwrap_or_default() {
            if let Some(mapped) = decision_answer(&answer, question(&key)) {
                answers.push((key, mapped));
            }
        }
        let usage = if provider.driver() == "gemini" {
            TextUsage {
                cache_read_input_tokens: data["usage"]["total_cached_tokens"].as_u64(),
                ..TextUsage::new(
                    data["usage"]["total_input_tokens"].as_u64().unwrap_or(0),
                    data["usage"]["total_output_tokens"].as_u64().unwrap_or(0),
                )
            }
        } else {
            TextUsage::new(
                data["usage"]["input_tokens"].as_u64().unwrap_or(0),
                data["usage"]["output_tokens"].as_u64().unwrap_or(0),
            )
        };
        let model = if provider.driver() == "typesafe" {
            data["routing"]["model"].as_str().or_else(|| data["model"].as_str())
        } else {
            data["model"].as_str()
        };
        (usage, model.unwrap_or(&prompt.model).to_owned())
    };
    Ok(ClassificationResponse {
        answers,
        usage,
        meta: Meta::new(provider.name(), &model),
    })
}

/// The TypeSafe payload, with images as assets referenced from the state.
async fn typesafe_payload(prompt: &ClassificationPrompt) -> laravel::Result<(Map<String, Value>, bool)> {
    let questions: Map<String, Value> = prompt
        .questions
        .iter()
        .map(|(key, question)| (key.clone(), decision_question(question, false)))
        .collect();
    let mut body = Map::new();
    body.insert("model".into(), json!(prompt.model));
    if prompt.attachments.is_empty() {
        body.insert("state".into(), prompt.state.clone());
        body.insert("questions".into(), Value::Object(questions));
        return Ok((body, false));
    }
    let mut assets = Map::new();
    let mut references = Vec::new();
    for (name, file) in &prompt.attachments {
        let (content, mime) = inline_image(
            file,
            "TypeSafe decisions",
            &[("image/jpeg", "JPEG"), ("image/png", "PNG")],
        )
        .await?;
        let reference = laravel::str::uuid().to_string();
        let mut asset = file.provider_options.clone();
        asset.insert("type".into(), json!("image"));
        asset.insert("format".into(), json!(if mime == "image/png" { "png" } else { "jpg" }));
        asset.insert(
            "data_base64".into(),
            json!(base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                &content
            )),
        );
        assets.insert(reference.clone(), Value::Object(asset));
        references.push((name.clone(), reference));
    }
    // `stateWithImages()`.
    let state = match &prompt.state {
        Value::Object(map) => {
            let mut state = map.clone();
            let mut images = Map::new();
            let mut unnamed = Vec::new();
            for (name, reference) in &references {
                match name {
                    Some(name) => {
                        images.insert(name.clone(), json!(reference));
                    }
                    None => unnamed.push(json!(reference)),
                }
            }
            if !unnamed.is_empty() {
                images.insert("images".into(), Value::Array(unnamed));
            }
            let duplicates: Vec<&String> = images.keys().filter(|key| state.contains_key(*key)).collect();
            if !duplicates.is_empty() {
                return Err(invalid(format!(
                    "TypeSafe adds images to a structured state under their attachment names, or [images] when unnamed; [{}] already in the state.",
                    duplicates.iter().map(|key| key.as_str()).collect::<Vec<_>>().join(", ")
                )));
            }
            state.extend(images);
            Value::Object(state)
        }
        other => {
            let mut list = match other {
                Value::Array(items) => items.clone(),
                state => vec![state.clone()],
            };
            for (name, reference) in &references {
                list.push(json!(match name {
                    Some(name) => format!("{name}: {reference}"),
                    None => reference.clone(),
                }));
            }
            Value::Array(list)
        }
    };
    let mut options = Map::new();
    options.insert("assets".into(), Value::Object(assets));
    body.insert("state".into(), state);
    body.insert("questions".into(), Value::Object(questions));
    let mut merged = options;
    merged.extend(body);
    Ok((merged, true))
}

/// `AnswersQuestions::mapQuestion()`, and Gemini's with text instructions and descriptions.
fn decision_question(question: &Question, gemini: bool) -> Value {
    let text = |value: &Value| if gemini { json!(to_text(value)) } else { value.clone() };
    match question {
        Question::Boolean { instructions, criteria } => {
            let mut array = Map::new();
            array.insert("type".into(), json!("noul"));
            array.insert("instructions".into(), text(instructions));
            if let Some(criteria) = criteria {
                if gemini {
                    let mut described = Map::new();
                    if let Some(value) = criteria.get("true") {
                        described.insert("true_description".into(), json!(to_text(value)));
                    }
                    if let Some(value) = criteria.get("false") {
                        described.insert("false_description".into(), json!(to_text(value)));
                    }
                    array.insert("criteria".into(), Value::Object(described));
                } else {
                    array.insert("criteria".into(), Value::Object(criteria.clone()));
                }
            }
            Value::Object(array)
        }
        Question::Choice { instructions, options } => {
            let criteria: Map<String, Value> = if gemini {
                options
                    .iter()
                    .map(|(name, description)| {
                        (
                            name.clone(),
                            if description.is_null() {
                                Value::Null
                            } else {
                                json!(to_text(description))
                            },
                        )
                    })
                    .collect()
            } else {
                options.clone()
            };
            json!({ "type": "choice", "instructions": text(instructions), "criteria": criteria })
        }
        Question::Score { instructions, levels } => {
            let criteria: Vec<Value> = if gemini {
                levels.iter().map(|level| json!(to_text(level))).collect()
            } else {
                levels.clone()
            };
            json!({ "type": "score", "instructions": text(instructions), "criteria": criteria })
        }
    }
}

/// `withIntegerKeys()`.
fn integer_keys(value: &Value) -> BTreeMap<i64, Value> {
    match value {
        Value::Array(items) => (0..).zip(items.iter().cloned()).collect(),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| (key.parse::<f64>().map_or(0, |key| key as i64), value.clone()))
            .collect(),
        _ => BTreeMap::new(),
    }
}

/// `AnswersQuestions::mapAnswer()`.
fn decision_answer(answer: &Value, question: Option<&Question>) -> Option<Answer> {
    match answer["type"].as_str()? {
        "noul" => Some(Answer::Boolean {
            probability: answer["noul"].as_f64()?,
        }),
        "choice" => Some(Answer::Choice {
            choice: to_text(&answer["choice"]),
            probabilities: answer["probabilities"].as_object().cloned().unwrap_or_default(),
            confidence: answer["confidence"].as_f64(),
        }),
        "score" => {
            let legend = match question {
                Some(Question::Score { levels, .. }) => (0..).zip(levels.iter().cloned()).collect(),
                _ => integer_keys(&answer["legend"]),
            };
            Some(Answer::Score {
                score: answer["score"].as_f64()?,
                probabilities: integer_keys(&answer["probabilities"])
                    .into_iter()
                    .map(|(level, probability)| (level, probability.as_f64().unwrap_or(0.0)))
                    .collect(),
                legend,
                confidence: answer["confidence"].as_f64(),
            })
        }
        _ => None,
    }
}

/// `AnswersQuestions::payload()` with `OpenRouterClassificationGateway::stateWithImages()`.
async fn openrouter_payload(prompt: &ClassificationPrompt) -> laravel::Result<Map<String, Value>> {
    let state = if prompt.attachments.is_empty() {
        prompt.state.clone()
    } else {
        let mut state = match &prompt.state {
            Value::Array(items) => items.clone(),
            Value::Object(map) if map.is_empty() => Vec::new(),
            state => vec![state.clone()],
        };
        for (name, file) in &prompt.attachments {
            if let Some(name) = name {
                state.push(json!(format!("{name}:")));
            }
            let (bytes, mime) = inline_image(
                file,
                "OpenRouter decisions",
                &[("image/jpeg", "JPEG"), ("image/png", "PNG"), ("image/webp", "WebP")],
            )
            .await?;
            let mut image = file.provider_options.clone();
            image.insert("type".into(), json!("image_url"));
            image.insert(
                "image_url".into(),
                json!({ "url": format!(
                    "data:{mime};base64,{}",
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
                ) }),
            );
            state.push(Value::Object(image));
        }
        Value::Array(state)
    };
    let questions: Map<String, Value> = prompt
        .questions
        .iter()
        .map(|(key, question)| (key.clone(), decision_question(question, false)))
        .collect();
    let mut body = Map::new();
    body.insert("model".into(), json!(prompt.model));
    body.insert("state".into(), state);
    body.insert("questions".into(), Value::Object(questions));
    Ok(body)
}

/// `GeminiClassificationGateway::payload()`.
async fn gemini_payload(prompt: &ClassificationPrompt) -> laravel::Result<Map<String, Value>> {
    let text = to_text(&prompt.state);
    let input = if prompt.attachments.is_empty() {
        json!(text)
    } else {
        let mut content = vec![json!({ "type": "text", "text": text })];
        for (name, file) in &prompt.attachments {
            if let Some(name) = name {
                content.push(json!({ "type": "text", "text": format!("{name}:") }));
            }
            let mut image = file.provider_options.clone();
            if let FileSource::Provider { id } = &file.source {
                image.insert("type".into(), json!("image"));
                image.insert("uri".into(), json!(id));
            } else {
                let (bytes, mime) = inline_image(
                    file,
                    "Gemini decisions",
                    &[
                        ("image/jpeg", "JPEG"),
                        ("image/png", "PNG"),
                        ("image/gif", "GIF"),
                        ("image/webp", "WebP"),
                        ("image/heic", "HEIC"),
                        ("image/heif", "HEIF"),
                        ("image/bmp", "BMP"),
                        ("image/tiff", "TIFF"),
                    ],
                )
                .await?;
                image.insert("type".into(), json!("image"));
                image.insert(
                    "data".into(),
                    json!(base64::Engine::encode(
                        &base64::engine::general_purpose::STANDARD,
                        &bytes
                    )),
                );
                image.insert("mime_type".into(), json!(mime));
            }
            content.push(Value::Object(image));
        }
        Value::Array(content)
    };
    let questions: Map<String, Value> = prompt
        .questions
        .iter()
        .map(|(key, question)| (key.clone(), decision_question(question, true)))
        .collect();
    let mut body = Map::new();
    body.insert("model".into(), json!(prompt.model));
    body.insert("input".into(), input);
    body.insert("questions".into(), Value::Object(questions));
    Ok(body)
}

/// `OpenAiClassificationGateway`: the payload of `decisions`.
async fn openai_payload(prompt: &ClassificationPrompt) -> laravel::Result<Map<String, Value>> {
    let text = to_text(&prompt.state);
    let input = if prompt.attachments.is_empty() {
        json!(text)
    } else {
        let mut content = vec![json!({ "type": "input_text", "text": text })];
        for (name, file) in &prompt.attachments {
            if let Some(name) = name {
                content.push(json!({ "type": "input_text", "text": format!("{name}:") }));
            }
            let (bytes, mime) = inline_image(
                file,
                "OpenAI decisions",
                &[
                    ("image/jpeg", "JPEG"),
                    ("image/png", "PNG"),
                    ("image/gif", "GIF"),
                    ("image/webp", "WebP"),
                ],
            )
            .await?;
            let mut image = file.provider_options.clone();
            image.insert("type".into(), json!("input_image"));
            image.insert(
                "image_url".into(),
                json!(format!(
                    "data:{mime};base64,{}",
                    base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &bytes)
                )),
            );
            content.push(Value::Object(image));
        }
        json!([{ "role": "user", "content": content }])
    };
    let questions: Vec<Value> = prompt
        .questions
        .iter()
        .map(|(name, question)| match question {
            Question::Boolean { instructions, criteria } => {
                let mut text = to_text(instructions);
                for (case, description) in criteria.iter().flatten() {
                    let mut case = case.clone();
                    if let Some(first) = case.get_mut(0..1) {
                        first.make_ascii_uppercase();
                    }
                    text.push_str(&format!("\n\n{case}: {}", to_text(description)));
                }
                json!({ "type": "predicate", "name": name, "instructions": text })
            }
            Question::Choice { instructions, options } => {
                let choices: Vec<Value> = options
                    .iter()
                    .map(|(value, description)| {
                        if description.is_null() {
                            json!({ "value": value })
                        } else {
                            json!({ "value": value, "description": to_text(description) })
                        }
                    })
                    .collect();
                json!({ "type": "choice", "name": name, "instructions": to_text(instructions), "choices": choices })
            }
            Question::Score { instructions, levels } => {
                let levels: Vec<Value> = levels
                    .iter()
                    .map(|level| match level.get("label").and_then(Value::as_str) {
                        Some(label) if !level.is_string() => match level.get("description") {
                            Some(description) if !description.is_null() => {
                                json!({ "label": label, "description": to_text(description) })
                            }
                            _ => json!({ "label": label }),
                        },
                        _ => json!({ "label": to_text(level) }),
                    })
                    .collect();
                json!({ "type": "score", "name": name, "instructions": to_text(instructions), "levels": levels })
            }
        })
        .collect();
    let mut body = Map::new();
    body.insert("model".into(), json!(prompt.model));
    body.insert("input".into(), input);
    body.insert("questions".into(), Value::Array(questions));
    Ok(body)
}

/// `OpenAiClassificationGateway::mapAnswer()`.
fn openai_answer(answer: &Value, question: Option<&Question>) -> Option<Answer> {
    let entries = answer["probabilities"].as_array().cloned().unwrap_or_default();
    match answer["type"].as_str()? {
        "predicate" => Some(Answer::Boolean {
            probability: answer["probability"].as_f64()?,
        }),
        "choice" => Some(Answer::Choice {
            choice: to_text(&answer["choice"]),
            probabilities: entries
                .iter()
                .map(|entry| (to_text(&entry["value"]), entry["probability"].clone()))
                .collect(),
            confidence: answer["confidence"].as_f64(),
        }),
        "score" => {
            let key = |entry: &Value| {
                entry["value"]
                    .as_i64()
                    .or_else(|| entry["value"].as_str()?.parse().ok())
                    .unwrap_or(0)
            };
            Some(Answer::Score {
                score: answer["score"].as_f64()?,
                probabilities: entries
                    .iter()
                    .map(|entry| (key(entry), entry["probability"].as_f64().unwrap_or(0.0)))
                    .collect(),
                legend: match question {
                    Some(Question::Score { levels, .. }) => (0..).zip(levels.iter().cloned()).collect(),
                    _ => entries
                        .iter()
                        .map(|entry| (key(entry), entry["label"].clone()))
                        .collect(),
                },
                confidence: answer["confidence"].as_f64(),
            })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------------------------
// CollectionChoice
// ---------------------------------------------------------------------------------------------

/// Picks an item of a collection by asking a choice question: `CollectionChoice`.
#[derive(Debug, Clone)]
pub struct CollectionChoice<T> {
    options: Map<String, Value>,
    items: Vec<(String, T)>,
}

impl CollectionChoice<String> {
    /// Options given inline, by name with a description: `new CollectionChoice(collect([...]))`.
    pub fn inline<K: Into<String>, D: Into<Value>>(options: impl IntoIterator<Item = (K, D)>) -> Self {
        let mut choice = Self {
            options: Map::new(),
            items: Vec::new(),
        };
        for (name, description) in options {
            let name = name.into();
            choice.options.insert(name.clone(), description.into());
            choice.items.push((name.clone(), name));
        }
        choice
    }
}

impl<T: Clone> CollectionChoice<T> {
    /// Items named by `by` and described by `describe`: `new CollectionChoice($collection, $by, $describe)`.
    ///
    /// # Errors
    ///
    /// Fails when two items have the same name.
    pub fn new(
        items: impl IntoIterator<Item = T>,
        by: impl Fn(&T) -> String,
        describe: Option<&dyn Fn(&T) -> Value>,
    ) -> laravel::Result<Self> {
        let mut choice = Self {
            options: Map::new(),
            items: Vec::new(),
        };
        for item in items {
            let name = by(&item);
            if choice.options.contains_key(&name) {
                return Err(invalid(format!("Multiple items resolve to the option name [{name}].")));
            }
            choice
                .options
                .insert(name.clone(), describe.map_or(Value::Null, |describe| describe(&item)));
            choice.items.push((name, item));
        }
        Ok(choice)
    }

    /// The item the model chooses for `question` about `text`, or `None` when the choice's
    /// probability is under `threshold`: `decide()`.
    ///
    /// # Errors
    ///
    /// Fails when the classification fails.
    pub async fn decide(
        &self,
        question: &str,
        text: impl Into<Value>,
        threshold: Option<f64>,
        provider: Option<Providers>,
        model: Option<&str>,
        timeout: Option<u64>,
    ) -> laravel::Result<Option<T>> {
        let mut request =
            Classification::of(text)?.question("decision", Question::choice(question, self.options.clone())?);
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        if let Some(provider) = provider {
            request = request.provider(provider);
        }
        if let Some(model) = model {
            request = request.model(model);
        }
        let response = request.classify().await?;
        let answer = response.answer("decision")?;
        let Some(choice) = answer.choice() else {
            return Ok(None);
        };
        if threshold.is_some_and(|threshold| answer.probability_of(choice) < threshold) {
            return Ok(None);
        }
        Ok(self
            .items
            .iter()
            .find(|(name, _)| name == choice)
            .map(|(_, item)| item.clone()))
    }
}
