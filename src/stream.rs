//! Streaming: `Laravel\Ai\Streaming\Events`, `StreamableAgentResponse` and
//! `StreamedAgentResponse`.

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};

use futures_util::stream::{BoxStream, Stream, StreamExt};
use laravel::http::sse::{Event, EventStream};
use serde_json::{Map, Value, json};

use crate::data::{Meta, Step, TextUsage, ToolCall, ToolResult, UrlCitation};

/// A lowercase UUIDv7: `generateEventId()`.
pub(crate) fn event_id() -> String {
    laravel::str::uuid7().to_string().to_lowercase()
}

/// The current Unix time in seconds: PHP's `time()`.
pub(crate) fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// What happened in a stream: the classes of `Laravel\Ai\Streaming\Events`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum StreamEventKind {
    /// `StreamStart`: the provider began answering.
    StreamStart {
        /// The provider's name.
        provider: String,
        /// The model.
        model: String,
        /// Provider metadata.
        metadata: Option<Value>,
    },
    /// `TextStart`: a text part began.
    TextStart {
        /// The text part's ID.
        message_id: String,
    },
    /// `TextDelta`: more text.
    TextDelta {
        /// The text part's ID.
        message_id: String,
        /// The text.
        delta: String,
    },
    /// `TextEnd`: a text part ended.
    TextEnd {
        /// The text part's ID.
        message_id: String,
    },
    /// `ReasoningStart`: reasoning began.
    ReasoningStart {
        /// The reasoning's ID.
        reasoning_id: String,
    },
    /// `ReasoningDelta`: more reasoning.
    ReasoningDelta {
        /// The reasoning's ID.
        reasoning_id: String,
        /// The reasoning text.
        delta: String,
        /// The provider's reasoning summary.
        summary: Option<Value>,
    },
    /// `ReasoningEnd`: reasoning ended.
    ReasoningEnd {
        /// The reasoning's ID.
        reasoning_id: String,
        /// The provider's reasoning summary.
        summary: Option<Value>,
    },
    /// `ToolInputStart`: the model began writing a tool call's input.
    ToolInputStart {
        /// The tool call's ID.
        tool_id: String,
        /// The tool's name.
        tool_name: String,
    },
    /// `ToolInputDelta`: more of a tool call's input.
    ToolInputDelta {
        /// The tool call's ID.
        tool_id: String,
        /// The input text.
        delta: String,
    },
    /// `ToolInputError`: a tool call whose input never completed.
    ToolInputError {
        /// The tool call's ID.
        tool_id: String,
        /// The tool's name.
        tool_name: String,
        /// The input so far.
        input: String,
        /// Why the call wasn't executed.
        error: String,
    },
    /// `ToolCall`: the model called a tool.
    ToolCall {
        /// The call.
        tool_call: ToolCall,
    },
    /// `ToolResult`: a tool's result.
    ToolResult {
        /// The result.
        tool_result: ToolResult,
        /// Whether the tool succeeded.
        successful: bool,
        /// The error, when it failed.
        error: Option<String>,
        /// Whether the call was denied.
        denied: bool,
        /// Whether this is a still running tool's output so far.
        preliminary: bool,
    },
    /// `Citation`: a source the answer cites.
    Citation {
        /// The text part's ID.
        message_id: String,
        /// The source.
        citation: UrlCitation,
    },
    /// `ProviderToolEvent`: a provider tool's progress, such as a web search.
    ProviderTool {
        /// The provider's item ID.
        item_id: String,
        /// The tool type, such as `web_search_call`.
        tool_type: String,
        /// The provider's data.
        data: Value,
        /// The status, such as `completed`.
        status: String,
        /// The provider's name.
        provider: String,
    },
    /// `Error`: the provider reported an error in the stream.
    Error {
        /// The error code, which is the event's type.
        code: String,
        /// The message.
        message: String,
        /// Whether the stream can go on.
        recoverable: bool,
        /// Provider metadata.
        metadata: Option<Value>,
        /// The usage so far.
        usage: Option<TextUsage>,
    },
    /// `ToolApprovalRequest`: tool calls wait for the user's approval.
    ToolApprovalRequest {
        /// The pending approvals.
        approvals: Vec<Value>,
    },
    /// `StreamEnd`: the stream ended.
    StreamEnd {
        /// The finish reason, such as `stop`.
        reason: String,
        /// The usage of the whole stream.
        usage: TextUsage,
        /// The steps.
        steps: Vec<Step>,
    },
}

