//! Agents: `Laravel\Ai\Contracts\Agent` with `Promptable`, and the text generation loop.

use std::any::{TypeId, type_name};
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use laravel::str::Str;
use serde_json::Value;

use crate::config;
use crate::data::{FinishReason, Meta, Step, TextUsage, ToolResult};
use crate::events::{self, AgentPrompt, AgentPrompted, InvokingTool, PromptingAgent, ToolInvoked};
use crate::gateway::{self, StepRequest, TextGenerationOptions};
use crate::lab::Provider;
use crate::messages::Message;
use crate::responses::AgentResponse;
use crate::schema::{JsonSchema, Properties, fake_data};
use crate::testing::{self, FakeResponse, Responses};
use crate::tools::{Request, Tools, short_type_name};

/// The default ceiling of the derived step budget: `TextGenerationLoop::DEFAULT_MAX_STEPS`.
const DEFAULT_MAX_STEPS: u32 = 25;

/// An agent: instructions, and optionally a conversation, tools and a structured output schema.
///
/// ```ignore
/// use laravel_ai::{Agent, Tools};
///
/// struct SalesCoach;
///
/// impl Agent for SalesCoach {
///     fn instructions(&self) -> String {
///         "You are a sales coach, analyzing transcripts and providing feedback.".into()
///     }
///
///     fn tools(&self, tools: &mut Tools) {
///         tools.add(RetrievePreviousTranscripts);
///     }
/// }
///
/// let response = SalesCoach.prompt("Analyze this sales transcript...").await?;
/// println!("{}", response.text);
/// ```
pub trait Agent: Send + Sync + 'static {
    /// The system instructions: `instructions()`.
    fn instructions(&self) -> String;

    /// The conversation so far: `Conversational::messages()`.
    fn messages(&self) -> Vec<Message> {
        Vec::new()
    }

    /// The tools the agent may call: `HasTools::tools()`.
    fn tools(&self, _tools: &mut Tools) {}

    /// The agent's conversation state, for an agent that remembers conversations: the
    /// `RemembersConversations` trait. See [`ConversationState`](crate::conversations::ConversationState).
    fn conversation(&self) -> Option<&crate::conversations::ConversationState> {
        None
    }

    /// How many stored messages a remembered conversation replays: `maxConversationMessages()`.
    fn max_conversation_messages(&self) -> usize {
        100
    }

    /// The structured output's properties, for a structured agent: `HasStructuredOutput::schema()`.
    fn schema(&self, _schema: &JsonSchema) -> Option<Properties> {
        None
    }

    /// The provider, or providers to fail over between: the `#[Provider]` attribute. `ai.default`
    /// when `None`.
    fn provider(&self) -> Option<String> {
        None
    }

    /// The providers to fail over between, with optional models: the `#[Provider]` attribute
    /// with an array, such as `[("openai", None), ("anthropic", Some("claude-…"))]`. When the
    /// first is rate limited, overloaded, out of credits or unreachable, the next is prompted.
    /// Empty uses [`provider`](Self::provider).
    fn providers(&self) -> Vec<(String, Option<String>)> {
        Vec::new()
    }

    /// Prompts the provider's smartest model by default: the `#[UseSmartestModel]` attribute.
    fn use_smartest_model(&self) -> bool {
        false
    }

    /// Prompts the provider's cheapest model by default: the `#[UseCheapestModel]` attribute.
    fn use_cheapest_model(&self) -> bool {
        false
    }

    /// The stream events not to broadcast, by class name such as `TextDelta`: the
    /// `#[WithoutBroadcasting]` attribute.
    fn without_broadcasting(&self) -> Vec<&'static str> {
        Vec::new()
    }

    /// The agent as JSON, for the queue: set by [`queueable!`](crate::queueable).
    #[doc(hidden)]
    fn __queue_payload(&self) -> Option<laravel::Result<(&'static str, serde_json::Value)>> {
        None
    }

    /// The model: the `#[Model]` attribute. The provider's default when `None`.
    fn model(&self) -> Option<String> {
        None
    }

    /// The timeout in seconds: the `#[Timeout]` attribute. 60 by default.
    fn timeout(&self) -> u64 {
        60
    }

    /// The name another agent calls this one by as a tool: `CanActAsTool::name()`. The type's
    /// name by default.
    fn tool_name(&self) -> Option<String> {
        None
    }

    /// What this agent does, as a tool of another agent: `CanActAsTool::description()`.
    fn tool_description(&self) -> Option<String> {
        None
    }

    /// Skills the agent may load: `HasSkills::skills()`. They become a `LoadSkill` tool.
    fn skills(&self) -> Vec<crate::skills::SkillSource> {
        Vec::new()
    }

    /// Middleware around each generation step: `HasMiddleware::middleware()`.
    fn middleware(&self) -> Vec<std::sync::Arc<dyn crate::middleware::StepMiddleware>> {
        Vec::new()
    }

    /// The nucleus sampling: the `#[TopP]` attribute or `topP()`.
    fn top_p(&self) -> Option<f64> {
        None
    }

    /// Whether and which tool the model must call: `toolChoice()` or the `#[ToolChoice]`
    /// attribute. It applies to the first step; a forced call isn't forced again.
    fn tool_choice(&self) -> Option<crate::tool_choice::ToolChoice> {
        None
    }

    /// Options merged into every request to the provider with this driver:
    /// `HasProviderOptions::providerOptions()`.
    fn provider_options(&self, _driver: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::Map::new()
    }

    /// Whether the structured output schema is strict: the `#[Strict]` attribute.
    fn strict(&self) -> bool {
        false
    }

    /// The step budget: the `#[MaxSteps]` attribute. By default 1.5 × the number of tools, at
    /// most 25, or 5 without tools.
    fn max_steps(&self) -> Option<u32> {
        None
    }

    /// Whether a call to a tool the agent doesn't have is answered with the available tools'
    /// names instead of failing the run, with one more step to recover: `#[RepairToolCalls]`.
    fn repair_tool_calls(&self) -> bool {
        false
    }

    /// A cache breakpoint after the instructions: the `#[CacheInstructions]` attribute.
    fn cache_instructions(&self) -> Option<crate::prompt_cache::CacheInstructions> {
        None
    }

    /// A cache breakpoint after the tool definitions: the `#[CacheToolDefinitions]` attribute.
    fn cache_tool_definitions(&self) -> Option<crate::prompt_cache::CacheToolDefinitions> {
        None
    }

    /// The token limit: the `#[MaxTokens]` attribute.
    fn max_tokens(&self) -> Option<u32> {
        None
    }

    /// The temperature: the `#[Temperature]` attribute.
    fn temperature(&self) -> Option<f64> {
        None
    }

    /// Prompts the agent: `prompt($prompt)`. Await it, or set the provider, model or timeout
    /// first.
    fn prompt(&self, prompt: impl Into<String>) -> PendingPrompt<'_, Self>
    where
        Self: Sized,
    {
        PendingPrompt {
            agent: self,
            prompt: prompt.into(),
            provider: None,
            model: None,
            timeout: None,
            providers: None,
            invocation_id: None,
            decisions: None,
            attachments: Vec::new(),
            final_attempt: true,
            messages: None,
            tools: None,
        }
    }

    /// Prompts the agent with a request's input: its approval decisions, or its user message
    /// and attachments: `prompt($input)`.
    ///
    /// # Errors
    ///
    /// Fails for input with neither.
    fn prompt_input(&self, input: &impl AgentInput) -> laravel::Result<PendingPrompt<'_, Self>>
    where
        Self: Sized,
    {
        if let Some(decisions) = input.decisions() {
            return Ok(self.resume(decisions));
        }
        match input.message() {
            Some(Message::User { content, attachments }) => Ok(self.prompt(content).attachments(attachments)),
            _ => Err(crate::error::AiError::InvalidArgument(
                "The agent input contains no user message or approval decisions.".into(),
            )
            .into()),
        }
    }

    /// Continues a run paused for tool approvals with the user's decisions: `prompt($decisions)`.
    /// The paused turn comes from the remembered conversation, or from
    /// [`messages`](Self::messages).
    fn resume(&self, decisions: crate::approvals::Decisions) -> PendingPrompt<'_, Self>
    where
        Self: Sized,
    {
        let mut pending = self.prompt("");
        pending.decisions = Some(decisions);
        pending
    }

    /// Streams the answer to a prompt: `stream($prompt)`. Return it from a route for server-sent
    /// events, iterate it as a `Stream`, or `collect()` it.
    ///
    /// # Errors
    ///
    /// Fails for a structured agent, or a provider without text generation.
    fn stream(&self, prompt: impl Into<String>) -> laravel::Result<crate::stream::StreamableAgentResponse>
    where
        Self: Sized,
    {
        self.prompt(prompt).stream()
    }

    /// Fakes the agent for the running application: `Agent::fake($responses)`. Prompts get the
    /// responses in order, then `Fake response for prompt: ...` (or fake structured data).
    fn fake<R: Into<FakeResponse>>(responses: impl IntoIterator<Item = R>) -> AgentFake<Self>
    where
        Self: Sized,
    {
        let responses = responses.into_iter().map(Into::into).collect();
        testing::state().with(|state| {
            state.agents.insert(TypeId::of::<Self>(), Responses::List(responses, 0));
            state.prompts.remove(&TypeId::of::<Self>());
        });
        AgentFake(std::marker::PhantomData)
    }

    /// Fakes the agent with a closure that answers each prompt: `Agent::fake(fn ($prompt) => ...)`.
    fn fake_using<R: Into<FakeResponse>>(respond: impl Fn(&AgentPrompt) -> R + Send + Sync + 'static) -> AgentFake<Self>
    where
        Self: Sized,
    {
        testing::state().with(|state| {
            state.agents.insert(
                TypeId::of::<Self>(),
                Responses::Closure(Arc::new(move |prompt| respond(prompt).into())),
            );
            state.prompts.remove(&TypeId::of::<Self>());
        });
        AgentFake(std::marker::PhantomData)
    }
}

