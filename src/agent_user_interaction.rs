//! The Agent User Interaction (AG-UI) protocol: a chat client's messages and resumes in, and the
//! run's events out. A port of `Laravel\Ai\AgentUserInteraction` and
//! `Streaming\Protocols\AgentUserInteractionProtocol`.
//!
//! ```ignore
//! use laravel_ai::agent_user_interaction::AgentUserInteraction;
//!
//! route.post("/chat", async |request: Request| {
//!     let chat = AgentUserInteraction::chat(&request.json::<Value>().await?);
//!     let protocol = chat.protocol();
//!     Ok(SalesCoach.prompt_input(&chat)?.with_messages(chat.history()).stream()?.using(protocol))
//! });
//! ```

use futures_util::StreamExt;
use laravel::http::sse::{Event, EventStream};
use serde_json::{Map, Value, json};

use crate::approvals::{Decision, Decisions};
use crate::conversations::StoredMessage;
use crate::data::{TextUsage, ToolCall, ToolResult};
use crate::files::{Audio, Document, File, FileKind, FileSource, Image, Video};
use crate::messages::Message;
use crate::stream::{StreamEventKind, StreamableAgentResponse};

type Object = Map<String, Value>;

/// A message to show in an AG-UI client: one the agent saw, or one stored in a conversation.
pub use crate::vercel::UiSource;

/// Converting between AG-UI messages and the agent's messages: `AgentUserInteraction`.
#[derive(Debug, Clone, Copy)]
pub struct AgentUserInteraction;

fn json_text(value: &Value) -> String {
    value.to_string()
}

fn object_list(value: Option<&Value>) -> Vec<Object> {
    match value {
        Some(Value::Array(items)) => items.iter().filter_map(|item| item.as_object().cloned()).collect(),
        Some(Value::Object(items)) => items.values().filter_map(|item| item.as_object().cloned()).collect(),
        _ => Vec::new(),
    }
}