/// One event of a stream: `StreamEvent`, with its ID, invocation and timestamp.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamEvent {
    /// The event's ID.
    pub id: String,
    /// The agent invocation it belongs to.
    pub invocation_id: Option<String>,
    /// The Unix timestamp.
    pub timestamp: i64,
    /// What happened.
    pub kind: StreamEventKind,
}

impl StreamEvent {
    /// An event of this kind, now.
    pub fn new(kind: StreamEventKind) -> Self {
        Self {
            id: event_id(),
            invocation_id: None,
            timestamp: now(),
            kind,
        }
    }

    /// The event for this invocation: `withInvocationId()`.
    #[must_use]
    pub fn with_invocation_id(mut self, id: impl Into<String>) -> Self {
        self.invocation_id = Some(id.into());
        self
    }

    /// The event's type, such as `text_delta`: `type()`.
    pub fn event_type(&self) -> String {
        match &self.kind {
            StreamEventKind::StreamStart { .. } => "stream_start".into(),
            StreamEventKind::TextStart { .. } => "text_start".into(),
            StreamEventKind::TextDelta { .. } => "text_delta".into(),
            StreamEventKind::TextEnd { .. } => "text_end".into(),
            StreamEventKind::ReasoningStart { .. } => "reasoning_start".into(),
            StreamEventKind::ReasoningDelta { .. } => "reasoning_delta".into(),
            StreamEventKind::ReasoningEnd { .. } => "reasoning_end".into(),
            StreamEventKind::ToolInputStart { .. } => "tool_input_start".into(),
            StreamEventKind::ToolInputDelta { .. } => "tool_input_delta".into(),
            StreamEventKind::ToolInputError { .. } => "tool_input_error".into(),
            StreamEventKind::ToolCall { .. } => "tool_call".into(),
            StreamEventKind::ToolResult { .. } => "tool_result".into(),
            StreamEventKind::Citation { .. } => "citation".into(),
            StreamEventKind::ProviderTool { tool_type, .. } => tool_type.clone(),
            StreamEventKind::Error { code, .. } => code.clone(),
            StreamEventKind::ToolApprovalRequest { .. } => "tool_approval_request".into(),
            StreamEventKind::StreamEnd { .. } => "stream_end".into(),
        }
    }