/// A prompt being prepared: what [`Agent::prompt`] returns. Await it to get the answer.
#[must_use = "the agent is only prompted when awaited"]
pub struct PendingPrompt<'a, A: Agent> {
    agent: &'a A,
    prompt: String,
    provider: Option<String>,
    model: Option<String>,
    timeout: Option<u64>,
    providers: Option<Vec<(String, Option<String>)>>,
    invocation_id: Option<String>,
    decisions: Option<crate::approvals::Decisions>,
    attachments: Vec<crate::files::File>,
    /// Whether no provider is left to fail over to: `AgentPrompt::$isFinalAttempt`.
    final_attempt: bool,
    /// The ad-hoc history: `withMessages()`.
    messages: Option<Vec<Message>>,
    /// The runtime tool override: `withTools()`.
    tools: Option<RuntimeTools>,
}

type RuntimeTools = std::sync::Arc<dyn Fn(Tools) -> Tools + Send + Sync>;

/// What a request gives an agent: a user message or approval decisions, such as a chat UI's
/// request: `Laravel\Ai\Contracts\AgentInput`.
pub trait AgentInput {
    /// The user's message, a [`Message::User`].
    fn message(&self) -> Option<Message>;

    /// The approval decisions, when the request resumes a paused run.
    fn decisions(&self) -> Option<crate::approvals::Decisions>;
}

impl<A: Agent> PendingPrompt<'_, A> {
    /// Images, documents, audio or video sent with the prompt: `prompt($prompt, $attachments)`.
    pub fn attachments(mut self, attachments: impl IntoIterator<Item = crate::files::File>) -> Self {
        self.attachments.extend(attachments);
        self
    }

    /// The providers to fail over between, with optional models: `prompt(provider: [...])`.
    pub fn providers<P: Into<String>>(mut self, providers: impl IntoIterator<Item = (P, Option<String>)>) -> Self {
        self.providers = Some(
            providers
                .into_iter()
                .map(|(provider, model)| (provider.into(), model))
                .collect(),
        );
        self
    }

    /// Streams the answer and broadcasts each event to the channels as it arrives, then returns
    /// the whole answer: `broadcast()`. Events named by [`Agent::without_broadcasting`] are not
    /// broadcast.
    ///
    /// # Errors
    ///
    /// Fails as [`stream`](Self::stream) and the broadcasts do.
    pub async fn broadcast(
        self,
        channels: Vec<laravel::broadcast::Channel>,
    ) -> laravel::Result<crate::stream::StreamedAgentResponse> {
        let without = self.agent.without_broadcasting();
        let mut stream = self.stream()?;
        while let Some(event) = futures_util::StreamExt::next(&mut stream).await {
            let event = event?;
            if !crate::broadcasting::excluded(&without, &event) {
                crate::broadcasting::broadcast(&event, &channels).await?;
            }
        }
        stream.collect().await
    }

    /// `broadcastNow()`: broadcasts are sent as they happen, as [`broadcast`](Self::broadcast)
    /// already does.
    ///
    /// # Errors
    ///
    /// Fails as [`broadcast`](Self::broadcast) does.
    pub async fn broadcast_now(
        self,
        channels: Vec<laravel::broadcast::Channel>,
    ) -> laravel::Result<crate::stream::StreamedAgentResponse> {
        self.broadcast(channels).await
    }

    /// Prompts the agent on a queue worker, once the returned
    /// [`QueuedResponse`](crate::queued::QueuedResponse) is awaited: `queue()`. The agent must be
    /// declared with [`queueable!`](crate::queueable). Awaiting it fails when the agent isn't
    /// queueable or the job can't be dispatched.
    pub fn queue(self) -> crate::queued::QueuedResponse<crate::responses::AgentResponse> {
        self.queue_with(None)
    }

    /// Streams and broadcasts the answer on a queue worker, once the returned
    /// [`QueuedResponse`](crate::queued::QueuedResponse) is awaited: `broadcastOnQueue()`.
    pub fn broadcast_on_queue(
        self,
        channels: Vec<laravel::broadcast::Channel>,
    ) -> crate::queued::QueuedResponse<crate::stream::StreamedAgentResponse> {
        self.queue_with(Some(channels))
    }

    fn queue_with<R: 'static>(
        self,
        channels: Option<Vec<laravel::broadcast::Channel>>,
    ) -> crate::queued::QueuedResponse<R> {
        let queued = crate::broadcasting::QueuedAgentPrompt {
            prompt: self.prompt.clone(),
            provider: self.provider.clone(),
            model: self.model.clone(),
        };
        if testing::is_faked::<A>() {
            testing::state().with(|state| state.queued.entry(TypeId::of::<A>()).or_default().push(queued.clone()));
        }
        let payload = self.agent.__queue_payload().ok_or_else(|| {
            crate::error::AiError::Unsupported(format!(
                "The agent [{}] isn't queueable: declare it with `laravel_ai::queueable!`.",
                type_name::<A>()
            ))
            .into()
        });
        let (name, payload) = match payload.and_then(|payload| payload) {
            Ok(payload) => payload,
            Err(error) => return crate::queued::QueuedResponse::failed(error),
        };
        crate::queued::QueuedResponse::dispatching(move |callbacks| async move {
            crate::broadcasting::dispatch(name, payload, queued, channels.as_deref(), callbacks).await
        })
    }

    /// The providers and models to try, in order: `getProvidersAndModelsForFailover()`.
    fn candidates(&self) -> Vec<(String, Option<String>)> {
        if let Some(providers) = &self.providers {
            return providers.clone();
        }
        if let Some(provider) = &self.provider {
            return vec![(provider.clone(), self.model.clone())];
        }
        let providers = self.agent.providers();
        if !providers.is_empty() {
            return providers;
        }
        let provider = self
            .agent
            .provider()
            .unwrap_or_else(|| config::current().default.clone());
        vec![(provider, self.model.clone().or_else(|| self.agent.model()))]
    }

    fn attempt(&self, provider: &str, model: Option<String>, invocation_id: &str, final_attempt: bool) -> Self {
        PendingPrompt {
            agent: self.agent,
            prompt: self.prompt.clone(),
            provider: Some(provider.to_owned()),
            model,
            timeout: self.timeout,
            providers: None,
            invocation_id: Some(invocation_id.to_owned()),
            decisions: self.decisions.clone(),
            attachments: self.attachments.clone(),
            final_attempt,
            messages: self.messages.clone(),
            tools: self.tools.clone(),
        }
    }

    /// Prompts with this history, such as a chat UI's earlier messages: `withMessages()`.
    /// A conversational agent keeps its own history and refuses one.
    pub fn with_messages(mut self, messages: impl IntoIterator<Item = Message>) -> Self {
        self.messages = Some(messages.into_iter().collect());
        self
    }

    /// Replaces the agent's tools for this prompt, given the tools it declares: `withTools()`.
    pub fn with_tools(mut self, tools: impl Fn(Tools) -> Tools + Send + Sync + 'static) -> Self {
        self.tools = Some(std::sync::Arc::new(tools));
        self
    }

    fn ad_hoc_messages(&self) -> laravel::Result<Vec<Message>> {
        match &self.messages {
            Some(_) if self.agent.conversation().is_some() => Err(crate::error::AiError::Unsupported(
                "Ad-hoc message history may not be combined with a conversational agent.".into(),
            )
            .into()),
            Some(messages) => Ok(messages.clone()),
            None => Ok(Vec::new()),
        }
    }

    /// Streams the answer instead of waiting for it: `stream($prompt)`. Nothing is sent until the
    /// response is read.
    ///
    /// # Errors
    ///
    /// Fails for a structured agent ("Streaming structured output is not currently supported."),
    /// or a provider without text generation.
    pub fn stream(self) -> laravel::Result<crate::stream::StreamableAgentResponse> {
        let candidates = self.candidates();
        if candidates.len() <= 1 || testing::is_faked::<A>() {
            return stream_prompt(self);
        }
        // Each attempt is set up now and only sends when read; a provider fails over only while
        // nothing of its stream has reached the reader yet.
        let invocation_id = self
            .invocation_id
            .clone()
            .unwrap_or_else(|| laravel::str::uuid7().to_string());
        let mut attempts = Vec::new();
        let total = candidates.len();
        for (index, (provider, model)) in candidates.iter().enumerate() {
            let attempt = self.attempt(provider, model.clone(), &invocation_id, index + 1 == total);
            let resolved = model
                .clone()
                .unwrap_or_else(|| default_model(self.agent, &Provider::named(&config::current(), provider)));
            attempts.push((provider.clone(), resolved, stream_prompt(attempt)?));
        }
        let agent = type_name::<A>().to_owned();
        let meta = Meta::default();
        let id = invocation_id.clone();
        let events = async_stream::stream! {
            let total = attempts.len();
            for (index, (provider, model, mut attempt)) in attempts.into_iter().enumerate() {
                let mut yielded = false;
                let mut failed = None;
                while let Some(event) = futures_util::StreamExt::next(&mut attempt).await {
                    match event {
                        Ok(event) => {
                            yielded = true;
                            yield Ok(event);
                        }
                        Err(error) => {
                            failed = Some(error);
                            break;
                        }
                    }
                }
                let Some(error) = failed else { return };
                let failoverable = error.downcast_ref::<crate::error::AiError>().is_some_and(crate::error::AiError::is_failoverable);
                if yielded || !failoverable || index + 1 == total {
                    yield Err(error);
                    return;
                }
                if let Err(error) = events::dispatch(crate::events::AgentFailedOver {
                    invocation_id: id.clone(),
                    agent: agent.clone(),
                    provider: provider.clone(),
                    model: model.clone(),
                    error: error.to_string(),
                })
                .await
                {
                    yield Err(error);
                    return;
                }
            }
        };
        Ok(crate::stream::StreamableAgentResponse::new(invocation_id, events, meta))
    }

    /// The provider: `prompt(provider: ...)`.
    pub fn provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    /// The model: `prompt(model: ...)`.
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    /// The timeout in seconds: `prompt(timeout: ...)`.
    pub fn timeout(mut self, seconds: u64) -> Self {
        self.timeout = Some(seconds);
        self
    }
}