fn filled(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

impl AgentUserInteraction {
    /// The chat a request posts: `AgentUserInteraction::chat($request)`.
    #[must_use]
    pub fn chat(input: &Value) -> Chat {
        Chat {
            input: input.as_object().cloned().unwrap_or_default(),
        }
    }

    /// AG-UI messages as the agent's history, parallel tool results in one message, system and
    /// developer messages skipped: `fromMessages()`.
    pub fn from_messages(messages: &[Value]) -> Vec<Message> {
        let mut result: Vec<Message> = Vec::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut tool_results: Vec<ToolResult> = Vec::new();
        for message in messages {
            let Some(object) = message.as_object() else {
                continue;
            };
            let role = object.get("role").and_then(Value::as_str);
            if role == Some("tool") {
                if let Some(tool_result) = tool_result_from(object, &mut calls, &mut result) {
                    tool_results.push(tool_result);
                }
                continue;
            }
            flush_tool_results(&mut result, &mut tool_results);
            if !matches!(role, Some("user" | "assistant")) {
                continue;
            }
            let Ok(converted) = Self::from_message(message) else {
                continue;
            };
            if let Message::Assistant { tool_calls, .. } = &converted {
                for call in tool_calls {
                    calls.retain(|existing| existing.id != call.id);
                    calls.push(call.clone());
                }
            }
            result.push(converted);
        }
        flush_tool_results(&mut result, &mut tool_results);
        result
    }

    /// An AG-UI message as a message: `fromMessage()`.
    ///
    /// # Errors
    ///
    /// Fails for an unknown role.
    pub fn from_message(message: &Value) -> laravel::Result<Message> {
        let object = message.as_object().cloned().unwrap_or_default();
        let content = object.get("content");
        match object.get("role").and_then(Value::as_str) {
            Some("user") => Ok(Message::user_with(text_from(content), attachments_from(content))),
            Some("assistant") => Ok(Message::Assistant {
                content: text_from(content),
                tool_calls: tool_calls_from(&object),
                replay_blocks: Vec::new(),
                replay_blocks_provider: None,
            }),
            Some("tool") => {
                let mut calls = Vec::new();
                let mut none = Vec::new();
                Ok(Message::ToolResult {
                    tool_results: tool_result_from(&object, &mut calls, &mut none).into_iter().collect(),
                })
            }
            _ => Err(crate::error::AiError::InvalidArgument("Invalid message role.".into()).into()),
        }
    }

    /// The decisions of a resume: resolved interrupts approve or reject, cancelled ones reject:
    /// `decisionsFrom()`.
    #[must_use]
    pub fn decisions_from(resume: &[Value]) -> Option<Decisions> {
        let mut decisions: Vec<(String, Decision)> = Vec::new();
        for entry in resume {
            let Some(id) = filled(entry.get("interruptId").and_then(Value::as_str)) else {
                continue;
            };
            let decision = match entry.get("status").and_then(Value::as_str) {
                Some("cancelled") => Decision::reject(None),
                Some("resolved") => match entry
                    .get("payload")
                    .and_then(|payload| payload.get("approved"))
                    .and_then(Value::as_bool)
                {
                    Some(approved) => Decision::from(approved),
                    None => continue,
                },
                _ => continue,
            };
            decisions.retain(|(existing, _)| existing != id);
            decisions.push((id.to_owned(), decision));
        }
        if decisions.is_empty() {
            return None;
        }
        Decisions::from(decisions).ok()
    }

    /// The client's state for a stored conversation: its messages and open interrupts:
    /// `toClientState()`.
    pub fn to_client_state<M: Into<UiSource>>(messages: impl IntoIterator<Item = M>) -> Value {
        let messages: Vec<UiSource> = messages.into_iter().map(Into::into).collect();
        json!({ "messages": ui_messages_from(&messages), "interrupts": Self::to_interrupts(messages) })
    }

    /// The approvals stored messages still wait for, as interrupts: `toInterrupts()`.
    pub fn to_interrupts<M: Into<UiSource>>(messages: impl IntoIterator<Item = M>) -> Vec<Value> {
        let mut interrupts = Vec::new();
        for message in messages {
            let UiSource::Stored(stored) = message.into() else {
                continue;
            };
            for call in stored_tool_calls(&stored) {
                let Some(id) = call.get("id").filter(|id| !id.is_null()) else {
                    continue;
                };
                if !(call.contains_key("approval_reason") && !call.contains_key("result")) {
                    continue;
                }
                let id = id.as_str().map_or_else(|| id.to_string(), str::to_owned);
                interrupts.push(Self::interrupt(
                    &id,
                    call.get("approval_reason").and_then(Value::as_str),
                    call.get("name").and_then(Value::as_str),
                    call.get("arguments")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default(),
                ));
            }
        }
        interrupts
    }

    /// An approval interrupt: `interrupt()`.
    #[must_use]
    pub fn interrupt(id: &str, reason: Option<&str>, tool: Option<&str>, arguments: Object) -> Value {
        let mut interrupt = Map::new();
        interrupt.insert("id".into(), json!(id));
        interrupt.insert("reason".into(), json!("approval_required"));
        if let Some(reason) = filled(reason) {
            interrupt.insert("message".into(), json!(reason));
        }
        interrupt.insert("toolCallId".into(), json!(id));
        interrupt.insert(
            "metadata".into(),
            json!({ "kind": "approval", "toolName": tool.unwrap_or_default(), "input": Value::Object(arguments) }),
        );
        interrupt.insert(
            "responseSchema".into(),
            json!({ "type": "object", "properties": { "approved": { "type": "boolean" } }, "required": ["approved"] }),
        );
        Value::Object(interrupt)
    }
}

fn flush_tool_results(result: &mut Vec<Message>, tool_results: &mut Vec<ToolResult>) {
    if !tool_results.is_empty() {
        result.push(Message::ToolResult {
            tool_results: std::mem::take(tool_results),
        });
    }
}

/// `toolResultFrom()`: the stream sends the provider's call ID as the tool message's ID, which
/// becomes the call's result ID.
fn tool_result_from(message: &Object, calls: &mut [ToolCall], history: &mut [Message]) -> Option<ToolResult> {
    let id = filled(message.get("toolCallId").and_then(Value::as_str))?.to_owned();
    let result_id = filled(message.get("id").and_then(Value::as_str)).map(str::to_owned);
    let call = calls.iter_mut().find(|call| call.id == id);
    if let Some(call) = &call
        && call.result_id.is_none()
    {
        for message in history.iter_mut() {
            if let Message::Assistant { tool_calls, .. } = message {
                for stored in tool_calls
                    .iter_mut()
                    .filter(|stored| stored.id == id && stored.result_id.is_none())
                {
                    stored.result_id.clone_from(&result_id);
                }
            }
        }
    }
    let (name, arguments) = match call {
        Some(call) => {
            if call.result_id.is_none() {
                call.result_id.clone_from(&result_id);
            }
            (call.name.clone(), call.arguments.clone())
        }
        None => (String::new(), Map::new()),
    };
    let error = message.get("error").filter(|error| match error {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(items) => !items.is_empty(),
        _ => true,
    });
    Some(ToolResult {
        id,
        name,
        arguments,
        result: error.or_else(|| message.get("content")).cloned().unwrap_or(Value::Null),
        result_id,
        denied: false,
        failed: false,
    })
}

fn tool_calls_from(message: &Object) -> Vec<ToolCall> {
    object_list(message.get("toolCalls"))
        .into_iter()
        .filter_map(|call| {
            let id = call.get("id").and_then(Value::as_str)?.to_owned();
            let function = call.get("function")?.as_object()?;
            let name = function.get("name").and_then(Value::as_str)?.to_owned();
            let arguments = match function.get("arguments") {
                Some(Value::Object(arguments)) => arguments.clone(),
                Some(Value::String(arguments)) => serde_json::from_str::<Value>(arguments)
                    .ok()
                    .and_then(|value| value.as_object().cloned())
                    .unwrap_or_default(),
                _ => Map::new(),
            };
            let mut tool_call = ToolCall::new(id, name, arguments);
            tool_call.reasoning_encrypted_content =
                call.get("encryptedValue").and_then(Value::as_str).map(str::to_owned);
            Some(tool_call)
        })
        .collect()
}

fn text_from(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(content) => object_list(Some(content))
            .iter()
            .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|part| part.get("text").and_then(Value::as_str).map(str::to_owned))
            .collect::<Vec<_>>()
            .join("\n\n"),
        None => String::new(),
    }
}

