//! The Vercel AI SDK's data stream protocol: `Streaming\Protocols\VercelDataProtocol`.

use futures_util::StreamExt;
use laravel::http::sse::{Event, EventStream};
use serde_json::{Map, Value, json};

use crate::data::TextUsage;
use crate::stream::{StreamEvent, StreamEventKind, StreamableAgentResponse};

struct State {
    message_id: Option<String>,
    invocation_id: String,
    started: bool,
    errored: bool,
}

impl State {
    /// `yieldPart()`: a `start` part (and its `start-step`) before the first part.
    fn part(&mut self, part: Value, out: &mut Vec<Value>) {
        if part["type"] == "start" {
            self.started = true;
            let mut part = part;
            if let Some(id) = &self.message_id {
                part["messageId"] = json!(id);
            }
            out.push(part);
            out.push(json!({ "type": "start-step" }));
            return;
        }
        if !self.started {
            let start = json!({ "type": "start", "messageId": self.invocation_id });
            self.part(start, out);
        }
        out.push(part);
    }
}

/// `mapEvent()`.
fn map_event(event: &StreamEvent) -> Option<Value> {
    Some(match &event.kind {
        StreamEventKind::StreamStart { .. } => json!({ "type": "start", "messageId": event.id }),
        StreamEventKind::TextStart { message_id } => json!({ "type": "text-start", "id": message_id }),
        StreamEventKind::TextDelta { message_id, delta } => {
            json!({ "type": "text-delta", "id": message_id, "delta": delta })
        }
        StreamEventKind::TextEnd { message_id } => json!({ "type": "text-end", "id": message_id }),
        StreamEventKind::ReasoningStart { reasoning_id } => json!({ "type": "reasoning-start", "id": reasoning_id }),
        StreamEventKind::ReasoningDelta {
            reasoning_id, delta, ..
        } => {
            json!({ "type": "reasoning-delta", "id": reasoning_id, "delta": delta })
        }
        StreamEventKind::ReasoningEnd { reasoning_id, .. } => json!({ "type": "reasoning-end", "id": reasoning_id }),
        StreamEventKind::ToolInputStart { tool_id, tool_name } => {
            json!({ "type": "tool-input-start", "toolCallId": tool_id, "toolName": tool_name })
        }
        StreamEventKind::ToolInputDelta { tool_id, delta } => {
            json!({ "type": "tool-input-delta", "toolCallId": tool_id, "inputTextDelta": delta })
        }
        StreamEventKind::ToolInputError {
            tool_id,
            tool_name,
            input,
            error,
        } => json!({
            "type": "tool-input-error",
            "toolCallId": tool_id,
            "toolName": tool_name,
            "input": input,
            "errorText": error,
        }),
        StreamEventKind::ToolCall { tool_call } => json!({
            "type": "tool-input-available",
            "toolCallId": tool_call.id,
            "toolName": tool_call.name,
            "input": Value::Object(tool_call.arguments.clone()),
        }),
        StreamEventKind::ToolResult {
            tool_result,
            successful,
            error,
            denied,
            preliminary,
        } => {
            if *denied {
                json!({ "type": "tool-output-denied", "toolCallId": tool_result.id })
            } else if !successful {
                json!({
                    "type": "tool-output-error",
                    "toolCallId": tool_result.id,
                    "errorText": error.clone().unwrap_or_else(|| "The tool call failed.".to_owned()),
                })
            } else {
                let mut part = json!({
                    "type": "tool-output-available",
                    "toolCallId": tool_result.id,
                    "output": tool_result.result,
                });
                if *preliminary {
                    part["preliminary"] = json!(true);
                }
                part
            }
        }
        StreamEventKind::Citation { citation, .. } => {
            let mut part = Map::new();
            part.insert("type".into(), json!("source-url"));
            part.insert("sourceId".into(), json!(citation.url));
            part.insert("url".into(), json!(citation.url));
            if let Some(title) = &citation.title {
                part.insert("title".into(), json!(title));
            }
            Value::Object(part)
        }
        StreamEventKind::Error { message, .. } => json!({ "type": "error", "errorText": message }),
        StreamEventKind::ProviderTool {
            item_id,
            tool_type,
            data,
            status,
            provider,
        } => json!({
            "type": "custom",
            "kind": format!("{provider}.{tool_type}"),
            "providerMetadata": { provider.clone(): { "itemId": item_id, "status": status, "data": data } },
        }),
        _ => return None,
    })
}

