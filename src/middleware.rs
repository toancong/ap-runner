//! Middleware around each generation step of an agent: `HasMiddleware::middleware()`,
//! `PendingStep`, `StepResult` and `Laravel\Ai\Middleware\Stop`.
//!
//! ```ignore
//! impl Agent for Researcher {
//!     fn middleware(&self) -> Vec<Arc<dyn StepMiddleware>> {
//!         vec![Arc::new(Stop::when(|step: &PendingStep| step.usage.total_tokens() > 50_000))]
//!     }
//! }
//! ```

use std::sync::Arc;

pub use futures_util::future::BoxFuture;
use serde_json::{Map, Value};

use crate::data::{Step, TextUsage};
use crate::messages::Message;
use crate::schema::Properties;
use crate::tools::Tools;

pub use crate::gateway::StepResponse;

/// The step about to be sent to the model: `PendingStep`. Middleware changes it with the
/// `with_*` methods before passing it on.
#[derive(Debug, Clone)]
pub struct PendingStep {
    /// The step's number, from 0.
    pub number: u32,
    /// Whether it's the last step the agent may take.
    pub is_final_step: bool,
    /// The provider's name.
    pub provider: String,
    /// The model.
    pub model: String,
    /// The instructions.
    pub instructions: String,
    /// The conversation so far.
    pub messages: Vec<Message>,
    /// The tools the model may call.
    pub tools: Tools,
    /// The structured output schema.
    pub schema: Option<Properties>,
    /// The most tokens to generate.
    pub max_tokens: Option<u32>,
    /// The provider options.
    pub provider_options: Option<Map<String, Value>>,
    /// The steps taken so far.
    pub steps: Vec<Step>,
    /// The usage so far.
    pub usage: TextUsage,
    /// The timeout in seconds.
    pub timeout: u64,
    /// The invocation's ID.
    pub invocation_id: String,
    /// Whether and which tool the model must call.
    pub tool_choice: Option<crate::tool_choice::ToolChoice>,
    pub(crate) cache_instructions: Option<crate::prompt_cache::CacheInstructions>,
    pub(crate) cache_tool_definitions: Option<crate::prompt_cache::CacheToolDefinitions>,
    pub(crate) temperature: Option<f64>,
    pub(crate) top_p: Option<f64>,
    pub(crate) strict: bool,
}

impl PendingStep {
    /// `isFirstStep()`.
    pub fn is_first_step(&self) -> bool {
        self.number == 0
    }

    /// `withModel()`.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// `withInstructions()`.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = instructions.into();
        self
    }

    /// `withMessages()`.
    #[must_use]
    pub fn with_messages(mut self, messages: impl IntoIterator<Item = Message>) -> Self {
        self.messages = messages.into_iter().collect();
        self
    }

    /// `withTools()`.
    #[must_use]
    pub fn with_tools(mut self, tools: Tools) -> Self {
        self.tools = tools;
        self
    }

    /// Keeps only the named tools: `onlyTools()`.
    #[must_use]
    pub fn only_tools(mut self, names: &[&str]) -> Self {
        self.tools.tools.retain(|tool| names.contains(&tool.name().as_str()));
        self
    }

    /// Drops the named tools: `withoutTools()`.
    #[must_use]
    pub fn without_tools(mut self, names: &[&str]) -> Self {
        self.tools.tools.retain(|tool| !names.contains(&tool.name().as_str()));
        self
    }

    /// `withToolChoice()`.
    #[must_use]
    pub fn with_tool_choice(mut self, tool_choice: Option<crate::tool_choice::ToolChoice>) -> Self {
        self.tool_choice = tool_choice;
        self
    }

    /// `withMaxTokens()`.
    #[must_use]
    pub fn with_max_tokens(mut self, max_tokens: Option<u32>) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Merges options into the step's provider options: `withProviderOptions()`.
    #[must_use]
    pub fn with_provider_options(mut self, options: Map<String, Value>) -> Self {
        let mut merged = self.provider_options.unwrap_or_default();
        merged.extend(options);
        self.provider_options = Some(merged);
        self
    }
}

/// What the rest of the chain did with the step: `StepResult`.
#[derive(Debug, Clone)]
pub enum StepResult {
    /// The model's (or a middleware's) answer.
    Response(Box<StepResponse>),
    /// The agent stops before this step: `StepResult::stop()`.
    Stop,
    /// A streamed step goes on to the provider with this step.
    #[doc(hidden)]
    Proceed(Box<PendingStep>),
}

impl StepResult {
    /// `StepResult::stop()`.
    pub fn stop() -> Self {
        Self::Stop
    }

    /// Whether the agent stops: `stopped()`.
    pub fn stopped(&self) -> bool {
        matches!(self, Self::Stop)
    }