fn attachments_from(content: Option<&Value>) -> Vec<File> {
    if !matches!(content, Some(Value::Array(_) | Value::Object(_))) {
        return Vec::new();
    }
    object_list(content)
        .iter()
        .filter(|part| {
            matches!(
                part.get("type").and_then(Value::as_str),
                Some("image" | "audio" | "video" | "document")
            )
        })
        .filter_map(file_from)
        .collect()
}

fn file_from(part: &Object) -> Option<File> {
    let source = part
        .get("source")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let value = filled(source.get("value").and_then(Value::as_str))?.to_owned();
    let mime = match source.get("mimeType") {
        None | Some(Value::Null) => None,
        Some(Value::String(mime)) => Some(mime.to_lowercase()),
        Some(_) => return None,
    };
    let source_type = source.get("type").and_then(Value::as_str);
    if !matches!(source_type, Some("url" | "data"))
        || (source_type == Some("data") && mime.as_deref().is_none_or(|mime| mime.trim().is_empty()))
    {
        return None;
    }
    let remote = source_type == Some("url");
    let kind = part.get("type").and_then(Value::as_str).unwrap_or_default();
    let file = match (kind, remote) {
        ("image", true) => Image::from_url(value),
        ("image", false) => Image::from_base64(value, mime.as_deref()),
        ("audio", true) => Audio::from_url(value),
        ("audio", false) => Audio::from_base64(value, mime.as_deref()),
        ("video", true) => Video::from_url(value),
        ("video", false) => Video::from_base64(value, mime.as_deref()),
        (_, true) => Document::from_url(value),
        (_, false) => Document::from_base64(value, mime.as_deref()),
    };
    let file = match (&mime, remote) {
        (Some(mime), true) => file.mime(mime.clone()),
        _ => file,
    };
    Some(
        match part
            .get("metadata")
            .and_then(|metadata| metadata.get("filename"))
            .and_then(Value::as_str)
        {
            Some(name) => file.named(name),
            None => file,
        },
    )
}

fn stored_tool_calls(stored: &StoredMessage) -> Vec<Object> {
    stored
        .steps
        .iter()
        .filter_map(|step| step.get("tool_calls").and_then(Value::as_array))
        .flatten()
        .filter_map(|call| call.as_object().cloned())
        .collect()
}