/// `finishPart()`.
fn finish_part(reason: &str, usage: &TextUsage) -> Value {
    let finish_reason = match reason {
        "stop" => "stop",
        "tool_calls" => "tool-calls",
        "length" => "length",
        "content_filter" => "content-filter",
        "error" => "error",
        _ => "other",
    };
    json!({
        "type": "finish",
        "finishReason": finish_reason,
        "messageMetadata": {
            "usage": {
                "inputTokens": usage.input_tokens,
                "outputTokens": usage.output_tokens,
                "totalTokens": usage.total_tokens(),
                "reasoningTokens": usage.reasoning_tokens,
                "cachedInputTokens": usage.cache_read_input_tokens,
            },
        },
    })
}

/// The response's parts as server-sent events, with the `x-vercel-ai-ui-message-stream: v1`
/// header and a `[DONE]` terminator: `VercelDataProtocol::response()`.
pub(crate) fn event_stream(response: StreamableAgentResponse, message_id: Option<String>) -> EventStream {
    let invocation_id = response.invocation_id.clone();
    EventStream::channel(move |sse| async move {
        let mut state = State {
            message_id,
            invocation_id,
            started: false,
            errored: false,
        };
        let mut tool_calls: Vec<String> = Vec::new();
        let mut reason: Option<String> = None;
        let mut usage = TextUsage::default();
        let mut response = response;
        while let Some(event) = response.next().await {
            let mut parts = Vec::new();
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    // The response is already streaming: a masked error part instead of the error.
                    if !error.to_string().is_empty() {
                        tracing_report(&error);
                    }
                    if !state.errored {
                        state.part(
                            json!({ "type": "error", "errorText": "An error occurred." }),
                            &mut parts,
                        );
                    }
                    for part in parts {
                        sse.send(Event::message(part.to_string())).await?;
                    }
                    return Ok(());
                }
            };
            match &event.kind {
                StreamEventKind::StreamStart { .. } if state.started => {
                    parts.push(json!({ "type": "finish-step" }));
                    parts.push(json!({ "type": "start-step" }));
                }
                StreamEventKind::ToolResult { tool_result, .. }
                    if !tool_calls.contains(&tool_result.id) && state.message_id.is_none() => {}
                StreamEventKind::ToolApprovalRequest { approvals } => {
                    for approval in approvals {
                        let part = json!({
                            "type": "tool-approval-request",
                            "toolCallId": approval["id"],
                            "approvalId": approval["id"],
                            "reason": approval["reason"],
                        });
                        state.part(part, &mut parts);
                    }
                }
                StreamEventKind::StreamEnd {
                    reason: end,
                    usage: end_usage,
                    ..
                } => {
                    reason = Some(end.clone());
                    usage = usage.add(end_usage);
                }
                kind => {
                    if let StreamEventKind::ToolCall { tool_call } = kind {
                        tool_calls.push(tool_call.id.clone());
                    }
                    if matches!(kind, StreamEventKind::Error { .. }) {
                        state.errored = true;
                    }
                    if let Some(part) = map_event(&event) {
                        state.part(part, &mut parts);
                    }
                }
            }
            for part in parts {
                sse.send(Event::message(part.to_string())).await?;
            }
        }
        if state.started && !state.errored {
            sse.send(Event::message(json!({ "type": "finish-step" }).to_string()))
                .await?;
            if let Some(reason) = reason {
                sse.send(Event::message(finish_part(&reason, &usage).to_string()))
                    .await?;
            }
        }
        Ok(())
    })
    .end_with(Event::message("[DONE]"))
    .with_header("Cache-Control", "no-cache, no-transform")
    .with_header("x-vercel-ai-ui-message-stream", "v1")
}