    /// The event as PHP's `toArray()` builds it.
    pub fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("id".into(), json!(self.id));
        map.insert("invocation_id".into(), json!(self.invocation_id));
        let kind = self.event_type();
        let fields: Vec<(&str, Value)> = match &self.kind {
            StreamEventKind::StreamStart {
                provider,
                model,
                metadata,
            } => vec![
                ("type", json!(kind)),
                ("provider", json!(provider)),
                ("model", json!(model)),
                ("timestamp", json!(self.timestamp)),
                ("metadata", json!(metadata)),
            ],
            StreamEventKind::TextStart { message_id } | StreamEventKind::TextEnd { message_id } => vec![
                ("type", json!(kind)),
                ("message_id", json!(message_id)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::TextDelta { message_id, delta } => vec![
                ("type", json!(kind)),
                ("message_id", json!(message_id)),
                ("delta", json!(delta)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ReasoningStart { reasoning_id } => vec![
                ("type", json!(kind)),
                ("reasoning_id", json!(reasoning_id)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ReasoningDelta {
                reasoning_id,
                delta,
                summary,
            } => vec![
                ("type", json!(kind)),
                ("reasoning_id", json!(reasoning_id)),
                ("delta", json!(delta)),
                ("timestamp", json!(self.timestamp)),
                ("summary", json!(summary)),
            ],
            StreamEventKind::ReasoningEnd { reasoning_id, summary } => vec![
                ("type", json!(kind)),
                ("reasoning_id", json!(reasoning_id)),
                ("timestamp", json!(self.timestamp)),
                ("summary", json!(summary)),
            ],
            StreamEventKind::ToolInputStart { tool_id, tool_name } => vec![
                ("type", json!(kind)),
                ("tool_id", json!(tool_id)),
                ("tool_name", json!(tool_name)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ToolInputDelta { tool_id, delta } => vec![
                ("type", json!(kind)),
                ("tool_id", json!(tool_id)),
                ("delta", json!(delta)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ToolInputError {
                tool_id,
                tool_name,
                input,
                error,
            } => vec![
                ("type", json!(kind)),
                ("tool_id", json!(tool_id)),
                ("tool_name", json!(tool_name)),
                ("input", json!(input)),
                ("error", json!(error)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ToolCall { tool_call } => vec![
                ("type", json!(kind)),
                ("tool_id", json!(tool_call.id)),
                ("tool_name", json!(tool_call.name)),
                ("arguments", Value::Object(tool_call.arguments.clone())),
                ("reasoning_id", json!(tool_call.reasoning_id)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ToolResult {
                tool_result,
                successful,
                error,
                denied,
                preliminary,
            } => {
                let mut fields = vec![
                    ("type", json!(kind)),
                    ("tool_id", json!(tool_result.id)),
                    ("tool_name", json!(tool_result.name)),
                    ("result", tool_result.result.clone()),
                    ("successful", json!(successful)),
                    ("error", json!(error)),
                    ("denied", json!(denied)),
                ];
                if *preliminary {
                    fields.push(("preliminary", json!(true)));
                }
                fields.push(("timestamp", json!(self.timestamp)));
                fields
            }
            StreamEventKind::Citation { message_id, citation } => vec![
                ("type", json!(kind)),
                ("message_id", json!(message_id)),
                ("citation", json!({ "title": citation.title, "url": citation.url })),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::ProviderTool {
                item_id,
                data,
                status,
                provider,
                ..
            } => vec![
                ("item_id", json!(item_id)),
                ("type", json!(kind)),
                ("data", data.clone()),
                ("status", json!(status)),
                ("timestamp", json!(self.timestamp)),
                ("provider", json!(provider)),
            ],
            StreamEventKind::Error {
                message,
                recoverable,
                metadata,
                usage,
                ..
            } => vec![
                ("type", json!(kind)),
                ("message", json!(message)),
                ("recoverable", json!(recoverable)),
                ("timestamp", json!(self.timestamp)),
                ("metadata", json!(metadata)),
                ("usage", json!(usage)),
            ],
            StreamEventKind::ToolApprovalRequest { approvals } => vec![
                ("type", json!(kind)),
                ("approvals", json!(approvals)),
                ("timestamp", json!(self.timestamp)),
            ],
            StreamEventKind::StreamEnd { reason, usage, .. } => vec![
                ("type", json!(kind)),
                ("reason", json!(reason)),
                ("usage", json!(usage)),
                ("timestamp", json!(self.timestamp)),
            ],
        };
        for (key, value) in fields {
            map.insert(key.into(), value);
        }
        Value::Object(map)
    }
}

impl fmt::Display for StreamEvent {
    /// The event as JSON: `__toString()`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.to_json())
    }
}

/// The text of a stream's steps: `TextDelta::combine()`. Each step's deltas join, and steps join
/// with a blank line; a step starts at a `StreamStart` after a tool result.
pub fn combine_text(events: &[StreamEvent]) -> String {
    let mut steps: Vec<String> = vec![String::new()];
    let mut saw_tool_result = false;
    for event in events {
        match &event.kind {
            StreamEventKind::StreamStart { .. } if saw_tool_result => {
                steps.push(String::new());
                saw_tool_result = false;
            }
            StreamEventKind::ToolResult { .. } => saw_tool_result = true,
            StreamEventKind::TextDelta { delta, .. } => steps.last_mut().expect("a step").push_str(delta),
            _ => {}
        }
    }
    steps
        .into_iter()
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// The reasoning of a stream: `ReasoningDelta::combine()`.
pub fn combine_reasoning(events: &[StreamEvent]) -> String {
    events
        .iter()
        .filter_map(|event| match &event.kind {
            StreamEventKind::ReasoningDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect()
}

/// The usage of a stream: `StreamEnd::combineUsage()`, the sum of its `StreamEnd` usages.
pub fn combine_usage(events: &[StreamEvent]) -> TextUsage {
    events
        .iter()
        .fold(TextUsage::default(), |usage, event| match &event.kind {
            StreamEventKind::StreamEnd { usage: end, .. } => usage.add(end),
            _ => usage,
        })
}

/// The citations of a stream, without duplicate URLs: `Citation::combine()`.
pub fn combine_citations(events: &[StreamEvent]) -> Vec<UrlCitation> {
    let mut citations: Vec<UrlCitation> = Vec::new();
    for event in events {
        if let StreamEventKind::Citation { citation, .. } = &event.kind
            && !citations.iter().any(|existing| existing.url == citation.url)
        {
            citations.push(citation.clone());
        }
    }
    citations
}

/// A drained stream: `StreamedAgentResponse`.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamedAgentResponse {
    /// The invocation's ID.
    pub invocation_id: String,
    /// Every event.
    pub events: Vec<StreamEvent>,
    /// The text.
    pub text: String,
    /// The reasoning.
    pub reasoning: String,
    /// The usage.
    pub usage: TextUsage,
    /// The provider, model and citations.
    pub meta: Meta,
    /// The steps.
    pub steps: Vec<Step>,
    /// The tool calls waiting for approval, from a `tool_approval_request` event.
    pub pending_approvals: Vec<Value>,
    /// The conversation, for a remembering agent.
    pub conversation_id: Option<String>,
}

impl StreamedAgentResponse {
    pub(crate) fn from_events(invocation_id: String, events: Vec<StreamEvent>, mut meta: Meta) -> Self {
        if let Some(StreamEventKind::StreamStart { model, provider, .. }) = events
            .iter()
            .rev()
            .map(|event| &event.kind)
            .find(|kind| matches!(kind, StreamEventKind::StreamStart { .. }))
        {
            meta.model = Some(model.clone());
            if meta.provider.is_none() {
                meta.provider = Some(provider.clone());
            }
        }
        meta.citations = combine_citations(&events);
        let steps = events
            .iter()
            .rev()
            .find_map(|event| match &event.kind {
                StreamEventKind::StreamEnd { steps, .. } => Some(steps.clone()),
                _ => None,
            })
            .unwrap_or_default();
        let pending_approvals = events
            .iter()
            .rev()
            .find_map(|event| match &event.kind {
                StreamEventKind::ToolApprovalRequest { approvals } => Some(approvals.clone()),
                _ => None,
            })
            .unwrap_or_default();
        Self {
            invocation_id,
            text: combine_text(&events),
            reasoning: combine_reasoning(&events),
            usage: combine_usage(&events),
            meta,
            steps,
            pending_approvals,
            conversation_id: None,
            events,
        }
    }

    /// Whether tool calls wait for approval: `hasPendingApprovals()`.
    pub fn has_pending_approvals(&self) -> bool {
        !self.pending_approvals.is_empty()
    }
}

type Then = Box<dyn FnOnce(&StreamedAgentResponse) + Send>;

/// How a streamed response is sent to the browser: `StreamProtocol`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamProtocol {
    /// Each event as `data: {json}`, then `data: [DONE]`.
    #[default]
    ServerSentEvents,
    /// The Vercel AI SDK's data stream protocol: `usingVercelDataProtocol()`.
    VercelData {
        /// The message ID, or a new one.
        message_id: Option<String>,
    },
    /// The Agent User Interaction protocol: `usingAgentUserInteractionProtocol()`.
    AgentUserInteraction {
        /// The thread, or the conversation, or a new ULID.
        thread_id: Option<String>,
        /// The run, or the invocation's ID.
        run_id: Option<String>,
    },
}

/// A prompt's answer as it's generated: `StreamableAgentResponse`. Iterate it as a `Stream` of
/// events, `collect()` it, or return it from a route as server-sent events.
pub struct StreamableAgentResponse {
    /// The invocation's ID.
    pub invocation_id: String,
    events: BoxStream<'static, laravel::Result<StreamEvent>>,
    seen: Vec<StreamEvent>,
    meta: Meta,
    then: Vec<Then>,
    protocol: StreamProtocol,
    finished: Option<StreamedAgentResponse>,
    conversation_id: Option<String>,
}

impl fmt::Debug for StreamableAgentResponse {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StreamableAgentResponse")
            .field("invocation_id", &self.invocation_id)
            .finish_non_exhaustive()
    }
}

impl StreamableAgentResponse {
    pub(crate) fn new(
        invocation_id: String,
        events: impl Stream<Item = laravel::Result<StreamEvent>> + Send + 'static,
        meta: Meta,
    ) -> Self {
        Self {
            invocation_id,
            events: events.boxed(),
            seen: Vec::new(),
            meta,
            then: Vec::new(),
            protocol: StreamProtocol::default(),
            finished: None,
            conversation_id: None,
        }
    }

    /// Runs after the stream drains, with the whole response: `then()`.
    #[must_use]
    pub fn then(mut self, callback: impl FnOnce(&StreamedAgentResponse) + Send + 'static) -> Self {
        self.then.push(Box::new(callback));
        self
    }

    /// The conversation the response belongs to: `withinConversation()`.
    #[must_use]
    pub fn within_conversation(mut self, conversation_id: impl Into<String>) -> Self {
        self.conversation_id = Some(conversation_id.into());
        self
    }

    /// The conversation, for a remembering agent.
    pub fn conversation_id(&self) -> Option<&str> {
        self.conversation_id.as_deref()
    }

    /// Sends the response with the Agent User Interaction protocol:
    /// `usingAgentUserInteractionProtocol()`.
    #[must_use]
    pub fn using_agent_user_interaction_protocol(mut self, thread_id: Option<String>, run_id: Option<String>) -> Self {
        self.protocol = StreamProtocol::AgentUserInteraction { thread_id, run_id };
        self
    }

    /// Sends the response with `protocol`, such as a chat request's: `usingProtocol()`.
    #[must_use]
    pub fn using(mut self, protocol: StreamProtocol) -> Self {
        self.protocol = protocol;
        self
    }

    /// Sends the response with the Vercel AI SDK's data stream protocol:
    /// `usingVercelDataProtocol()`.
    #[must_use]
    pub fn using_vercel_data_protocol(mut self, message_id: Option<String>) -> Self {
        self.protocol = StreamProtocol::VercelData { message_id };
        self
    }

    /// Whether any event reached the consumer yet: `hasYielded()`.
    pub fn has_yielded(&self) -> bool {
        !self.seen.is_empty()
    }

    /// Reads the whole stream: iterating it to the end.
    ///
    /// # Errors
    ///
    /// Fails as the stream does.
    pub async fn collect(mut self) -> laravel::Result<StreamedAgentResponse> {
        while let Some(event) = self.next().await {
            event?;
        }
        Ok(self.finished.take().expect("a drained stream"))
    }

    /// Calls `callback` with each event until it returns `false`: `each()`.
    ///
    /// # Errors
    ///
    /// Fails as the stream does.
    pub async fn each(mut self, mut callback: impl FnMut(&StreamEvent) -> bool) -> laravel::Result<()> {
        while let Some(event) = self.next().await {
            if !callback(&event?) {
                break;
            }
        }
        Ok(())
    }

    fn finish(&mut self) {
        if self.finished.is_some() {
            return;
        }
        let mut response = StreamedAgentResponse::from_events(
            self.invocation_id.clone(),
            std::mem::take(&mut self.seen),
            self.meta.clone(),
        );
        response.conversation_id = self.conversation_id.clone();
        for callback in std::mem::take(&mut self.then) {
            callback(&response);
        }
        self.seen = response.events.clone();
        self.finished = Some(response);
    }

    /// The response as server-sent events: `toResponse()`. Each event is `data: {json}`, then
    /// `data: [DONE]`, or the Vercel data stream protocol.
    pub fn into_event_stream(self) -> EventStream {
        let protocol = self.protocol.clone();
        match protocol {
            StreamProtocol::ServerSentEvents => {
                let events =
                    self.filter_map(|event| async move { event.ok().map(|event| Event::message(event.to_string())) });
                EventStream::new(events)
                    .end_with(Event::message("[DONE]"))
                    .with_header("Cache-Control", "no-cache, no-transform")
                    .with_header("X-Accel-Buffering", "no")
            }
            StreamProtocol::VercelData { message_id } => crate::vercel::event_stream(self, message_id),
            StreamProtocol::AgentUserInteraction { thread_id, run_id } => {
                crate::agent_user_interaction::event_stream(self, thread_id, run_id)
            }
        }
    }
}

impl Stream for StreamableAgentResponse {
    type Item = laravel::Result<StreamEvent>;

    fn poll_next(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.finished.is_some() {
            return Poll::Ready(None);
        }
        match self.events.poll_next_unpin(context) {
            Poll::Ready(Some(Ok(event))) => {
                self.seen.push(event.clone());
                Poll::Ready(Some(Ok(event)))
            }
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => {
                self.finish();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl laravel::http::IntoResponse for StreamableAgentResponse {
    fn into_response(self) -> laravel::http::Response {
        self.into_event_stream().into_response()
    }
}