fn ui_messages_from(messages: &[UiSource]) -> Vec<Value> {
    let mut result = Vec::new();
    for message in messages {
        if let UiSource::Message(Message::ToolResult { tool_results }) = message {
            for tool_result in tool_results {
                result.push(tool_message_from(&tool_result_array(tool_result), None));
            }
            continue;
        }
        let (role, id, content, attachments, calls, own_results) = match message {
            UiSource::Message(Message::User { content, attachments }) => (
                "user",
                laravel::str::ulid().to_string(),
                content.clone(),
                attachments.clone(),
                Vec::new(),
                Vec::new(),
            ),
            UiSource::Message(Message::Assistant {
                content, tool_calls, ..
            }) => (
                "assistant",
                laravel::str::ulid().to_string(),
                content.clone(),
                Vec::new(),
                tool_calls.iter().map(tool_call_array).collect(),
                Vec::new(),
            ),
            UiSource::Message(_) => continue,
            UiSource::Stored(stored) => {
                let role = match stored.role.as_str() {
                    "user" => "user",
                    "assistant" => "assistant",
                    _ => continue,
                };
                let calls = stored_tool_calls(stored);
                let results: Vec<Object> = calls
                    .iter()
                    .filter(|call| call.contains_key("result"))
                    .map(|call| {
                        call.iter()
                            .filter(|(key, _)| {
                                ["id", "name", "arguments", "result", "result_id", "denied", "failed"]
                                    .contains(&key.as_str())
                            })
                            .map(|(key, value)| (key.clone(), value.clone()))
                            .collect()
                    })
                    .collect();
                let attachments = stored.attachments.iter().filter_map(File::from_array).collect();
                (
                    role,
                    stored.id.clone(),
                    stored.content.clone(),
                    attachments,
                    calls,
                    results,
                )
            }
        };
        if role == "user" {
            result.push(json!({ "id": id, "role": "user", "content": hydrated_content(&content, &attachments) }));
            continue;
        }
        let tool_calls = hydrated_tool_calls(&calls);
        if !content.trim().is_empty() || !tool_calls.is_empty() {
            let mut message = Map::new();
            message.insert("id".into(), json!(id));
            message.insert("role".into(), json!("assistant"));
            if !content.trim().is_empty() {
                message.insert("content".into(), json!(content));
            }
            if !tool_calls.is_empty() {
                message.insert("toolCalls".into(), Value::Array(tool_calls));
            }
            result.push(Value::Object(message));
        }
        for tool_result in own_results {
            result.push(tool_message_from(&tool_result, Some(&id)));
        }
    }
    result
}

fn tool_result_array(result: &ToolResult) -> Object {
    let Value::Object(array) = json!({
        "id": result.id,
        "name": result.name,
        "arguments": result.arguments,
        "result": result.result,
        "result_id": result.result_id,
        "denied": result.denied,
        "failed": result.failed,
    }) else {
        unreachable!()
    };
    array
}

fn tool_call_array(call: &ToolCall) -> Object {
    let mut array = Map::new();
    array.insert("id".into(), json!(call.id));
    array.insert("name".into(), json!(call.name));
    array.insert("arguments".into(), Value::Object(call.arguments.clone()));
    if let Some(encrypted) = &call.reasoning_encrypted_content {
        array.insert("reasoning_encrypted_content".into(), json!(encrypted));
    }
    array
}

fn tool_message_from(tool_result: &Object, message_id: Option<&str>) -> Value {
    let denied = tool_result.get("denied") == Some(&Value::Bool(true));
    let failed = tool_result.get("failed") == Some(&Value::Bool(true));
    let content = if denied {
        "The tool call was denied.".to_owned()
    } else {
        match tool_result.get("result") {
            Some(Value::String(text)) => text.clone(),
            other => json_text(other.unwrap_or(&Value::Null)),
        }
    };
    let id = tool_result
        .get("id")
        .map(|id| id.as_str().map_or_else(|| id.to_string(), str::to_owned))
        .unwrap_or_default();
    let message_id = tool_result
        .get("result_id")
        .and_then(Value::as_str)
        .map_or_else(|| format!("{}-{id}", message_id.unwrap_or_default()), str::to_owned);
    let mut message = Map::new();
    message.insert("id".into(), json!(message_id));
    message.insert("role".into(), json!("tool"));
    message.insert("toolCallId".into(), json!(id));
    message.insert("content".into(), json!(content));
    if denied || failed {
        message.insert("error".into(), json!(content));
    }
    if denied {
        message.insert("metadata".into(), json!({ "denied": true }));
    }
    Value::Object(message)
}