/// Reports a stream failure, as `report($e)` does.
fn tracing_report(error: &laravel::Error) {
    tracing::error!(target: "laravel_ai", "{error}");
}

// ---------------------------------------------------------------------------------------------
// UI messages: `Laravel\Ai\Vercel\Vercel` and `Laravel\Ai\Vercel\Chat`
// ---------------------------------------------------------------------------------------------

use crate::approvals::Decisions;
use crate::conversations::StoredMessage;
use crate::data::{ToolCall, ToolResult};
use crate::files::{Audio, Document, File, FileSource, Image, Video};
use crate::messages::Message;

/// A message to show in a Vercel AI SDK chat: one the agent saw, or one stored in a
/// conversation (PHP's `ConversationMessage`).
#[derive(Debug, Clone)]
pub enum UiSource {
    /// A message.
    Message(Message),
    /// A stored message.
    Stored(StoredMessage),
}

impl From<Message> for UiSource {
    fn from(message: Message) -> Self {
        Self::Message(message)
    }
}

impl From<StoredMessage> for UiSource {
    fn from(message: StoredMessage) -> Self {
        Self::Stored(message)
    }
}

/// Converting between the Vercel AI SDK's UI messages and the agent's messages: `Vercel`.
#[derive(Debug, Clone, Copy)]
pub struct Vercel;

fn is_pending(call: &Map<String, Value>) -> bool {
    call.contains_key("approval_reason") && !call.contains_key("result")
}

fn tool_call_array(call: &ToolCall) -> Map<String, Value> {
    let mut array = Map::new();
    array.insert("id".into(), json!(call.id));
    array.insert("name".into(), json!(call.name));
    array.insert("arguments".into(), Value::Object(call.arguments.clone()));
    array.insert("result_id".into(), json!(call.result_id));
    array
}

impl Vercel {
    /// The chat a request posts: its `messages`: `Vercel::chat($request)`.
    #[must_use]
    pub fn chat(input: &Value) -> Chat {
        let messages = input.get("messages").unwrap_or(input);
        let messages = match messages {
            Value::Array(messages) => messages.clone(),
            Value::Object(messages) => messages.values().cloned().collect(),
            _ => Vec::new(),
        };
        Chat { messages }
    }

    /// Messages as UI messages, tool results folded into their calls: `toUiMessages()`.
    pub fn to_ui_messages<M: Into<UiSource>>(messages: impl IntoIterator<Item = M>) -> Vec<Value> {
        let mut result: Vec<Value> = Vec::new();
        let mut part_refs: Vec<(String, usize, usize)> = Vec::new();
        for message in messages {
            let message = message.into();
            if let UiSource::Message(Message::ToolResult { tool_results }) = &message {
                for tool_result in tool_results {
                    apply_ui_tool_output(
                        &mut result,
                        &part_refs,
                        &tool_result.id,
                        tool_result.result.clone(),
                        tool_result.denied,
                    );
                }
                continue;
            }
            let role = match &message {
                UiSource::Message(Message::User { .. }) => "user".to_owned(),
                UiSource::Message(Message::Assistant { .. }) => "assistant".to_owned(),
                UiSource::Message(_) => continue,
                UiSource::Stored(stored) => stored.role.clone(),
            };
            if role != "user" && role != "assistant" {
                continue;
            }
            let parts = ui_parts_from(&message);
            for (index, part) in parts.iter().enumerate() {
                if let Some(id) = part.get("toolCallId").and_then(Value::as_str) {
                    part_refs.retain(|(existing, _, _)| existing != id);
                    part_refs.push((id.to_owned(), result.len(), index));
                }
            }
            let id = match &message {
                UiSource::Stored(stored) => stored.id.clone(),
                UiSource::Message(_) => laravel::str::ulid().to_string(),
            };
            result.push(json!({ "id": id, "role": role, "parts": parts }));
            if let UiSource::Stored(stored) = &message {
                for call in stored_tool_calls(stored)
                    .iter()
                    .filter(|call| call.contains_key("result"))
                {
                    let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                    let denied = call.get("denied").and_then(Value::as_bool).unwrap_or(false);
                    apply_ui_tool_output(
                        &mut result,
                        &part_refs,
                        id,
                        call.get("result").cloned().unwrap_or(Value::Null),
                        denied,
                    );
                }
            }
        }
        result
    }

