//! Broadcasting a stream's events and queued prompts: `broadcast()`, `broadcastNow()`,
//! `broadcastOnQueue()` and `queue()`, with the `InvokeAgent` and `BroadcastAgent` jobs.

use laravel::broadcast::{Broadcast, Channel};
use laravel::event::Event;
use serde_json::Value;

use crate::stream::{StreamEvent, StreamEventKind};

/// A stream event published to channels: `StreamEvent::broadcast()`, named by its type, such as
/// `text_delta`, with the event's `toArray()` as its payload.
#[derive(Debug, Clone, Event)]
#[event(broadcast)]
pub struct BroadcastStreamEvent {
    #[event(skip)]
    channels: Vec<Channel>,
    #[event(skip)]
    name: String,
    #[event(skip)]
    payload: Value,
}

impl Broadcast for BroadcastStreamEvent {
    fn broadcast_on(&self) -> laravel::Result<Vec<Channel>> {
        Ok(self.channels.clone())
    }

    fn broadcast_as(&self) -> &str {
        &self.name
    }

    fn broadcast_with(&self) -> laravel::Result<Value> {
        Ok(self.payload.clone())
    }
}

/// Publishes a stream event to channels.
///
/// # Errors
///
/// Fails when the broadcast fails.
pub(crate) async fn broadcast(event: &StreamEvent, channels: &[Channel]) -> laravel::Result<()> {
    crate::events::dispatch(BroadcastStreamEvent {
        channels: channels.to_vec(),
        name: event.event_type(),
        payload: event.to_json(),
    })
    .await
}

/// The kind names `WithoutBroadcasting` excludes: the event classes' short names, such as
/// `TextDelta`.
pub(crate) fn excluded(excluded: &[&str], event: &StreamEvent) -> bool {
    let name = match &event.kind {
        StreamEventKind::StreamStart { .. } => "StreamStart",
        StreamEventKind::TextStart { .. } => "TextStart",
        StreamEventKind::TextDelta { .. } => "TextDelta",
        StreamEventKind::TextEnd { .. } => "TextEnd",
        StreamEventKind::ReasoningStart { .. } => "ReasoningStart",
        StreamEventKind::ReasoningDelta { .. } => "ReasoningDelta",
        StreamEventKind::ReasoningEnd { .. } => "ReasoningEnd",
        StreamEventKind::ToolInputStart { .. } => "ToolInputStart",
        StreamEventKind::ToolInputDelta { .. } => "ToolInputDelta",
        StreamEventKind::ToolInputError { .. } => "ToolInputError",
        StreamEventKind::ToolCall { .. } => "ToolCall",
        StreamEventKind::ToolResult { .. } => "ToolResult",
        StreamEventKind::Citation { .. } => "Citation",
        StreamEventKind::ProviderTool { .. } => "ProviderToolEvent",
        StreamEventKind::Error { .. } => "Error",
        StreamEventKind::ToolApprovalRequest { .. } => "ToolApprovalRequest",
        StreamEventKind::StreamEnd { .. } => "StreamEnd",
    };
    excluded.contains(&name)
}

/// A prompt sent to the queue: `QueuedAgentPrompt`.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct QueuedAgentPrompt {
    /// The prompt.
    pub prompt: String,
    /// The provider, when given.
    pub provider: Option<String>,
    /// The model, when given.
    pub model: Option<String>,
}

impl QueuedAgentPrompt {
    /// Whether the prompt contains `text`: `contains()`.
    pub fn contains(&self, text: &str) -> bool {
        self.prompt.contains(text)
    }
}

/// A channel as the job stores it.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct StoredChannel {
    kind: String,
    name: String,
}

impl StoredChannel {
    pub(crate) fn of(channel: &Channel) -> Self {
        let kind = match channel.kind() {
            laravel::broadcast::ChannelKind::Public => "public",
            laravel::broadcast::ChannelKind::Private => "private",
            _ => "presence",
        };
        Self {
            kind: kind.to_owned(),
            name: channel.name().to_owned(),
        }
    }

    pub(crate) fn channel(&self) -> laravel::Result<Channel> {
        match self.kind.as_str() {
            "public" => Channel::public(&self.name),
            "private" => Channel::private(&self.name),
            _ => Channel::presence(&self.name),
        }
    }
}

/// How a registered agent runs a queued prompt.
#[doc(hidden)]
pub type QueuedRun =
    fn(
        Value,
        QueuedAgentPrompt,
        Option<Vec<Channel>>,
    ) -> futures_util::future::BoxFuture<'static, laravel::Result<Box<dyn std::any::Any + Send + Sync>>>;

/// An agent type that may be queued, registered with [`queueable!`](crate::queueable).
#[doc(hidden)]
pub struct QueueableAgent {
    pub name: &'static str,
    pub run: QueuedRun,
}

inventory::collect!(QueueableAgent);

/// Runs a queued prompt: `InvokeAgent`, or with channels `BroadcastAgent`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, laravel::queue::Queueable)]
pub struct InvokeAgent {
    agent: String,
    callbacks: crate::queued::Callbacks,
    payload: Value,
    prompt: QueuedAgentPrompt,
    channels: Option<Vec<StoredChannel>>,
}

#[laravel::queue::job(name = "laravel-ai.invoke-agent")]
impl InvokeAgent {
    async fn handle(self) -> laravel::Result<()> {
        let registration = inventory::iter::<QueueableAgent>
            .into_iter()
            .find(|registration| registration.name == self.agent)
            .ok_or_else(|| {
                crate::error::AiError::Unsupported(format!(
                    "The agent [{}] isn't queueable: declare it with `laravel_ai::queueable!`.",
                    self.agent
                ))
            })?;
        let channels = match self.channels {
            Some(channels) => Some(
                channels
                    .iter()
                    .map(StoredChannel::channel)
                    .collect::<laravel::Result<Vec<_>>>()?,
            ),
            None => None,
        };
        let response = (registration.run)(self.payload, self.prompt, channels).await?;
        self.callbacks.then(&*response).await
    }

    async fn failed(self, error: &laravel::Error) -> laravel::Result<()> {
        self.callbacks.catch(error).await
    }
}

/// Dispatches the job for a serialized agent.
pub(crate) async fn dispatch(
    agent: &'static str,
    payload: Value,
    prompt: QueuedAgentPrompt,
    channels: Option<&[Channel]>,
    callbacks: crate::queued::Callbacks,
) -> laravel::Result<()> {
    InvokeAgent {
        agent: agent.to_owned(),
        callbacks,
        payload,
        prompt,
        channels: channels.map(|channels| channels.iter().map(StoredChannel::of).collect()),
    }
    .dispatch()
    .await?;
    Ok(())
}