fn hydrated_content(content: &str, attachments: &[File]) -> Value {
    let parts: Vec<Value> = attachments.iter().filter_map(content_part_from).collect();
    if parts.is_empty() {
        return json!(content);
    }
    let mut all = Vec::new();
    if !content.trim().is_empty() {
        all.push(json!({ "type": "text", "text": content }));
    }
    all.extend(parts);
    Value::Array(all)
}

fn content_part_from(file: &File) -> Option<Value> {
    let mime = file
        .mime
        .clone()
        .or_else(|| file.mime_type(None))
        .filter(|mime| !mime.is_empty());
    let mut source = match &file.source {
        FileSource::Remote { url } => json!({ "type": "url", "value": url }),
        FileSource::Base64 { data } => json!({ "type": "data", "value": data }),
        _ => return None,
    };
    if source["type"] == "data" && mime.is_none() {
        return None;
    }
    if let Some(mime) = &mime {
        source["mimeType"] = json!(mime);
    }
    let kind = match file.kind {
        FileKind::Image => "image",
        FileKind::Audio => "audio",
        FileKind::Video => "video",
        _ => "document",
    };
    let mut part = json!({ "type": kind, "source": source });
    if let Some(name) = file.name.as_ref().filter(|name| !name.is_empty()) {
        part["metadata"] = json!({ "filename": name });
    }
    Some(part)
}

fn hydrated_tool_calls(calls: &[Object]) -> Vec<Value> {
    calls
        .iter()
        .map(|call| {
            let arguments = call
                .get("arguments")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut hydrated = json!({
                "id": call.get("id"),
                "type": "function",
                "function": { "name": call.get("name"), "arguments": Value::Object(arguments).to_string() },
            });
            if let Some(encrypted) = call.get("reasoning_encrypted_content").and_then(Value::as_str) {
                hydrated["encryptedValue"] = json!(encrypted);
            }
            hydrated
        })
        .collect()
}

/// An AG-UI request: a new user message or a resume, the history, and the thread and run:
/// `Laravel\Ai\AgentUserInteraction\Chat`.
#[derive(Debug, Clone)]
pub struct Chat {
    input: Object,
}

impl Chat {
    fn array(&self, key: &str) -> Vec<Value> {
        match self.input.get(key) {
            Some(Value::Array(items)) => items.clone(),
            Some(Value::Object(items)) => items.values().cloned().collect(),
            _ => Vec::new(),
        }
    }

    fn string(&self, key: &str) -> String {
        self.input
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    fn trailing_user_message(&self) -> Option<Value> {
        self.array("messages")
            .last()
            .filter(|message| message.get("role").and_then(Value::as_str) == Some("user"))
            .cloned()
    }

    /// The messages before the new user message: `history()`.
    #[must_use]
    pub fn history(&self) -> Vec<Message> {
        let mut messages = self.array("messages");
        if crate::agent::AgentInput::message(self).is_some() {
            messages.pop();
        }
        AgentUserInteraction::from_messages(&messages)
    }

    /// `threadId`.
    #[must_use]
    pub fn thread_id(&self) -> String {
        self.string("threadId")
    }

    /// `runId`.
    #[must_use]
    pub fn run_id(&self) -> String {
        self.string("runId")
    }

    /// The protocol to answer the request with: `protocol()`.
    #[must_use]
    pub fn protocol(&self) -> crate::stream::StreamProtocol {
        crate::stream::StreamProtocol::AgentUserInteraction {
            thread_id: Some(self.thread_id()).filter(|id| !id.is_empty()),
            run_id: Some(self.run_id()).filter(|id| !id.is_empty()),
        }
    }
}

impl crate::agent::AgentInput for Chat {
    fn message(&self) -> Option<Message> {
        if self.input.contains_key("resume") {
            return None;
        }
        let message = AgentUserInteraction::from_message(&self.trailing_user_message()?).ok()?;
        matches!(message, Message::User { .. }).then_some(message)
    }