    /// UI messages as the agent's history, unknown roles skipped: `fromUiMessages()`.
    pub fn from_ui_messages(messages: &[Value]) -> Vec<Message> {
        let mut result = Vec::new();
        for message in messages {
            if !matches!(message.get("role").and_then(Value::as_str), Some("user" | "assistant")) {
                continue;
            }
            let Ok(converted) = Self::from_ui_message(message) else {
                continue;
            };
            let assistant = matches!(converted, Message::Assistant { .. });
            result.push(converted);
            if assistant {
                let tool_results = tool_results_from(message);
                if !tool_results.is_empty() {
                    result.push(Message::ToolResult { tool_results });
                }
            }
        }
        result
    }

    /// A UI message as a message: `fromUiMessage()`.
    ///
    /// # Errors
    ///
    /// Fails for a role other than `user` and `assistant`.
    pub fn from_ui_message(message: &Value) -> laravel::Result<Message> {
        let parts = parts_of(message);
        let text = parts
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .map(|part| {
                part.get("text").map_or_else(String::new, |text| {
                    text.as_str().map_or_else(|| text.to_string(), str::to_owned)
                })
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        match message.get("role").and_then(Value::as_str) {
            Some("user") => {
                let files: Vec<File> = parts
                    .iter()
                    .filter(|part| part.get("type").and_then(Value::as_str) == Some("file"))
                    .filter_map(file_from)
                    .collect();
                Ok(Message::user_with(text, files))
            }
            Some("assistant") => {
                let tool_calls = tool_parts(&parts)
                    .iter()
                    .map(|part| {
                        ToolCall::new(
                            part.get("toolCallId").and_then(Value::as_str).unwrap_or_default(),
                            tool_name(part),
                            part.get("input")
                                .and_then(Value::as_object)
                                .cloned()
                                .unwrap_or_default(),
                        )
                    })
                    .collect();
                Ok(Message::Assistant {
                    content: text,
                    tool_calls,
                    replay_blocks: Vec::new(),
                    replay_blocks_provider: None,
                })
            }
            _ => Err(crate::error::AiError::InvalidArgument("Invalid message role.".into()).into()),
        }
    }

    /// The approval answers of a UI message's pending tool parts: `approvalResponsesFrom()`.
    #[must_use]
    pub fn approval_responses_from(message: &Value) -> Vec<(String, bool)> {
        tool_parts(&parts_of(message))
            .iter()
            .filter(|part| {
                matches!(
                    part.get("state").and_then(Value::as_str),
                    Some("approval-requested" | "approval-responded")
                )
            })
            .filter_map(|part| {
                let approved = part
                    .get("approval")
                    .and_then(|approval| approval.get("approved"))
                    .and_then(Value::as_bool)?;
                Some((
                    part.get("toolCallId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                    approved,
                ))
            })
            .collect()
    }
}

fn parts_of(message: &Value) -> Vec<Map<String, Value>> {
    match message.get("parts") {
        Some(Value::Array(parts)) => parts.iter().filter_map(|part| part.as_object().cloned()).collect(),
        Some(Value::Object(parts)) => parts.values().filter_map(|part| part.as_object().cloned()).collect(),
        _ => Vec::new(),
    }
}

fn tool_parts(parts: &[Map<String, Value>]) -> Vec<Map<String, Value>> {
    parts
        .iter()
        .filter(|part| {
            part.get("type")
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.starts_with("tool-"))
                && part.get("toolCallId").is_some_and(|id| !id.is_null())
        })
        .cloned()
        .collect()
}

fn tool_name(part: &Map<String, Value>) -> String {
    part.get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim_start_matches("tool-")
        .to_owned()
}

fn tool_results_from(message: &Value) -> Vec<ToolResult> {
    tool_parts(&parts_of(message))
        .iter()
        .filter(|part| {
            matches!(
                part.get("state").and_then(Value::as_str),
                Some("output-available" | "output-error" | "output-denied")
            )
        })
        .map(|part| ToolResult {
            id: part
                .get("toolCallId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            name: tool_name(part),
            arguments: part
                .get("input")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default(),
            result: part
                .get("output")
                .filter(|output| !output.is_null())
                .or_else(|| part.get("errorText"))
                .cloned()
                .unwrap_or(Value::Null),
            result_id: None,
            denied: part.get("state").and_then(Value::as_str) == Some("output-denied"),
            failed: false,
        })
        .collect()
}

fn stored_tool_calls(stored: &StoredMessage) -> Vec<Map<String, Value>> {
    stored
        .steps
        .iter()
        .filter_map(|step| step.get("tool_calls").and_then(Value::as_array))
        .flatten()
        .filter_map(|call| call.as_object().cloned())
        .collect()
}

fn ui_parts_from(message: &UiSource) -> Vec<Value> {
    let mut parts = Vec::new();
    let (content, attachments, calls): (String, Vec<File>, Vec<Map<String, Value>>) = match message {
        UiSource::Message(Message::User { content, attachments }) => (content.clone(), attachments.clone(), Vec::new()),
        UiSource::Message(Message::Assistant {
            content, tool_calls, ..
        }) => (
            content.clone(),
            Vec::new(),
            tool_calls.iter().map(tool_call_array).collect(),
        ),
        UiSource::Message(_) => (String::new(), Vec::new(), Vec::new()),
        UiSource::Stored(stored) => {
            let provider = stored
                .meta
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            for step in &stored.steps {
                if let Some(reasoning) = step
                    .get("reasoning")
                    .and_then(Value::as_str)
                    .filter(|text| !text.trim().is_empty())
                {
                    parts.push(json!({ "type": "reasoning", "text": reasoning }));
                }
                for call in step
                    .get("provider_tool_calls")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                {
                    let kind = call.get("type").and_then(Value::as_str).unwrap_or_default();
                    parts.push(json!({
                        "type": "custom",
                        "kind": format!("{provider}.{kind}"),
                        "providerMetadata": { provider.clone(): { "itemId": call.get("id"), "status": "completed", "data": call.get("data") } },
                    }));
                }
            }
            let attachments = stored.attachments.iter().filter_map(File::from_array).collect();
            (stored.content.clone(), attachments, stored_tool_calls(stored))
        }
    };
    if !content.trim().is_empty() {
        parts.push(json!({ "type": "text", "text": content }));
    }
    for attachment in &attachments {
        if let Some(part) = ui_file_part_from(attachment) {
            parts.push(part);
        }
    }
    for call in calls {
        let pending = is_pending(&call);
        let mut part = json!({
            "type": format!("tool-{}", call.get("name").and_then(Value::as_str).unwrap_or_default()),
            "toolCallId": call.get("id"),
            "state": if pending { "approval-requested" } else { "input-available" },
            "input": call.get("arguments").cloned().unwrap_or_else(|| json!({})),
        });
        if pending {
            part["approval"] = json!({ "id": call.get("id"), "reason": call.get("approval_reason") });
        }
        parts.push(part);
    }
    parts
}

fn apply_ui_tool_output(
    result: &mut [Value],
    part_refs: &[(String, usize, usize)],
    id: &str,
    output: Value,
    denied: bool,
) {
    let Some((_, message, part)) = part_refs.iter().find(|(existing, _, _)| existing == id) else {
        return;
    };
    let part = &mut result[*message]["parts"][*part];
    part["state"] = json!(if denied { "output-denied" } else { "output-available" });
    if let Some(part) = part.as_object_mut() {
        part.remove("approval");
        if !denied {
            part.insert("output".into(), output);
        }
    }
}

fn ui_file_part_from(file: &File) -> Option<Value> {
    let mime = file
        .mime
        .clone()
        .or_else(|| file.mime_type(None))
        .unwrap_or_else(|| "application/octet-stream".into());
    let url = match &file.source {
        FileSource::Remote { url } => url.clone(),
        FileSource::Base64 { data } => format!("data:{mime};base64,{data}"),
        _ => return None,
    };
    if url.trim().is_empty() {
        return None;
    }
    let mut part = json!({ "type": "file", "mediaType": mime, "url": url });
    if let Some(name) = file.name.as_ref().filter(|name| !name.is_empty()) {
        part["filename"] = json!(name);
    }
    Some(part)
}

fn file_from(part: &Map<String, Value>) -> Option<File> {
    let url = match part.get("url") {
        None => String::new(),
        Some(Value::String(url)) => url.clone(),
        Some(_) => return None,
    };
    let mime = match part.get("mediaType") {
        None => String::new(),
        Some(Value::String(mime)) => mime.to_lowercase(),
        Some(_) => return None,
    };
    let mime_option = (!mime.is_empty()).then_some(mime.as_str());
    let file = if url.trim().is_empty() {
        None
    } else if url.starts_with("data:") {
        file_from_data_url(&url, &mime)
    } else if mime.starts_with("image/") {
        Some(Image::from_url(url).mime(mime.clone()))
    } else if mime.starts_with("audio/") {
        Some(Audio::from_url(url).mime(mime.clone()))
    } else if mime.starts_with("video/") {
        Some(Video::from_url(url).mime(mime.clone()))
    } else {
        let document = Document::from_url(url);
        Some(match mime_option {
            Some(mime) => document.mime(mime),
            None => document,
        })
    };
    let file = file?;
    Some(match part.get("filename").and_then(Value::as_str) {
        Some(name) => file.named(name),
        None => file,
    })
}

fn file_from_data_url(url: &str, mime: &str) -> Option<File> {
    let mime = if mime.is_empty() {
        url.split(';')
            .next()
            .unwrap_or_default()
            .trim_start_matches("data:")
            .to_lowercase()
    } else {
        mime.to_owned()
    };
    let base64 = url
        .find("base64,")
        .map(|index| url[index + 7..].to_owned())
        .unwrap_or_default();
    if base64.trim().is_empty() {
        return None;
    }
    let mime_option = (!mime.is_empty()).then_some(mime.as_str());
    Some(if mime.starts_with("image/") {
        Image::from_base64(base64, mime_option)
    } else if mime.starts_with("audio/") {
        Audio::from_base64(base64, mime_option)
    } else if mime.starts_with("video/") {
        Video::from_base64(base64, mime_option)
    } else {
        Document::from_base64(base64, mime_option)
    })
}

/// A Vercel AI SDK chat request: its last user message, or the approvals answered in the last
/// assistant message, and the history before it: `Laravel\Ai\Vercel\Chat`.
#[derive(Debug, Clone)]
pub struct Chat {
    messages: Vec<Value>,
}

fn latest_of_role<'a>(messages: &'a [Value], role: &str) -> Option<&'a Value> {
    messages
        .last()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some(role))
}

impl Chat {
    /// The messages before the new user message: `history()`.
    #[must_use]
    pub fn history(&self) -> Vec<Message> {
        Vercel::from_ui_messages(self.preceding_messages())
    }

    /// The assistant message the answer continues: `messageId()`.
    #[must_use]
    pub fn message_id(&self) -> Option<String> {
        latest_of_role(&self.messages, "assistant")
            .and_then(|message| message.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    fn preceding_messages(&self) -> &[Value] {
        if latest_of_role(&self.messages, "user").is_some() {
            &self.messages[..self.messages.len() - 1]
        } else {
            &self.messages
        }
    }
}

impl crate::agent::AgentInput for Chat {
    fn message(&self) -> Option<Message> {
        let message = Vercel::from_ui_message(latest_of_role(&self.messages, "user")?).ok()?;
        matches!(message, Message::User { .. }).then_some(message)
    }

    fn decisions(&self) -> Option<Decisions> {
        let message = latest_of_role(self.preceding_messages(), "assistant")?;
        let responses = Vercel::approval_responses_from(message);
        if responses.is_empty() {
            return None;
        }
        Decisions::from(responses).ok()
    }
}