impl<'a, A: Agent> IntoFuture for PendingPrompt<'a, A> {
    type Output = laravel::Result<AgentResponse>;
    type IntoFuture = Pin<Box<dyn Future<Output = Self::Output> + Send + 'a>>;

    fn into_future(self) -> Self::IntoFuture {
        Box::pin(run(self))
    }
}

/// `withModelFailover()`: each provider in turn, the next after a failoverable error.
async fn run<A: Agent>(pending: PendingPrompt<'_, A>) -> laravel::Result<AgentResponse> {
    let candidates = pending.candidates();
    if candidates.len() <= 1 {
        return run_one(pending).await;
    }
    let invocation_id = pending
        .invocation_id
        .clone()
        .unwrap_or_else(|| laravel::str::uuid7().to_string());
    let total = candidates.len();
    for (index, (provider, model)) in candidates.into_iter().enumerate() {
        let resolved = model
            .clone()
            .unwrap_or_else(|| default_model(pending.agent, &Provider::named(&config::current(), &provider)));
        match run_one(pending.attempt(&provider, model, &invocation_id, index + 1 == total)).await {
            Ok(response) => return Ok(response),
            Err(error)
                if index + 1 < total
                    && error
                        .downcast_ref::<crate::error::AiError>()
                        .is_some_and(crate::error::AiError::is_failoverable) =>
            {
                events::dispatch(crate::events::AgentFailedOver {
                    invocation_id: invocation_id.clone(),
                    agent: type_name::<A>().to_owned(),
                    provider,
                    model: resolved,
                    error: error.to_string(),
                })
                .await?;
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the last provider returns")
}

/// The model of a provider when the agent names none: `getDefaultModelFor()`.
/// `TextGenerationOptions::forAgent()->forStep($step)`.
fn step_options<A: Agent>(agent: &A, provider: &Provider, step_number: u32) -> TextGenerationOptions {
    let options = agent.provider_options(provider.driver());
    let tool_choice = agent
        .tool_choice()
        .filter(|choice| step_number == 0 || !choice.forces_a_call());
    TextGenerationOptions {
        max_tokens: agent.max_tokens(),
        temperature: agent.temperature(),
        top_p: agent.top_p(),
        provider_options: (!options.is_empty()).then_some(options),
        strict: agent.strict(),
        tool_choice,
        cache_instructions: agent.cache_instructions(),
        cache_tool_definitions: agent.cache_tool_definitions(),
    }
}

fn elapsed_ms(started: std::time::Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn default_model<A: Agent>(agent: &A, provider: &Provider) -> String {
    if agent.use_smartest_model() {
        provider.smartest_text_model()
    } else if agent.use_cheapest_model() {
        provider.cheapest_text_model()
    } else {
        provider.default_text_model()
    }
}

async fn run_one<A: Agent>(pending: PendingPrompt<'_, A>) -> laravel::Result<AgentResponse> {
    let ad_hoc = pending.ad_hoc_messages()?;
    let agent = pending.agent;
    let config = config::current();
    let name = pending
        .provider
        .or_else(|| agent.provider())
        .unwrap_or_else(|| config.default.clone());
    let provider = Provider::named(&config, &name);
    let model = pending
        .model
        .or_else(|| agent.model())
        .unwrap_or_else(|| default_model(agent, &provider));
    let model = provider.required_model("text", model)?;
    let timeout = pending.timeout.unwrap_or_else(|| agent.timeout());
    let invocation_id = pending
        .invocation_id
        .clone()
        .unwrap_or_else(|| laravel::str::uuid7().to_string());
    let agent_name = type_name::<A>().to_owned();
    let decisions = pending.decisions.clone();

    let prompt = AgentPrompt {
        agent: agent_name.clone(),
        prompt: pending.prompt.clone(),
        provider: provider.name().to_owned(),
        model: model.clone(),
        timeout,
        parent_invocation_id: parent_invocation().0,
        parent_tool_invocation_id: parent_invocation().1,
    };
    let schema = agent.schema(&JsonSchema);

    let (history, mut turn) =
        crate::conversations::begin(agent.conversation(), agent.max_conversation_messages()).await?;
    if let Some(turn) = turn.as_mut() {
        turn.attachments = pending.attachments.clone();
    }
    let agent_class = agent_name.clone();
    let resuming = decisions.is_some();
    let remember = async |response: &mut AgentResponse,
                          faked: bool,
                          error: Option<&str>,
                          approval_results: &[ToolResult]|
           -> laravel::Result<()> {
        if let (Some(state), Some(turn)) = (agent.conversation(), turn.as_ref()) {
            response.conversation_id = if resuming {
                crate::conversations::remember_resumed(state, approval_results, response, error).await?
            } else {
                crate::conversations::remember(
                    state,
                    turn,
                    &agent_class,
                    provider.name(),
                    &pending.prompt,
                    response,
                    error,
                    faked,
                )
                .await?
            };
        }
        Ok(())
    };

    if !resuming && let Some(mut response) = fake_response::<A>(&prompt, schema.as_ref(), &invocation_id) {
        remember(&mut response, true, None, &[]).await?;
        return Ok(response);
    }

    provider.ensure_text()?;
    events::dispatch(PromptingAgent {
        invocation_id: invocation_id.clone(),
        prompt: prompt.clone(),
    })
    .await?;

    let final_attempt = pending.final_attempt;
    let result: laravel::Result<AgentResponse> = async {
    let mut tools = Tools::new();
    agent.tools(&mut tools);
    crate::skills::merge_into(&mut tools, agent.skills(), &agent_name);
    let tools = match &pending.tools {
        Some(runtime) => runtime(tools),
        None => tools,
    };
    let tools = crate::provider_tools::supported_by(&provider, tools);
    crate::provider_tools::definitions(&provider, &tools)?;
    let max_steps = agent.max_steps().map_or_else(
        || {
            let count = u32::try_from(crate::provider_tools::budget(&tools)).unwrap_or(u32::MAX);
            let derived = if count > 0 {
                ((f64::from(count) * 1.5).round() as u32).min(DEFAULT_MAX_STEPS)
            } else {
                5
            };
            derived + u32::from(agent.repair_tool_calls())
        },
        |steps| steps.max(1),
    );

    let mut messages = history;
    messages.extend(ad_hoc);
    messages.extend(agent.messages());

    let mut steps: Vec<Step> = Vec::new();
    let mut usage = TextUsage::default();
    let mut last = gateway::StepResponse::default();
    let mut pending_approvals: Vec<crate::approvals::PendingApproval> = Vec::new();
    let mut approval_results: Vec<ToolResult> = Vec::new();

    match &decisions {
        Some(decisions) => {
            // `resumeFromApproval()`: the decided calls run or are denied, then the loop goes on
            // unless a call was rejected without a message for the model.
            let (results, should_continue) =
                resolve_approvals(&tools, &mut messages, decisions, &invocation_id, &agent_name).await?;
            approval_results = results;
            if !should_continue {
                let mut response = AgentResponse {
                    invocation_id: invocation_id.clone(),
                    text: String::new(),
                    usage,
                    meta: Meta::new(provider.name(), &model),
                    steps,
                    structured: None,
                    conversation_id: None,
                    pending_approvals,
                    approval_results: approval_results.clone(),
                };
                remember(&mut response, false, None, &approval_results).await?;
                return Ok(response);
            }
        }
        None => messages.push(Message::user_with(pending.prompt.clone(), pending.attachments.clone())),
    }
    gateway::inline_attachments(&mut messages, provider.driver()).await?;

    let step_middleware = agent.middleware();
    let mut continuation: Option<String> = None;
    let mut previous: Option<(String, String)> = None;
    for step_number in 0..max_steps {
        let request = StepRequest {
            provider: provider.clone(),
            model: model.clone(),
            instructions: agent.instructions(),
            messages: messages.clone(),
            tools: tools.clone(),
            schema: schema.clone(),
            options: step_options(agent, &provider, step_number),
            timeout,
            continuation_token: None,
            is_final_step: step_number + 1 >= max_steps,
        };
        let is_final_step = step_number + 1 >= max_steps;
        // `runStep()`: the agent's middleware around the step.
        let pending_step = crate::middleware::PendingStep::from_request(
            &request,
            step_number,
            max_steps,
            &steps,
            usage,
            &invocation_id,
        );
        let prepared: std::sync::Mutex<Option<crate::middleware::PendingStep>> = std::sync::Mutex::new(None);
        let step_provider = provider.clone();
        let started: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let history = messages.clone();
        let run = |step: crate::middleware::PendingStep| -> futures_util::future::BoxFuture<'_, laravel::Result<crate::middleware::StepResult>> {
            *prepared.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(step.clone());
            // `stepContextFor()`: a continuation replays only unchanged history, model and instructions.
            let unchanged = step.messages == history
                && previous.as_ref().is_some_and(|(model, instructions)| *model == step.model && *instructions == step.instructions);
            let messages_sent = step.messages.clone();
            let step_model = step.model.clone();
            let mut request = step.into_request(step_provider.clone());
            request.continuation_token = if unchanged { continuation.clone() } else { None };
            let started = &started;
            let agent_name = &agent_name;
            let invocation_id = &invocation_id;
            Box::pin(async move {
                events::dispatch(crate::events::StartingStep {
                    invocation_id: invocation_id.clone(),
                    step_number,
                    agent: agent_name.clone(),
                    provider: request.provider.name().to_owned(),
                    model: step_model,
                    is_final_step,
                    messages: messages_sent,
                })
                .await?;
                *started.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(std::time::Instant::now());
                gateway::generate_text_step(&request).await.map(crate::middleware::StepResult::from)
            })
        };
        let outcome = crate::middleware::run_step(pending_step, &step_middleware, &run).await;
        let attempted = started.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
        let prepared_step = prepared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let step_model = prepared_step
            .as_ref()
            .map_or_else(|| model.clone(), |step| step.model.clone());
        if let Some(started) = attempted {
            match &outcome {
                Ok(crate::middleware::StepResult::Response(response)) => {
                    events::dispatch(crate::events::StepCompleted {
                        invocation_id: invocation_id.clone(),
                        step_number,
                        agent: agent_name.clone(),
                        provider: provider.name().to_owned(),
                        model: step_model.clone(),
                        is_final_step,
                        response: (**response).clone(),
                        time: elapsed_ms(started),
                    })
                    .await?;
                }
                Err(error) => {
                    events::dispatch(crate::events::StepFailed {
                        invocation_id: invocation_id.clone(),
                        step_number,
                        agent: agent_name.clone(),
                        provider: provider.name().to_owned(),
                        model: step_model.clone(),
                        is_final_step,
                        error: error.to_string(),
                        time: elapsed_ms(started),
                        usage: None,
                    })
                    .await?;
                }
                _ => {}
            }
        }
        if let Some(step) = &prepared_step {
            previous = Some((step.model.clone(), step.instructions.clone()));
        }
        if let Ok(crate::middleware::StepResult::Response(response)) = &outcome {
            continuation = response.continuation_token.clone();
        }
        let step_tools = prepared_step.map_or_else(|| tools.clone(), |step| step.tools);
        let response = match outcome {
            Ok(crate::middleware::StepResult::Response(response)) => *response,
            Ok(_) => break,
            Err(error) => {
                // `rememberFailedTurn()`: a turn that completed steps is kept, failed.
                if !steps.is_empty() || resuming {
                    let mut failed = AgentResponse {
                        invocation_id: invocation_id.clone(),
                        text: last.text.clone(),
                        usage,
                        meta: last.meta.clone(),
                        steps: steps.clone(),
                        structured: None,
                        conversation_id: None,
                        pending_approvals: Vec::new(),
                        approval_results: Vec::new(),
                    };
                    remember(&mut failed, false, Some(&error.to_string()), &approval_results).await?;
                }
                return Err(error);
            }
        };
        usage = usage.add(&response.usage);

        let wants_tools = response.finish_reason == FinishReason::ToolCalls && !response.tool_calls.is_empty();
        let run = ToolRun {
            is_final_step,
            repair: agent.repair_tool_calls(),
        };
        let mut results = Vec::new();
        if wants_tools {
            unknown_tool(&step_tools, &response.tool_calls, run)?;
            for call in &response.tool_calls {
                // `resolveToolCalls()`: a call whose tool asks for approval waits for the user.
                if let Some(tool) = step_tools.find(&call.name)
                    && let Some(approval) =
                        tool.needs_approval(&crate::tools::Request::for_call(call.arguments.clone(), &call.id))
                {
                    pending_approvals.push(crate::approvals::PendingApproval {
                        id: call.id.clone(),
                        tool: call.name.clone(),
                        arguments: call.arguments.clone(),
                        reason: approval.reason,
                    });
                    continue;
                }
                results.push(invoke_tool(&step_tools, call, &invocation_id, &agent_name, run).await?);
            }
        }

        steps.push(Step {
            text: response.text.clone(),
            tool_calls: response.tool_calls.clone(),
            tool_results: results.clone(),
            finish_reason: response.finish_reason,
            usage: response.usage,
            meta: response.meta.clone(),
            reasoning: response.reasoning.clone(),
            replay_blocks: response.replay_blocks.clone(),
        });

        messages.push(Message::Assistant {
            content: response.text.clone(),
            tool_calls: response.tool_calls.clone(),
            replay_blocks: response.replay_blocks.clone(),
            replay_blocks_provider: Some(provider.driver().to_owned()),
        });
        let done =
            !pending_approvals.is_empty() || (results.is_empty() && response.finish_reason != FinishReason::Continue);
        if !results.is_empty() {
            messages.push(Message::ToolResult { tool_results: results });
        }
        last = response;
        if done {
            break;
        }
    }

    let mut response = AgentResponse {
        invocation_id: invocation_id.clone(),
        text: last.text.clone(),
        usage,
        meta: last.meta.clone(),
        steps,
        structured: schema.as_ref().map(|_| last.structured.clone().unwrap_or_default()),
        conversation_id: None,
        pending_approvals,
        approval_results: approval_results.clone(),
    };
    remember(&mut response, false, None, &approval_results).await?;
    events::dispatch(AgentPrompted {
        invocation_id: invocation_id.clone(),
        prompt: prompt.clone(),
        response: response.clone(),
    })
    .await?;
    let conversation_user = agent.conversation().and_then(crate::conversations::ConversationState::participant);
    if response.has_pending_approvals() {
        events::dispatch(crate::events::ToolApprovalRequested {
            invocation_id: invocation_id.clone(),
            agent: agent_name.clone(),
            pending_approvals: response.pending_approvals.clone(),
            conversation_id: response.conversation_id.clone(),
            conversation_user: conversation_user.clone(),
        })
        .await?;
    }
    if resuming {
        events::dispatch(crate::events::ToolApprovalResolved {
            invocation_id: invocation_id.clone(),
            agent: agent_name.clone(),
            tool_results: approval_results.clone(),
            conversation_id: response.conversation_id.clone(),
            conversation_user,
        })
        .await?;
    }
    Ok(response)
    }
    .await;

    // `recordAgentFailure()`: a failoverable error isn't the end while another provider is left.
    if let Err(error) = &result {
        let will_retry = !final_attempt
            && error
                .downcast_ref::<crate::error::AiError>()
                .is_some_and(crate::error::AiError::is_failoverable);
        if !will_retry {
            events::dispatch(crate::events::AgentFailed {
                invocation_id,
                prompt,
                error: error.to_string(),
            })
            .await?;
        }
    }
    result
}

/// The latest assistant turn's tool calls that no result answers yet: `pendingToolCalls()`.
fn pending_tool_calls(messages: &[Message]) -> Vec<crate::data::ToolCall> {
    let Some(position) = messages
        .iter()
        .rposition(|message| matches!(message, Message::Assistant { .. }))
    else {
        return Vec::new();
    };
    let Message::Assistant { tool_calls, .. } = &messages[position] else {
        return Vec::new();
    };
    let answered: Vec<&str> = messages[position + 1..]
        .iter()
        .filter_map(|message| match message {
            Message::ToolResult { tool_results } => Some(tool_results),
            _ => None,
        })
        .flatten()
        .map(|result| result.id.as_str())
        .collect();
    tool_calls
        .iter()
        .filter(|call| !answered.contains(&call.id.as_str()))
        .cloned()
        .collect()
}

/// `validateApproval()` and `resolveApprovalResults()`: checks the decisions against the pending
/// calls, runs the approved ones and denies the rejected ones, and appends their results.
async fn resolve_approvals(
    tools: &Tools,
    messages: &mut Vec<Message>,
    decisions: &crate::approvals::Decisions,
    invocation_id: &str,
    agent_name: &str,
) -> laravel::Result<(Vec<ToolResult>, bool)> {
    use crate::approvals::Decision;

    let pending = pending_tool_calls(messages);
    if pending.is_empty() {
        return Err(crate::error::AiError::ApprovalMismatch("There are no tool calls pending approval.".into()).into());
    }
    let gated: Vec<&crate::data::ToolCall> = pending
        .iter()
        .filter(|call| {
            tools.find(&call.name).is_some_and(|tool| {
                tool.needs_approval(&crate::tools::Request::for_call(call.arguments.clone(), &call.id))
                    .is_some()
            })
        })
        .collect();
    let unknown = decisions.ids().any(|id| !pending.iter().any(|call| &call.id == id));
    let missing = !decisions.has_wildcard() && gated.iter().any(|call| decisions.get(&call.id).is_none());
    if unknown || missing {
        return Err(crate::error::AiError::ApprovalMismatch(
            "Approval decisions do not match the pending tool calls.".into(),
        )
        .into());
    }

    let mut results = Vec::new();
    let mut bare_rejection = false;
    for call in &pending {
        let tool = tools.find(&call.name);
        let approvable = gated.iter().any(|gated| gated.id == call.id);
        let decision = if tool.is_some() && !approvable {
            Decision::Reject(Some(
                "This tool call was not executed because it was not pending approval.".into(),
            ))
        } else {
            decisions.decision_for(&call.id)
        };
        match decision {
            Decision::Reject(result) => {
                bare_rejection |= result.is_none();
                results.push(ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    result: Value::String(result.unwrap_or_else(|| "The user rejected this tool call.".into())),
                    result_id: call.result_id.clone(),
                    denied: true,
                    failed: false,
                });
            }
            Decision::Approve | Decision::Edit(_) => {
                if tool.is_none() {
                    return Err(crate::error::AiError::NoSuchTool(call.name.clone()).into());
                }
                let mut call = call.clone();
                if let Decision::Edit(arguments) = decision {
                    call.arguments = arguments;
                }
                let tool = tool.expect("checked above");
                let (result, failed) = match execute_tool(&tool, &call, invocation_id, agent_name).await? {
                    Ok(text) => (text, false),
                    Err(error) => (format!("The tool call failed: {error}"), true),
                };
                results.push(ToolResult {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                    result: Value::String(result),
                    result_id: call.result_id.clone(),
                    denied: false,
                    failed,
                });
            }
        }
    }

    match messages.last_mut() {
        Some(Message::ToolResult { tool_results }) => tool_results.extend(results.clone()),
        _ => messages.push(Message::ToolResult {
            tool_results: results.clone(),
        }),
    }
    Ok((results, !bare_rejection))
}

/// `StreamsText::stream()` and `TextGenerationLoop::stream()`.
fn stream_prompt<A: Agent>(pending: PendingPrompt<'_, A>) -> laravel::Result<crate::stream::StreamableAgentResponse> {
    use crate::stream::{StreamEvent, StreamEventKind, StreamableAgentResponse, StreamedAgentResponse, event_id};

    let ad_hoc = pending.ad_hoc_messages()?;
    let agent = pending.agent;
    let config = config::current();
    let name = pending
        .provider
        .or_else(|| agent.provider())
        .unwrap_or_else(|| config.default.clone());
    let provider = Provider::named(&config, &name);
    let model = pending
        .model
        .or_else(|| agent.model())
        .unwrap_or_else(|| default_model(agent, &provider));
    let model = provider.required_model("text", model)?;
    let timeout = pending.timeout.unwrap_or_else(|| agent.timeout());
    let invocation_id = pending
        .invocation_id
        .clone()
        .unwrap_or_else(|| laravel::str::uuid7().to_string());
    let agent_name = type_name::<A>().to_owned();

    if agent.schema(&JsonSchema).is_some() {
        return Err(crate::error::AiError::InvalidArgument(
            "Streaming structured output is not currently supported.".to_owned(),
        )
        .into());
    }

    let prompt = AgentPrompt {
        agent: agent_name.clone(),
        prompt: pending.prompt.clone(),
        provider: provider.name().to_owned(),
        model: model.clone(),
        timeout,
        parent_invocation_id: parent_invocation().0,
        parent_tool_invocation_id: parent_invocation().1,
    };
    let meta = Meta::new(provider.name(), &model);
    let mut turn = crate::conversations::turn_for(agent.conversation());
    if let Some(turn) = turn.as_mut() {
        turn.attachments = pending.attachments.clone();
    }
    let state = agent.conversation().cloned();
    let max_messages = agent.max_conversation_messages();
    let conversation_shown = turn.as_ref().filter(|turn| turn.remembers).and_then(|turn| {
        turn.pending_id.clone().or_else(|| {
            state
                .as_ref()
                .and_then(crate::conversations::ConversationState::current)
        })
    });
    let prompt_text = pending.prompt.clone();
    let remember_streamed = {
        let state = state.clone();
        let agent_class = agent_name.clone();
        let provider_name = provider.name().to_owned();
        let prompt_text = prompt_text.clone();
        let turn = turn.clone();
        let resuming = pending.decisions.is_some();
        move |response: StreamedAgentResponse,
              faked: bool,
              error: Option<String>,
              approvals: Vec<crate::approvals::PendingApproval>,
              resumed: Vec<ToolResult>| {
            let (state, turn) = (state.clone(), turn.clone());
            let (agent_class, provider_name, prompt_text) =
                (agent_class.clone(), provider_name.clone(), prompt_text.clone());
            async move {
                if let (Some(state), Some(turn)) = (state, turn) {
                    if resuming {
                        let answer = AgentResponse {
                            invocation_id: response.invocation_id.clone(),
                            text: response.text.clone(),
                            usage: response.usage,
                            meta: response.meta.clone(),
                            steps: response.steps.clone(),
                            structured: None,
                            conversation_id: None,
                            pending_approvals: approvals,
                            approval_results: resumed.clone(),
                        };
                        crate::conversations::remember_resumed(&state, &resumed, &answer, error.as_deref()).await?;
                    } else {
                        crate::conversations::remember_parts(
                            &state,
                            &turn,
                            &agent_class,
                            &provider_name,
                            &prompt_text,
                            &response.text,
                            &response.steps,
                            &response.usage,
                            &response.meta,
                            false,
                            error.as_deref(),
                            faked,
                            &approvals,
                        )
                        .await?;
                    }
                }
                laravel::Result::Ok(())
            }
        }
    };
    let finish = |response: StreamableAgentResponse| match &conversation_shown {
        Some(id) => response.within_conversation(id.clone()),
        None => response,
    };

    if let Some(fake) = fake_response::<A>(&prompt, None, &invocation_id) {
        let id = invocation_id.clone();
        let fake_meta = meta.clone();
        let remember = remember_streamed.clone();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(id.clone());
        let mut all = vec![event(StreamEventKind::StreamStart {
            provider: prompt.provider.clone(),
            model: prompt.model.clone(),
            metadata: None,
        })];
        if !fake.text.is_empty() {
            let message_id = event_id();
            all.push(event(StreamEventKind::TextStart {
                message_id: message_id.clone(),
            }));
            for (index, word) in fake.text.split(' ').enumerate() {
                let delta = if index > 0 { format!(" {word}") } else { word.to_owned() };
                all.push(event(StreamEventKind::TextDelta {
                    message_id: message_id.clone(),
                    delta,
                }));
            }
            all.push(event(StreamEventKind::TextEnd { message_id }));
        }
        all.push(event(StreamEventKind::StreamEnd {
            reason: FinishReason::Stop.as_str().to_owned(),
            usage: TextUsage::default(),
            steps: fake.steps.clone(),
        }));
        let events = async_stream::stream! {
            for streamed in all.clone() {
                yield Ok::<StreamEvent, laravel::Error>(streamed);
            }
            if let Err(error) = remember(StreamedAgentResponse::from_events(id.clone(), all, fake_meta), true, None, Vec::new(), Vec::new()).await {
                yield Err(error);
            }
        };
        let events: futures_util::stream::BoxStream<'static, laravel::Result<StreamEvent>> = Box::pin(events);
        return Ok(finish(StreamableAgentResponse::new(invocation_id, events, meta)));
    }

    provider.ensure_text()?;

    let mut tools = Tools::new();
    agent.tools(&mut tools);
    crate::skills::merge_into(&mut tools, agent.skills(), &agent_name);
    let tools = match &pending.tools {
        Some(runtime) => runtime(tools),
        None => tools,
    };
    let tools = crate::provider_tools::supported_by(&provider, tools);
    crate::provider_tools::definitions(&provider, &tools)?;
    let max_steps = agent.max_steps().map_or_else(
        || {
            let count = u32::try_from(crate::provider_tools::budget(&tools)).unwrap_or(u32::MAX);
            let derived = if count > 0 {
                ((f64::from(count) * 1.5).round() as u32).min(DEFAULT_MAX_STEPS)
            } else {
                5
            };
            derived + u32::from(agent.repair_tool_calls())
        },
        |steps| steps.max(1),
    );
    let mut agent_messages = ad_hoc;
    agent_messages.extend(agent.messages());
    let base = StepRequest {
        provider: provider.clone(),
        model: model.clone(),
        instructions: agent.instructions(),
        messages: Vec::new(),
        tools: tools.clone(),
        schema: None,
        options: step_options(agent, &provider, 0),
        timeout,
        continuation_token: None,
        is_final_step: false,
    };
    let later_options = step_options(agent, &provider, 1);
    let repair_tool_calls = agent.repair_tool_calls();

    let id = invocation_id.clone();
    let stream_meta = meta.clone();
    let step_middleware = agent.middleware();
    let decisions = pending.decisions.clone();
    let attachments = pending.attachments.clone();
    let final_attempt = pending.final_attempt;
    let approval_state = state.clone();
    let approval_resuming = pending.decisions.is_some();
    let failed_prompt = prompt.clone();
    let failed_id = invocation_id.clone();
    let events = async_stream::try_stream! {
        events::dispatch(crate::events::StreamingAgent { invocation_id: id.clone(), prompt: prompt.clone() }).await?;
        let event = |kind| StreamEvent::new(kind).with_invocation_id(id.clone());
        let mut all: Vec<StreamEvent> = Vec::new();
        let mut steps: Vec<Step> = Vec::new();
        let mut usage = TextUsage::default();
        let mut final_reason: Option<FinishReason> = None;
        let mut messages = crate::conversations::history(state.as_ref(), max_messages).await?;
        messages.extend(agent_messages);
        let mut pending_approvals: Vec<crate::approvals::PendingApproval> = Vec::new();
        let mut approval_results: Vec<ToolResult> = Vec::new();
        match &decisions {
            Some(decisions) => {
                let (results, should_continue) = resolve_approvals(&tools, &mut messages, decisions, &id, &agent_name).await?;
                for result in &results {
                    let streamed = event(StreamEventKind::ToolResult {
                        successful: result.successful(),
                        error: result.error().map(str::to_owned),
                        denied: result.denied,
                        preliminary: false,
                        tool_result: result.clone(),
                    });
                    all.push(streamed.clone());
                    yield streamed;
                }
                approval_results = results;
                if !should_continue {
                    let end = event(StreamEventKind::StreamEnd {
                        reason: FinishReason::Stop.as_str().to_owned(),
                        usage: TextUsage::default(),
                        steps: Vec::new(),
                    });
                    all.push(end.clone());
                    yield end;
                    let response = StreamedAgentResponse::from_events(id.clone(), all, stream_meta.clone());
                    remember_streamed(response, false, None, Vec::new(), approval_results).await?;
                    return;
                }
            }
            None => messages.push(Message::user_with(prompt_text.clone(), attachments.clone())),
        }
        gateway::inline_attachments(&mut messages, base.provider.driver()).await?;

        let mut continuation: Option<String> = None;
        let mut previous: Option<(String, String)> = None;
        for step_number in 0..max_steps {
            let is_final_step = step_number + 1 >= max_steps;
            let mut request = base.clone();
            request.messages = messages.clone();
            if step_number > 0 {
                request.options = later_options.clone();
            }
            // `runStep()`: the agent's middleware around the step, before it streams.
            let pending_step = crate::middleware::PendingStep::from_request(&request, step_number, max_steps, &steps, usage, &id);
            let run = |step: crate::middleware::PendingStep| -> futures_util::future::BoxFuture<'_, laravel::Result<crate::middleware::StepResult>> {
                Box::pin(async move { Ok(crate::middleware::StepResult::Proceed(Box::new(step))) })
            };
            let outcome = crate::middleware::run_step(pending_step, &step_middleware, &run).await?;
            let mut attempted: Option<(std::time::Instant, String)> = None;
            let (mut step_stream, mut response, step_tools): (gateway::StepStream, Option<Option<gateway::StepResponse>>, Tools) = match outcome {
                crate::middleware::StepResult::Stop => break,
                crate::middleware::StepResult::Response(answer) => (Box::pin(futures_util::stream::empty()), Some(Some(*answer)), tools.clone()),
                crate::middleware::StepResult::Proceed(step) => {
                    let step_tools = step.tools.clone();
                    let unchanged = step.messages == messages
                        && previous.as_ref().is_some_and(|(model, instructions)| *model == step.model && *instructions == step.instructions);
                    previous = Some((step.model.clone(), step.instructions.clone()));
                    let step_model = step.model.clone();
                    let messages_sent = step.messages.clone();
                    let mut step_request = step.into_request(base.provider.clone());
                    step_request.continuation_token = if unchanged { continuation.clone() } else { None };
                    events::dispatch(crate::events::StartingStep {
                        invocation_id: id.clone(),
                        step_number,
                        agent: agent_name.clone(),
                        provider: base.provider.name().to_owned(),
                        model: step_model.clone(),
                        is_final_step,
                        messages: messages_sent,
                    })
                    .await?;
                    attempted = Some((std::time::Instant::now(), step_model));
                    (gateway::generate_stream_step(step_request, id.clone()), None, step_tools)
                }
            };
            let mut last_error: Option<StreamEvent> = None;
            let mut unfinished: Vec<(String, String, String)> = Vec::new();
            let mut reasoning = String::new();

            while let Some(item) = futures_util::StreamExt::next(&mut step_stream).await {
                let item = match item {
                    Ok(item) => item,
                    Err(error) => {
                        if let Some((started, model)) = attempted.take() {
                            events::dispatch(crate::events::StepFailed {
                                invocation_id: id.clone(),
                                step_number,
                                agent: agent_name.clone(),
                                provider: base.provider.name().to_owned(),
                                model,
                                is_final_step,
                                error: error.to_string(),
                                time: elapsed_ms(started),
                                usage: None,
                            })
                            .await?;
                        }
                        Err(error)?;
                        return;
                    }
                };
                match item {
                    gateway::StepItem::Event(streamed) => {
                        match &streamed.kind {
                            StreamEventKind::Error { .. } => last_error = Some(streamed.clone()),
                            StreamEventKind::ReasoningDelta { delta, .. } => reasoning.push_str(delta),
                            StreamEventKind::ToolInputStart { tool_id, tool_name } => {
                                unfinished.push((tool_id.clone(), tool_name.clone(), String::new()));
                            }
                            StreamEventKind::ToolInputDelta { tool_id, delta } => {
                                if let Some(input) = unfinished.iter_mut().find(|input| &input.0 == tool_id) {
                                    input.2.push_str(delta);
                                }
                            }
                            StreamEventKind::ToolCall { tool_call } => unfinished.retain(|input| input.0 != tool_call.id),
                            _ => {}
                        }
                        all.push(streamed.clone());
                        yield streamed;
                    }
                    gateway::StepItem::Done(done) => response = Some(done),
                }
            }

            let Some(Some(mut result)) = response else {
                let message = match last_error.map(|error| error.kind) {
                    Some(StreamEventKind::Error { message, .. }) => message,
                    _ => "The provider ended the stream without a response.".to_owned(),
                };
                if let Some((started, model)) = attempted.take() {
                    events::dispatch(crate::events::StepFailed {
                        invocation_id: id.clone(),
                        step_number,
                        agent: agent_name.clone(),
                        provider: base.provider.name().to_owned(),
                        model,
                        is_final_step,
                        error: message.clone(),
                        time: elapsed_ms(started),
                        usage: None,
                    })
                    .await?;
                }
                if !steps.is_empty() {
                    let mut partial = StreamedAgentResponse::from_events(id.clone(), all.clone(), stream_meta.clone());
                    partial.steps = steps.clone();
                    remember_streamed(partial, false, Some(message.clone()), Vec::new(), Vec::new()).await?;
                }
                Err(crate::error::AiError::Stream(message))?;
                return;
            };

            for (tool_id, tool_name, input) in unfinished {
                let error = event(StreamEventKind::ToolInputError {
                    tool_id,
                    tool_name,
                    input,
                    error: "This tool call was not executed because its input did not complete.".to_owned(),
                });
                all.push(error.clone());
                yield error;
            }
            if result.reasoning.is_empty() {
                result.reasoning = reasoning;
            }
            continuation = result.continuation_token.clone();
            if let Some((started, model)) = attempted.take() {
                events::dispatch(crate::events::StepCompleted {
                    invocation_id: id.clone(),
                    step_number,
                    agent: agent_name.clone(),
                    provider: base.provider.name().to_owned(),
                    model,
                    is_final_step,
                    response: result.clone(),
                    time: elapsed_ms(started),
                })
                .await?;
            }

            usage = usage.add(&result.usage);
            final_reason = Some(result.finish_reason);

            let wants_tools = result.finish_reason == FinishReason::ToolCalls && !result.tool_calls.is_empty();
            let run = ToolRun { is_final_step, repair: repair_tool_calls };
            let mut tool_results = Vec::new();
            if wants_tools {
                unknown_tool(&step_tools, &result.tool_calls, run)?;
                for call in &result.tool_calls {
                    if let Some(tool) = step_tools.find(&call.name)
                        && let Some(approval) = tool.needs_approval(&crate::tools::Request::for_call(call.arguments.clone(), &call.id))
                    {
                        pending_approvals.push(crate::approvals::PendingApproval {
                            id: call.id.clone(),
                            tool: call.name.clone(),
                            arguments: call.arguments.clone(),
                            reason: approval.reason,
                        });
                        continue;
                    }
                    let tool_result = invoke_tool(&step_tools, call, &id, &agent_name, run).await?;
                    let streamed = event(StreamEventKind::ToolResult {
                        successful: tool_result.successful(),
                        error: tool_result.error().map(str::to_owned),
                        denied: tool_result.denied,
                        preliminary: false,
                        tool_result: tool_result.clone(),
                    });
                    all.push(streamed.clone());
                    yield streamed;
                    tool_results.push(tool_result);
                }
            }

            steps.push(Step {
                text: result.text.clone(),
                tool_calls: result.tool_calls.clone(),
                tool_results: tool_results.clone(),
                finish_reason: result.finish_reason,
                usage: result.usage,
                meta: result.meta.clone(),
                reasoning: result.reasoning.clone(),
                replay_blocks: result.replay_blocks.clone(),
            });
            messages.push(Message::Assistant {
                content: result.text.clone(),
                tool_calls: result.tool_calls.clone(),
                replay_blocks: result.replay_blocks.clone(),
                replay_blocks_provider: Some(base.provider.driver().to_owned()),
            });
            if !pending_approvals.is_empty() {
                let request = event(StreamEventKind::ToolApprovalRequest {
                    approvals: pending_approvals.iter().map(crate::approvals::PendingApproval::to_json).collect(),
                });
                all.push(request.clone());
                yield request;
                break;
            }
            if tool_results.is_empty() && result.finish_reason != FinishReason::Continue {
                break;
            }
            if !tool_results.is_empty() {
                messages.push(Message::ToolResult { tool_results });
            }
        }

        let end = event(StreamEventKind::StreamEnd {
            reason: final_reason.unwrap_or(FinishReason::Stop).as_str().to_owned(),
            usage,
            steps,
        });
        all.push(end.clone());
        yield end;

        let response = StreamedAgentResponse::from_events(id.clone(), all, stream_meta);
        let (approvals, resolved) = (pending_approvals.clone(), approval_results.clone());
        remember_streamed(response.clone(), false, None, pending_approvals, approval_results).await?;
        events::dispatch(crate::events::AgentStreamed { invocation_id: id.clone(), prompt: prompt.clone(), response }).await?;
        let conversation_id = approval_state.as_ref().and_then(crate::conversations::ConversationState::current);
        let conversation_user = approval_state.as_ref().and_then(crate::conversations::ConversationState::participant);
        if !approvals.is_empty() {
            events::dispatch(crate::events::ToolApprovalRequested {
                invocation_id: id.clone(),
                agent: prompt.agent.clone(),
                pending_approvals: approvals,
                conversation_id: conversation_id.clone(),
                conversation_user: conversation_user.clone(),
            })
            .await?;
        }
        if approval_resuming {
            events::dispatch(crate::events::ToolApprovalResolved {
                invocation_id: id.clone(),
                agent: prompt.agent.clone(),
                tool_results: resolved,
                conversation_id,
                conversation_user,
            })
            .await?;
        }
    };

    // `recordAgentFailure()`: a failoverable error isn't the end while another provider is left
    // and nothing of this stream reached the reader.
    let events = async_stream::stream! {
        let mut events = std::pin::pin!(events);
        let mut yielded = false;
        while let Some(item) = futures_util::StreamExt::next(&mut events).await {
            let item: laravel::Result<StreamEvent> = item;
            if let Err(error) = &item {
                let will_retry = !final_attempt
                    && !yielded
                    && error.downcast_ref::<crate::error::AiError>().is_some_and(crate::error::AiError::is_failoverable);
                if !will_retry
                    && let Err(error) = events::dispatch(crate::events::AgentFailed {
                        invocation_id: failed_id.clone(),
                        prompt: failed_prompt.clone(),
                        error: error.to_string(),
                    })
                    .await
                {
                    yield Err(error);
                    return;
                }
            } else {
                yielded = true;
            }
            yield item;
        }
    };

    Ok(finish(StreamableAgentResponse::new(invocation_id, events, meta)))
}

tokio::task_local! {
    /// The invocation and tool invocation a tool runs in: `ParentInvocation::$current`.
    static PARENT_INVOCATION: (Option<String>, Option<String>);
}

/// `ParentInvocation::current()`: who prompted the agent being prompted now, from inside a tool.
fn parent_invocation() -> (Option<String>, Option<String>) {
    PARENT_INVOCATION.try_with(Clone::clone).unwrap_or_default()
}

/// How a tool call resolves at this point of the run: `resolvedToolResult()`.
#[derive(Clone, Copy)]
struct ToolRun {
    is_final_step: bool,
    repair: bool,
}

/// `resolveToolCalls()`'s refusal: a call to a tool the agent doesn't have ends the run, unless
/// it's the last step or the agent repairs tool calls.
fn unknown_tool(tools: &Tools, calls: &[crate::data::ToolCall], run: ToolRun) -> laravel::Result<()> {
    if run.is_final_step || run.repair {
        return Ok(());
    }
    match calls.iter().find(|call| tools.find(&call.name).is_none()) {
        Some(call) => Err(crate::error::AiError::NoSuchTool(call.name.clone()).into()),
        None => Ok(()),
    }
}

/// Runs a tool the model called: `resolvedToolResult()`. An unknown tool (when repairing) and
/// any call on the last step become failed results; a failing handler becomes "The tool call
/// failed: …", reported and dispatched as [`ToolFailed`](crate::events::ToolFailed).
async fn invoke_tool(
    tools: &Tools,
    call: &crate::data::ToolCall,
    invocation_id: &str,
    agent: &str,
    run: ToolRun,
) -> laravel::Result<ToolResult> {
    let mut result = ToolResult {
        id: call.id.clone(),
        name: call.name.clone(),
        arguments: call.arguments.clone(),
        result: Value::Null,
        result_id: call.result_id.clone(),
        denied: false,
        failed: false,
    };

    let tool = tools.find(&call.name);
    if tool.is_none() && run.repair {
        let names = tools.names();
        let names = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        result.result = Value::String(format!(
            "Tool '{}' does not exist. Available tools: {names}.",
            call.name
        ));
        result.failed = true;
        return Ok(result);
    }
    if run.is_final_step {
        result.result =
            Value::String("The agent reached its maximum number of steps without running this tool call.".into());
        result.failed = true;
        return Ok(result);
    }
    let Some(tool) = tool else {
        return Err(crate::error::AiError::NoSuchTool(call.name.clone()).into());
    };

    match execute_tool(&tool, call, invocation_id, agent).await? {
        Ok(text) => result.result = Value::String(text),
        Err(error) => {
            result.result = Value::String(format!("The tool call failed: {error}"));
            result.failed = true;
            laravel::report(error);
        }
    }
    Ok(result)
}

/// `executeTool()`: runs the handler between [`InvokingTool`] and [`ToolInvoked`], or
/// [`ToolFailed`](crate::events::ToolFailed) when it fails. Invalid input goes back to the model
/// as the result, so it can correct the arguments.
async fn execute_tool(
    tool: &std::sync::Arc<dyn crate::tools::DynTool>,
    call: &crate::data::ToolCall,
    invocation_id: &str,
    agent: &str,
) -> laravel::Result<Result<String, laravel::Error>> {
    let (arguments, name) = (&call.arguments, &call.name);
    let tool_invocation_id = laravel::str::uuid7().to_string();
    events::dispatch(InvokingTool {
        invocation_id: invocation_id.to_owned(),
        tool_invocation_id: tool_invocation_id.clone(),
        agent: agent.to_owned(),
        tool: name.to_owned(),
        arguments: arguments.clone(),
    })
    .await?;

    let started = Instant::now();
    // Any agent prompted while this tool runs is a child of this tool call: `ParentInvocation::within()`.
    let parent = (Some(invocation_id.to_owned()), Some(tool_invocation_id.clone()));
    let handled = PARENT_INVOCATION
        .scope(parent, tool.handle(Request::for_call(arguments.clone(), &call.id)))
        .await;
    let text = match handled {
        Ok(text) => text,
        Err(error) => match error.downcast_ref::<laravel::validation::InvalidInput>() {
            Some(invalid) => {
                let messages: Vec<&str> = invalid.errors().values().flatten().map(String::as_str).collect();
                if messages.is_empty() {
                    error.to_string()
                } else {
                    messages.join(" ")
                }
            }
            None => {
                events::dispatch(crate::events::ToolFailed {
                    invocation_id: invocation_id.to_owned(),
                    tool_invocation_id,
                    agent: agent.to_owned(),
                    tool: name.to_owned(),
                    arguments: arguments.clone(),
                    error: error.to_string(),
                    time: started.elapsed().as_secs_f64() * 1000.0,
                })
                .await?;
                return Ok(Err(error));
            }
        },
    };

    events::dispatch(ToolInvoked {
        invocation_id: invocation_id.to_owned(),
        tool_invocation_id,
        agent: agent.to_owned(),
        tool: name.to_owned(),
        arguments: arguments.clone(),
        result: Value::String(text.clone()),
        time: started.elapsed().as_secs_f64() * 1000.0,
    })
    .await?;
    Ok(Ok(text))
}

/// The fake's answer, when the agent is faked: `FakeTextGateway`.
fn fake_response<A: Agent>(
    prompt: &AgentPrompt,
    schema: Option<&Properties>,
    invocation_id: &str,
) -> Option<AgentResponse> {
    laravel::context::Context::current()?;
    let state = testing::state();
    let answer = state.with(|state| {
        let responses = state.agents.get_mut(&TypeId::of::<A>())?;
        let answer = match responses {
            Responses::List(list, index) => {
                let answer = list.get(*index).cloned();
                *index += 1;
                answer
            }
            Responses::Closure(respond) => Some(respond(prompt)),
        };
        state.prompts.entry(TypeId::of::<A>()).or_default().push(prompt.clone());
        Some(answer)
    })?;

    let answer = answer.unwrap_or_else(|| match schema {
        None => FakeResponse::Text(format!("Fake response for prompt: {}", prompt.prompt.words(10))),
        Some(properties) => {
            let schema = crate::schema::ObjectSchema::new(properties.clone()).to_schema();
            match fake_data(&schema) {
                Value::Object(map) => FakeResponse::Structured(map),
                _ => FakeResponse::Structured(serde_json::Map::new()),
            }
        }
    });

    let (text, structured) = match answer {
        FakeResponse::Text(text) => (text, None),
        FakeResponse::Structured(map) => (Value::Object(map.clone()).to_string(), Some(map)),
    };
    let meta = Meta::new(&prompt.provider, &prompt.model);
    Some(AgentResponse {
        invocation_id: invocation_id.to_owned(),
        text: text.clone(),
        usage: TextUsage::default(),
        meta: meta.clone(),
        steps: vec![Step {
            text,
            meta,
            ..Step::default()
        }],
        structured: structured.or_else(|| schema.map(|_| serde_json::Map::new())),
        conversation_id: None,
        pending_approvals: Vec::new(),
        approval_results: Vec::new(),
    })
}

/// The fake [`Agent::fake`] returns, with PHP's assertions.
pub struct AgentFake<A: Agent>(std::marker::PhantomData<fn() -> A>);

impl<A: Agent> AgentFake<A> {
    fn prompts(&self) -> Vec<AgentPrompt> {
        testing::state().with(|state| state.prompts.get(&TypeId::of::<A>()).cloned().unwrap_or_default())
    }

    /// Asserts the agent got a prompt matching `matches`: `assertPrompted`.
    ///
    /// # Panics
    ///
    /// Panics when it didn't.
    #[track_caller]
    pub fn assert_prompted(&self, matches: impl Fn(&AgentPrompt) -> bool) {
        assert!(
            self.prompts().iter().any(matches),
            "An expected prompt was not received."
        );
    }

    /// Asserts the agent got a prompt containing `text`: `assertPrompted('text')`.
    ///
    /// # Panics
    ///
    /// Panics when it didn't.
    #[track_caller]
    pub fn assert_prompted_with(&self, text: &str) {
        self.assert_prompted(|prompt| prompt.contains(text));
    }

    /// Asserts the agent got `times` prompts: `assertPromptedTimes`.
    ///
    /// # Panics
    ///
    /// Panics when it got another number.
    #[track_caller]
    pub fn assert_prompted_times(&self, times: usize) {
        let count = self.prompts().len();
        let plural = |count: usize| if count == 1 { "prompt" } else { "prompts" };
        assert_eq!(
            times,
            count,
            "Received {count} {} instead of {times} {}.",
            plural(count),
            plural(times)
        );
    }

    /// Asserts the agent got no prompt matching `matches`: `assertNotPrompted`.
    ///
    /// # Panics
    ///
    /// Panics when it did.
    #[track_caller]
    pub fn assert_not_prompted(&self, matches: impl Fn(&AgentPrompt) -> bool) {
        assert!(
            !self.prompts().iter().any(matches),
            "An unexpected prompt was received."
        );
    }

    /// Asserts the agent got no prompts: `assertNeverPrompted`.
    ///
    /// # Panics
    ///
    /// Panics when it got one.
    #[track_caller]
    pub fn assert_never_prompted(&self) {
        assert!(self.prompts().is_empty(), "An unexpected prompt was received.");
    }

    fn queued(&self) -> Vec<crate::broadcasting::QueuedAgentPrompt> {
        testing::state().with(|state| state.queued.get(&TypeId::of::<A>()).cloned().unwrap_or_default())
    }

    /// Asserts a queued prompt matched: `assertQueued(fn ($prompt) => ...)`.
    ///
    /// # Panics
    ///
    /// Panics when none matched.
    #[track_caller]
    pub fn assert_queued(&self, matches: impl Fn(&crate::broadcasting::QueuedAgentPrompt) -> bool) {
        assert!(
            self.queued().iter().any(matches),
            "An expected queued prompt was not received."
        );
    }

    /// Asserts a queued prompt contained `text`: `assertQueued('...')`.
    ///
    /// # Panics
    ///
    /// Panics when none did.
    #[track_caller]
    pub fn assert_queued_with(&self, text: &str) {
        self.assert_queued(|prompt| prompt.contains(text));
    }

    /// Asserts no queued prompt matched: `assertNotQueued`.
    ///
    /// # Panics
    ///
    /// Panics when one did.
    #[track_caller]
    pub fn assert_not_queued(&self, matches: impl Fn(&crate::broadcasting::QueuedAgentPrompt) -> bool) {
        assert!(
            !self.queued().iter().any(matches),
            "An unexpected queued prompt was received."
        );
    }

    /// Asserts nothing was queued: `assertNeverQueued`.
    ///
    /// # Panics
    ///
    /// Panics when something was.
    #[track_caller]
    pub fn assert_never_queued(&self) {
        assert!(self.queued().is_empty(), "An unexpected queued prompt was received.");
    }
}

impl<A: Agent> Drop for AgentFake<A> {
    fn drop(&mut self) {
        if laravel::context::Context::current().is_some() {
            testing::state().with(|state| {
                state.agents.remove(&TypeId::of::<A>());
            });
        }
    }
}

/// An agent made on the spot: `AnonymousAgent`, which PHP's `agent()` helper returns.
///
/// ```ignore
/// let response = laravel_ai::agent("You are an expert at software development.")
///     .prompt("Tell me about Laravel")
///     .await?;
/// ```
#[derive(Clone, Default)]
pub struct AnonymousAgent {
    instructions: String,
    messages: Vec<Message>,
    tools: Tools,
    schema: Option<std::sync::Arc<AnonymousSchema>>,
}

type AnonymousSchema = dyn Fn(&JsonSchema) -> Properties + Send + Sync;

impl AnonymousAgent {
    /// The conversation so far: `agent(messages: ...)`.
    #[must_use]
    pub fn messages(mut self, messages: Vec<Message>) -> Self {
        self.messages = messages;
        self
    }

    /// The tools: `agent(tools: ...)`.
    #[must_use]
    pub fn tools(mut self, tools: Tools) -> Self {
        self.tools = tools;
        self
    }

    /// The structured output: `agent(schema: ...)`, PHP's `StructuredAnonymousAgent`.
    #[must_use]
    pub fn schema(mut self, schema: impl Fn(&JsonSchema) -> Properties + Send + Sync + 'static) -> Self {
        self.schema = Some(std::sync::Arc::new(schema));
        self
    }
}

impl Agent for AnonymousAgent {
    fn instructions(&self) -> String {
        self.instructions.clone()
    }

    fn messages(&self) -> Vec<Message> {
        self.messages.clone()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.extend(&self.tools);
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        self.schema.as_ref().map(|properties| properties(schema))
    }
}

/// An agent with these instructions: PHP's `agent()` helper.
#[must_use]
pub fn agent(instructions: impl Into<String>) -> AnonymousAgent {
    AnonymousAgent {
        instructions: instructions.into(),
        ..AnonymousAgent::default()
    }
}

/// The short name of an agent type, as PHP's class base name.
#[must_use]
pub fn agent_name<A: Agent>() -> &'static str {
    short_type_name(type_name::<A>())
}