    fn decisions(&self) -> Option<Decisions> {
        AgentUserInteraction::decisions_from(&self.array("resume"))
    }
}

// ---------------------------------------------------------------------------------------------
// The protocol
// ---------------------------------------------------------------------------------------------

struct Run {
    thread_id: Option<String>,
    run_id: String,
    conversation_id: Option<String>,
    step: u32,
    started: bool,
    errored: bool,
    finished: bool,
    streaming_tool_calls: Vec<(String, bool)>,
}

impl Run {
    fn begin(&mut self, out: &mut Vec<Value>) {
        self.started = true;
        let thread_id = self
            .thread_id
            .get_or_insert_with(|| {
                self.conversation_id
                    .clone()
                    .unwrap_or_else(|| laravel::str::ulid().to_string().to_lowercase())
            })
            .clone();
        out.push(json!({ "type": "RUN_STARTED", "threadId": thread_id, "runId": self.run_id }));
        out.push(self.start_next_step());
    }

    fn start_next_step(&mut self) -> Value {
        self.step += 1;
        json!({ "type": "STEP_STARTED", "stepName": self.step.to_string() })
    }

    fn step_finished(&self) -> Value {
        json!({ "type": "STEP_FINISHED", "stepName": self.step.to_string() })
    }

    fn run_finished(&self, attributes: Object) -> Value {
        let mut part = Map::new();
        part.insert("type".into(), json!("RUN_FINISHED"));
        part.insert("threadId".into(), json!(self.thread_id));
        part.insert("runId".into(), json!(self.run_id));
        part.extend(attributes);
        Value::Object(part)
    }

    fn part(&mut self, part: Value, out: &mut Vec<Value>) {
        if !self.started {
            self.begin(out);
        }
        out.push(part);
    }

    fn tool_call_parts(&mut self, call: &ToolCall) -> Vec<Value> {
        let arguments = Value::Object(call.arguments.clone()).to_string();
        match self.streaming_tool_calls.iter().position(|(id, _)| *id == call.id) {
            None => vec![
                json!({ "type": "TOOL_CALL_START", "toolCallId": call.id, "toolCallName": call.name }),
                json!({ "type": "TOOL_CALL_ARGS", "toolCallId": call.id, "delta": arguments }),
                json!({ "type": "TOOL_CALL_END", "toolCallId": call.id }),
            ],
            Some(index) => {
                let (_, streamed) = self.streaming_tool_calls.remove(index);
                if streamed {
                    vec![json!({ "type": "TOOL_CALL_END", "toolCallId": call.id })]
                } else {
                    vec![
                        json!({ "type": "TOOL_CALL_ARGS", "toolCallId": call.id, "delta": arguments }),
                        json!({ "type": "TOOL_CALL_END", "toolCallId": call.id }),
                    ]
                }
            }
        }
    }