    /// The answer, when there is one: `response()`.
    pub fn response(&self) -> Option<&StepResponse> {
        match self {
            Self::Response(response) => Some(response),
            _ => None,
        }
    }
}

impl From<StepResponse> for StepResult {
    fn from(response: StepResponse) -> Self {
        Self::Response(Box::new(response))
    }
}

type Run<'a> = dyn Fn(PendingStep) -> BoxFuture<'a, laravel::Result<StepResult>> + Send + Sync + 'a;

/// The rest of the chain: `$next`.
pub struct Next<'a> {
    rest: &'a [Arc<dyn StepMiddleware>],
    run: &'a Run<'a>,
}

impl<'a> Next<'a> {
    /// Passes the step to the next middleware, or to the model after the last one.
    pub fn run(self, step: PendingStep) -> BoxFuture<'a, laravel::Result<StepResult>> {
        match self.rest.split_first() {
            Some((first, rest)) => first.handle(step, Next { rest, run: self.run }),
            None => (self.run)(step),
        }
    }
}

/// Middleware around each step: an agent's `middleware()`.
pub trait StepMiddleware: Send + Sync + 'static {
    /// Handles the step: pass it on with `next.run(step)`, answer it with a [`StepResponse`], or
    /// stop the agent with [`StepResult::stop`].
    fn handle<'a>(&'a self, step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>>;
}

/// Runs `step` through `middleware`, then `run`: `runStep()`.
pub(crate) async fn run_step<'a>(
    step: PendingStep,
    middleware: &'a [Arc<dyn StepMiddleware>],
    run: &'a Run<'a>,
) -> laravel::Result<StepResult> {
    Next { rest: middleware, run }.run(step).await
}

/// When [`Stop`] stops: a fixed answer or a test of the step.
pub trait StopCondition: Send + Sync + 'static {
    /// Whether to stop before `step`.
    fn holds(&self, step: &PendingStep) -> bool;
}

impl StopCondition for bool {
    fn holds(&self, _step: &PendingStep) -> bool {
        *self
    }
}

impl<F: Fn(&PendingStep) -> bool + Send + Sync + 'static> StopCondition for F {
    fn holds(&self, step: &PendingStep) -> bool {
        self(step)
    }
}

/// Stops the agent before a step when a condition holds: `Laravel\Ai\Middleware\Stop`.
pub struct Stop {
    condition: Box<dyn StopCondition>,
    negate: bool,
}

impl Stop {
    /// Stops when the condition holds: `Stop::when()`.
    pub fn when(condition: impl StopCondition) -> Self {
        Self {
            condition: Box::new(condition),
            negate: false,
        }
    }

    /// Stops unless the condition holds: `Stop::unless()`.
    pub fn unless(condition: impl StopCondition) -> Self {
        Self {
            condition: Box::new(condition),
            negate: true,
        }
    }
}

impl StepMiddleware for Stop {
    fn handle<'a>(&'a self, step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>> {
        if self.condition.holds(&step) != self.negate {
            return Box::pin(async { Ok(StepResult::Stop) });
        }
        next.run(step)
    }
}

impl PendingStep {
    pub(crate) fn into_request(self, provider: crate::lab::Provider) -> crate::gateway::StepRequest {
        crate::gateway::StepRequest {
            provider,
            model: self.model,
            instructions: self.instructions,
            messages: self.messages,
            tools: self.tools,
            schema: self.schema,
            options: crate::gateway::TextGenerationOptions {
                max_tokens: self.max_tokens,
                temperature: self.temperature,
                top_p: self.top_p,
                provider_options: self.provider_options,
                strict: self.strict,
                tool_choice: self.tool_choice,
                cache_instructions: self.cache_instructions,
                cache_tool_definitions: self.cache_tool_definitions,
            },
            timeout: self.timeout,
            continuation_token: None,
            is_final_step: self.is_final_step,
        }
    }

    pub(crate) fn from_request(
        request: &crate::gateway::StepRequest,
        number: u32,
        max_steps: u32,
        steps: &[Step],
        usage: TextUsage,
        invocation_id: &str,
    ) -> Self {
        Self {
            number,
            is_final_step: number + 1 >= max_steps,
            provider: request.provider.name().to_owned(),
            model: request.model.clone(),
            instructions: request.instructions.clone(),
            messages: request.messages.clone(),
            tools: request.tools.clone(),
            schema: request.schema.clone(),
            max_tokens: request.options.max_tokens,
            provider_options: request.options.provider_options.clone(),
            steps: steps.to_vec(),
            usage,
            timeout: request.timeout,
            invocation_id: invocation_id.to_owned(),
            tool_choice: request.options.tool_choice.clone(),
            cache_instructions: request.options.cache_instructions.clone(),
            cache_tool_definitions: request.options.cache_tool_definitions.clone(),
            temperature: request.options.temperature,
            top_p: request.options.top_p,
            strict: request.options.strict,
        }
    }
}