    fn map_event(&mut self, id: &str, kind: &StreamEventKind) -> Vec<Value> {
        match kind {
            StreamEventKind::TextStart { message_id } => {
                vec![json!({ "type": "TEXT_MESSAGE_START", "messageId": message_id, "role": "assistant" })]
            }
            StreamEventKind::TextDelta { message_id, delta } => {
                vec![json!({ "type": "TEXT_MESSAGE_CONTENT", "messageId": message_id, "delta": delta })]
            }
            StreamEventKind::TextEnd { message_id } => {
                vec![json!({ "type": "TEXT_MESSAGE_END", "messageId": message_id })]
            }
            StreamEventKind::ReasoningStart { reasoning_id } => vec![
                json!({ "type": "REASONING_START", "messageId": reasoning_id }),
                json!({ "type": "REASONING_MESSAGE_START", "messageId": reasoning_id, "role": "reasoning" }),
            ],
            StreamEventKind::ReasoningDelta {
                reasoning_id, delta, ..
            } => {
                vec![json!({ "type": "REASONING_MESSAGE_CONTENT", "messageId": reasoning_id, "delta": delta })]
            }
            StreamEventKind::ReasoningEnd { reasoning_id, .. } => vec![
                json!({ "type": "REASONING_MESSAGE_END", "messageId": reasoning_id }),
                json!({ "type": "REASONING_END", "messageId": reasoning_id }),
            ],
            StreamEventKind::ToolInputStart { tool_id, tool_name } => {
                self.streaming_tool_calls.retain(|(existing, _)| existing != tool_id);
                self.streaming_tool_calls.push((tool_id.clone(), false));
                vec![json!({ "type": "TOOL_CALL_START", "toolCallId": tool_id, "toolCallName": tool_name })]
            }
            StreamEventKind::ToolInputDelta { tool_id, delta } => {
                match self
                    .streaming_tool_calls
                    .iter_mut()
                    .find(|(existing, _)| existing == tool_id)
                {
                    Some(entry) => entry.1 = true,
                    None => self.streaming_tool_calls.push((tool_id.clone(), true)),
                }
                vec![json!({ "type": "TOOL_CALL_ARGS", "toolCallId": tool_id, "delta": delta })]
            }
            StreamEventKind::ToolInputError { tool_id, error, .. } => {
                let Some(index) = self
                    .streaming_tool_calls
                    .iter()
                    .position(|(existing, _)| existing == tool_id)
                else {
                    return Vec::new();
                };
                self.streaming_tool_calls.remove(index);
                vec![
                    json!({ "type": "TOOL_CALL_END", "toolCallId": tool_id }),
                    json!({
                        "type": "TOOL_CALL_RESULT",
                        "messageId": id,
                        "toolCallId": tool_id,
                        "content": error,
                        "role": "tool",
                        "metadata": { "error": error },
                    }),
                ]
            }
            StreamEventKind::ToolCall { tool_call } => self.tool_call_parts(tool_call),
            StreamEventKind::ToolResult {
                tool_result,
                successful,
                error,
                denied,
                preliminary,
            } => {
                if *preliminary {
                    return vec![json!({
                        "type": "ACTIVITY_SNAPSHOT",
                        "messageId": tool_result.id,
                        "activityType": "TOOL_OUTPUT",
                        "content": { "toolName": tool_result.name, "output": tool_result.result },
                    })];
                }
                let content = if !*successful {
                    error.clone().unwrap_or_else(|| "The tool call failed.".into())
                } else {
                    match &tool_result.result {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    }
                };
                let mut part = json!({
                    "type": "TOOL_CALL_RESULT",
                    "messageId": tool_result.result_id.clone().unwrap_or_else(|| id.to_owned()),
                    "toolCallId": tool_result.id,
                    "content": content,
                    "role": "tool",
                });
                if !*successful {
                    let mut metadata = Map::new();
                    metadata.insert("error".into(), json!(content));
                    if *denied {
                        metadata.insert("denied".into(), json!(true));
                    }
                    part["metadata"] = Value::Object(metadata);
                }
                vec![part]
            }
            StreamEventKind::Error { code, message, .. } => {
                vec![json!({ "type": "RUN_ERROR", "message": message, "code": code })]
            }
            StreamEventKind::Citation { citation, .. } => {
                let mut value = Map::new();
                value.insert("url".into(), json!(citation.url));
                if let Some(title) = &citation.title {
                    value.insert("title".into(), json!(title));
                }
                vec![json!({ "type": "CUSTOM", "name": "citation", "value": value })]
            }
            StreamEventKind::ProviderTool {
                item_id,
                tool_type,
                data,
                status,
                provider,
            } => vec![json!({
                "type": "CUSTOM",
                "name": "provider-tool",
                "value": { "provider": provider, "itemId": item_id, "type": tool_type, "data": data, "status": status },
            })],
            _ => Vec::new(),
        }
    }
}

fn completion_attributes(
    usage: Option<&TextUsage>,
    reason: Option<&str>,
    provider: Option<&str>,
    model: Option<&str>,
) -> Object {
    let mut attributes = Map::new();
    if let Some(usage) = usage {
        let mut entry = Map::new();
        if let Some(provider) = provider {
            entry.insert("provider".into(), json!(provider));
        }
        if let Some(model) = model {
            entry.insert("model".into(), json!(model));
        }
        entry.insert("inputTokens".into(), json!(usage.input_tokens));
        entry.insert("outputTokens".into(), json!(usage.output_tokens));
        entry.insert("totalTokens".into(), json!(usage.total_tokens()));
        if let Some(tokens) = usage.reasoning_tokens {
            entry.insert("reasoningTokens".into(), json!(tokens));
        }
        if let Some(tokens) = usage.cache_read_input_tokens {
            entry.insert("cachedInputTokens".into(), json!(tokens));
        }
        attributes.insert("usage".into(), json!([entry]));
    }
    if let Some(reason) = reason {
        attributes.insert("metadata".into(), json!({ "finishReason": reason }));
    }
    attributes
}

/// The response as AG-UI events: `AgentUserInteractionProtocol::response()`.
pub(crate) fn event_stream(
    response: StreamableAgentResponse,
    thread_id: Option<String>,
    run_id: Option<String>,
) -> EventStream {
    let run_id = run_id.unwrap_or_else(|| response.invocation_id.clone());
    let conversation_id = response.conversation_id().map(str::to_owned);
    EventStream::channel(move |sse| async move {
        let mut run = Run {
            thread_id,
            run_id,
            conversation_id,
            step: 0,
            started: false,
            errored: false,
            finished: false,
            streaming_tool_calls: Vec::new(),
        };
        let mut usage: Option<TextUsage> = None;
        let mut reason: Option<String> = None;
        let mut provider: Option<String> = None;
        let mut model: Option<String> = None;
        let mut response = response;
        while let Some(event) = response.next().await {
            let mut parts = Vec::new();
            let event = match event {
                Ok(event) => event,
                Err(error) => {
                    if run.finished {
                        return Ok(());
                    }
                    let part = match error.downcast_ref::<crate::error::AiError>() {
                        Some(crate::error::AiError::ApprovalMismatch(message)) => {
                            json!({ "type": "RUN_ERROR", "message": message, "code": "approval_mismatch" })
                        }
                        _ => {
                            tracing::error!(target: "laravel_ai", "{error}");
                            json!({ "type": "RUN_ERROR", "message": "An error occurred." })
                        }
                    };
                    if !run.errored {
                        run.part(part, &mut parts);
                    }
                    for part in parts {
                        sse.send(Event::message(part.to_string())).await?;
                    }
                    return Ok(());
                }
            };
            if run.finished {
                continue;
            }
            match &event.kind {
                StreamEventKind::StreamStart {
                    provider: started_provider,
                    model: started_model,
                    ..
                } => {
                    provider = Some(started_provider.clone());
                    model = Some(started_model.clone());
                    if run.started {
                        parts.push(run.step_finished());
                        let next = run.start_next_step();
                        parts.push(next);
                    } else {
                        run.begin(&mut parts);
                    }
                }
                StreamEventKind::ToolApprovalRequest { approvals } => {
                    if !run.started {
                        run.begin(&mut parts);
                    }
                    parts.push(run.step_finished());
                    let interrupts: Vec<Value> = approvals
                        .iter()
                        .map(|approval| {
                            AgentUserInteraction::interrupt(
                                approval["id"].as_str().unwrap_or_default(),
                                approval["reason"].as_str(),
                                approval["tool"].as_str(),
                                approval["arguments"].as_object().cloned().unwrap_or_default(),
                            )
                        })
                        .collect();
                    let mut attributes = Map::new();
                    attributes.insert(
                        "outcome".into(),
                        json!({ "type": "interrupt", "interrupts": interrupts }),
                    );
                    parts.push(run.run_finished(attributes));
                    run.finished = true;
                }
                StreamEventKind::StreamEnd {
                    reason: end,
                    usage: end_usage,
                    ..
                } => {
                    usage = Some(usage.unwrap_or_default().add(end_usage));
                    reason = Some(end.clone());
                }
                kind => {
                    if matches!(kind, StreamEventKind::Error { .. }) {
                        run.errored = true;
                        run.finished = true;
                    }
                    for part in run.map_event(&event.id, kind) {
                        run.part(part, &mut parts);
                    }
                }
            }
            for part in parts {
                sse.send(Event::message(part.to_string())).await?;
            }
        }
        if run.started && !run.errored && !run.finished {
            sse.send(Event::message(run.step_finished().to_string())).await?;
            let attributes =
                completion_attributes(usage.as_ref(), reason.as_deref(), provider.as_deref(), model.as_deref());
            sse.send(Event::message(run.run_finished(attributes).to_string()))
                .await?;
        }
        Ok(())
    })
    .without_end_event()
    .with_header("Cache-Control", "no-cache, no-transform")
}
