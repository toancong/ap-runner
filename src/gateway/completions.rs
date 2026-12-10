//! The Chat Completions concerns that DeepSeek, Groq, Mistral and OpenRouter each override in
//! PHP: their clients, message and tool mapping, `PerformsChatCompletionSteps` and their
//! `HandlesTextStreaming::processTextStream()`.

use std::future::Future;

use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::{
    ErrorHandling, StepItem, StepRequest, StepResponse, StepStream, TextGenerationOptions, client,
    decode_structured_output, json_body, send, send_stream, tool_definitions,
};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall, UrlCitation};
use crate::files::{File, FileKind, FileSource};
use crate::lab::Provider;
use crate::messages::Message;
use crate::schema::{ObjectSchema, Properties};

/// How a provider's Chat Completions gateway differs.
pub(crate) struct Dialect {
    /// The provider's name in errors, such as `DeepSeek`.
    pub label: &'static str,
    /// The default base URL.
    pub default_url: &'static str,
    /// The error handling: `HandlesFailoverErrors`.
    pub errors: &'static ErrorHandling,
    /// `extractUsage()`.
    pub usage: fn(&Value) -> TextUsage,
    /// `extractFinishReason()`.
    pub finish_reason: fn(&str) -> FinishReason,
    /// `processTextStream()`.
    pub stream: StreamRules,
}

/// How a provider's `processTextStream()` differs.
pub(crate) struct StreamRules {
    /// The reasoning text of a delta.
    pub reasoning: fn(&Value) -> String,
    /// The text of a delta.
    pub content: fn(&Value) -> String,
    /// Whether a delta's text or tool calls end the reasoning before its own reasoning is read
    /// (DeepSeek).
    pub end_reasoning_first: bool,
    /// Whether `executed_tools` end the reasoning and stream provider tool events (Groq).
    pub executed_tools: bool,
    /// Whether an `error` finish reason ends the stream, reasoning details merge, and URL
    /// citations stream (OpenRouter).
    pub openrouter: bool,
    /// The replay blocks of the streamed step.
    pub replay: Replay,
}

/// What a streamed step replays.
pub(crate) enum Replay {
    /// Nothing.
    None,
    /// `[['type' => 'reasoning', 'reasoning_content' => ...]]` (DeepSeek).
    ReasoningContent,
    /// The merged `reasoning_details` (OpenRouter).
    ReasoningDetails,
}

/// `Create{Provider}Client::client()`: a bearer key, the configured or default base URL and the
/// configured headers, and OpenRouter's attribution headers.
pub(crate) fn request(provider: &Provider, dialect: &Dialect, timeout: u64) -> laravel::http::client::PendingRequest {
    let url = provider
        .config()
        .url
        .clone()
        .unwrap_or_else(|| dialect.default_url.to_owned());
    client(
        provider,
        url.trim_end_matches('/'),
        bearer_headers(provider, dialect.label == "OpenRouter"),
        timeout,
    )
}

/// The `Authorization` header, with OpenRouter's `HTTP-Referer` and `X-OpenRouter-Title`.
pub(crate) fn bearer_headers(provider: &Provider, openrouter: bool) -> Vec<(String, String)> {
    let key = provider.config().key.clone().unwrap_or_default();
    let mut headers = vec![("Authorization".to_owned(), format!("Bearer {key}"))];
    if openrouter {
        for (option, header) in [("http_referer", "HTTP-Referer"), ("x_title", "X-OpenRouter-Title")] {
            if let Some(value) = provider
                .config()
                .get(option)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
            {
                headers.push((header.to_owned(), value.to_owned()));
            }
        }
    }
    headers
}

/// Adds headers to a request.
pub(crate) fn with_headers(
    mut request: laravel::http::client::PendingRequest,
    headers: &[(String, String)],
) -> laravel::http::client::PendingRequest {
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request
}

/// PHP's `filled()` for a string.
pub(crate) fn filled(text: &str) -> bool {
    !text.trim().is_empty()
}

/// The schema when it has properties: PHP's `filled($schema)`.
pub(crate) fn schema_of(request: &StepRequest) -> Option<&Properties> {
    request.schema.as_ref().filter(|properties| !properties.is_empty())
}

/// A value cast to a string as PHP's `(string)` does for scalars.
pub(crate) fn php_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "1".into(),
        Value::Bool(false) | Value::Null => String::new(),
        Value::Number(number) => number.to_string(),
        _ => "Array".into(),
    }
}

/// `json_encode()`: slashes and non-ASCII escaped, as PHP writes them by default.
pub(crate) fn php_json(value: &Value) -> String {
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

/// `MapsChatCompletionTools::mapToolChoice()`, or `auto`.
pub(crate) fn tool_choice(options: &TextGenerationOptions) -> Value {
    match &options.tool_choice {
        None => json!("auto"),
        Some(choice) => match choice.mode() {
            "tool" => json!({ "type": "function", "function": { "name": choice.tool_name() } }),
            mode => json!(mode),
        },
    }
}

/// `MapsChatCompletionTools::mapTool()` for each function tool.
pub(crate) fn functions(request: &StepRequest, strict_tools: bool) -> Vec<Value> {
    tool_definitions(&request.tools)
        .into_iter()
        .map(|tool| {
            let schema = tool.schema.unwrap_or_else(|| json!({}));
            let mut definition = json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": {
                        "type": "object",
                        "properties": schema.get("properties").cloned().unwrap_or_else(|| json!({})),
                        "required": schema.get("required").cloned().unwrap_or_else(|| json!([])),
                        "additionalProperties": false,
                    },
                },
            });
            if tool.strict && strict_tools {
                definition["function"]["strict"] = json!(true);
            }
            definition
        })
        .collect()
}

/// The provider tool's class name, for `does not support [X] provider tools.`
pub(crate) fn provider_tool_class(tool: &crate::provider_tools::ProviderTool) -> &'static str {
    use crate::provider_tools::ProviderTool;
    match tool {
        ProviderTool::WebSearch(_) => "WebSearch",
        ProviderTool::WebFetch(_) => "WebFetch",
        ProviderTool::CodeExecution(_) => "CodeExecution",
        ProviderTool::FileSearch(_) => "FileSearch",
        ProviderTool::ToolSearch(_) => "ToolSearch",
    }
}

/// `MapsChatCompletionTools::mapProviderTool()`: `{Label} does not support [X] provider tools.`
pub(crate) fn reject_provider_tools(request: &StepRequest, label: &str) -> laravel::Result<()> {
    match request.tools.provider_tools.first() {
        Some(tool) => Err(crate::error::AiError::Unsupported(format!(
            "{label} does not support [{}] provider tools.",
            provider_tool_class(tool)
        ))
        .into()),
        None => Ok(()),
    }
}

/// `buildResponseFormat()` with a JSON schema.
pub(crate) fn json_schema_format(properties: &Properties, strict: bool) -> Value {
    let mut schema = ObjectSchema::new(properties.clone()).strict(strict).to_schema();
    let name = schema
        .as_object_mut()
        .and_then(|schema| schema.remove("name"))
        .and_then(|name| name.as_str().map(str::to_owned))
        .unwrap_or_else(|| "schema_definition".to_owned());
    json!({ "type": "json_schema", "json_schema": { "name": name, "schema": schema, "strict": strict } })
}

/// `max_tokens` (or `max_completion_tokens`), `temperature`, `top_p` and the provider options.
pub(crate) fn apply_options(body: &mut Map<String, Value>, options: &TextGenerationOptions, max_tokens_key: &str) {
    if let Some(max_tokens) = options.max_tokens {
        body.insert(max_tokens_key.into(), json!(max_tokens));
    }
    if let Some(temperature) = options.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = options.top_p {
        body.insert("top_p".into(), json!(top_p));
    }
    if let Some(provider_options) = &options.provider_options {
        for (key, value) in provider_options {
            body.insert(key.clone(), value.clone());
        }
    }
}

/// The PHP class of a file, such as `Laravel\Ai\Files\LocalAudio`.
pub(crate) fn class_name(file: &File) -> String {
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

/// A local or stored file's content and `mimeType()`.
pub(crate) async fn content_and_mime(file: &File) -> laravel::Result<(String, Option<String>)> {
    use base64::Engine;
    let content = file.content().await?;
    let mime = file.mime_type(Some(&content));
    Ok((base64::engine::general_purpose::STANDARD.encode(&content), mime))
}

/// The `image_url` part of a base64, remote, local or stored image, as every Chat Completions
/// `mapAttachments()` maps it, or `None` for any other file.
pub(crate) async fn image_part(file: &File) -> laravel::Result<Option<Value>> {
    if file.kind != FileKind::Image {
        return Ok(None);
    }
    let url = match &file.source {
        FileSource::Base64 { data } => format!("data:{};base64,{data}", file.mime.as_deref().unwrap_or_default()),
        FileSource::Remote { url } => url.clone(),
        FileSource::Local { .. } | FileSource::Stored { .. } => {
            let (data, mime) = content_and_mime(file).await?;
            format!("data:{};base64,{data}", mime.as_deref().unwrap_or("image/png"))
        }
        FileSource::Provider { .. } => return Ok(None),
    };
    Ok(Some(json!({ "type": "image_url", "image_url": { "url": url } })))
}

/// Each message's attachments mapped by the provider's `mapAttachments()`, in order.
pub(crate) async fn attachment_parts<T, F, Fut>(request: &StepRequest, map: F) -> laravel::Result<Vec<Vec<T>>>
where
    F: Fn(&File) -> Fut,
    Fut: Future<Output = laravel::Result<T>>,
{
    let mut parts = Vec::new();
    for message in &request.messages {
        let mut mapped = Vec::new();
        if let Message::User { attachments, .. } = message {
            for file in attachments {
                mapped.push(map(file).await?);
            }
        }
        parts.push(mapped);
    }
    Ok(parts)
}

/// `MapsChatCompletionMessages::mapReasoningReplay()`: the reasoning block without its type.
pub(crate) fn reasoning_replay(blocks: &[Value]) -> Map<String, Value> {
    blocks
        .iter()
        .find(|block| block["type"] == "reasoning")
        .and_then(Value::as_object)
        .map(|block| {
            block
                .iter()
                .filter(|(key, _)| key.as_str() != "type")
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// `MapsChatCompletionMessages::mapMessagesToChat()`, with the attachments already mapped,
/// the provider's reasoning replay, and OpenRouter's `reasoning_details`.
pub(crate) fn chat_messages(
    request: &StepRequest,
    instructions: &str,
    parts: Vec<Vec<Value>>,
    replay: fn(&[Value]) -> Map<String, Value>,
    reasoning_details: bool,
) -> Vec<Value> {
    let mut chat = Vec::new();
    if filled(instructions) {
        chat.push(json!({ "role": "system", "content": instructions }));
    }
    for (message, parts) in request.messages.iter().zip(parts) {
        match message {
            Message::User { content, attachments } => {
                if attachments.is_empty() {
                    chat.push(json!({ "role": "user", "content": content }));
                } else {
                    let mut content = vec![json!({ "type": "text", "text": content })];
                    content.extend(parts);
                    chat.push(json!({ "role": "user", "content": content }));
                }
            }
            Message::Assistant {
                content,
                tool_calls,
                replay_blocks,
                ..
            } => {
                let mut assistant = Map::new();
                assistant.insert("role".into(), json!("assistant"));
                if filled(content) {
                    assistant.insert("content".into(), json!(content));
                }
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|call| {
                            let arguments = if call.arguments.is_empty() {
                                "{}".to_owned()
                            } else {
                                php_json(&Value::Object(call.arguments.clone()))
                            };
                            json!({
                                "id": call.result_id.clone().unwrap_or_else(|| call.id.clone()),
                                "type": "function",
                                "function": { "name": call.name, "arguments": arguments },
                            })
                        })
                        .collect();
                    assistant.insert("tool_calls".into(), Value::Array(calls));
                    for (key, value) in replay(replay_blocks) {
                        assistant.insert(key, value);
                    }
                    if reasoning_details && !replay_blocks.is_empty() {
                        assistant.insert("reasoning_details".into(), Value::Array(replay_blocks.clone()));
                    }
                }
                chat.push(Value::Object(assistant));
            }
            Message::ToolResult { tool_results } => {
                for result in tool_results {
                    chat.push(json!({
                        "role": "tool",
                        "tool_call_id": result.result_id.clone().unwrap_or_else(|| result.id.clone()),
                        "content": result.text(),
                    }));
                }
            }
        }
    }
    chat
}

/// `json_decode($arguments ?? '{}', true) ?? []`.
pub(crate) fn parse_arguments(arguments: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(if arguments.is_empty() { "{}" } else { arguments })
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// The tool calls of a Chat Completions message.
pub(crate) fn tool_calls_of(message: &Value) -> Vec<ToolCall> {
    message["tool_calls"]
        .as_array()
        .map(|calls| {
            calls
                .iter()
                .map(|call| {
                    let mut tool_call = ToolCall::new(
                        call["id"].as_str().unwrap_or_default(),
                        call["function"]["name"].as_str().unwrap_or_default(),
                        parse_arguments(call["function"]["arguments"].as_str().unwrap_or("{}")),
                    );
                    tool_call.result_id = call["id"].as_str().map(str::to_owned);
                    tool_call
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The OpenAI-compatible `extractUsage()`.
pub(crate) fn usage(data: &Value) -> TextUsage {
    let usage = &data["usage"];
    TextUsage {
        input_tokens: usage["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: usage["prompt_tokens_details"]["cached_tokens"].as_u64(),
        cache_write_input_tokens: None,
        reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"].as_u64(),
    }
}

/// The OpenAI-compatible `extractFinishReason()`.
pub(crate) fn finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    }
}

/// Whether a response is empty: PHP's `! $data`.
pub(crate) fn is_empty(data: &Value) -> bool {
    match data {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Bool(flag) => !flag,
        Value::String(text) => text.is_empty() || text == "0",
        Value::Number(number) => number.as_f64() == Some(0.0),
    }
}

/// `validateTextResponse()`: `{Label} Error: [type] message`.
pub(crate) fn validate(data: &Value, label: &str, unknown: &str) -> laravel::Result<()> {
    if is_empty(data) || !data["error"].is_null() {
        return Err(crate::error::AiError::Provider(format!(
            "{label} Error: [{}] {}",
            data["error"]["type"].as_str().unwrap_or("unknown"),
            data["error"]["message"].as_str().unwrap_or(unknown)
        ))
        .into());
    }
    Ok(())
}

/// `decodeStructuredOutput()` for a structured step.
pub(crate) fn structured(request: &StepRequest, text: &str) -> Option<Map<String, Value>> {
    schema_of(request).map(|_| decode_structured_output(text))
}

/// `PerformsChatCompletionSteps::generateTextStep()`.
pub(crate) async fn generate_step(
    request: &StepRequest,
    dialect: &Dialect,
    body: Map<String, Value>,
    validate: fn(&Value, &str) -> laravel::Result<()>,
    parse: fn(&Value, &StepRequest) -> StepResponse,
) -> laravel::Result<StepResponse> {
    let body = Value::Object(body);
    let response = send(request.provider.name(), dialect.errors, || {
        self::request(&request.provider, dialect, request.timeout)
            .post("chat/completions")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    validate(&data, request.provider.name())?;
    Ok(parse(&data, request))
}

/// A tool call being streamed: its `index` key, ID, name and arguments.
struct PendingCall {
    key: String,
    id: String,
    name: String,
    arguments: String,
}

/// PHP's array key of a tool call delta's `index`.
fn index_key(index: &Value) -> String {
    match index {
        Value::Null => String::new(),
        other => php_string(other),
    }
}

/// An error code as PHP passes it to the `Error` event.
fn error_code(code: &Value, default: &str) -> String {
    match code {
        Value::Null => default.to_owned(),
        other => php_string(other),
    }
}

/// `mergeReasoningDetails()`.
fn merge_reasoning_details(merged: &mut std::collections::BTreeMap<i64, Value>, details: &Value) {
    for detail in details.as_array().cloned().unwrap_or_default() {
        let index = detail["index"]
            .as_i64()
            .unwrap_or_else(|| i64::try_from(merged.len()).unwrap_or(i64::MAX));
        let Some(existing) = merged.get_mut(&index) else {
            merged.insert(index, detail);
            continue;
        };
        if let (Value::Object(existing), Value::Object(detail)) = (existing, detail) {
            for (key, value) in detail {
                if matches!(key.as_str(), "text" | "summary" | "data")
                    && let Some(fragment) = value.as_str()
                {
                    let joined = format!(
                        "{}{fragment}",
                        existing.get(&key).and_then(Value::as_str).unwrap_or_default()
                    );
                    existing.insert(key, json!(joined));
                } else if !value.is_null() {
                    existing.insert(key, value);
                }
            }
        }
    }
}

/// `reasoningTextIn()`.
pub(crate) fn reasoning_text_in(details: &Value) -> String {
    details
        .as_array()
        .map(|details| {
            details
                .iter()
                .map(|detail| {
                    let text = if detail["text"].is_null() {
                        &detail["summary"]
                    } else {
                        &detail["text"]
                    };
                    php_string(text)
                })
                .collect()
        })
        .unwrap_or_default()
}

/// A URL citation of an annotation: `new UrlCitation(...)`.
pub(crate) fn url_citation(annotation: &Value) -> UrlCitation {
    let citation = &annotation["url_citation"];
    let index = |value: &Value| {
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
    };
    UrlCitation {
        url: citation["url"].as_str().unwrap_or_default().to_owned(),
        title: citation["title"].as_str().map(str::to_owned),
        start_index: index(&citation["start_index"]),
        end_index: index(&citation["end_index"]),
    }
}

/// `generateStreamStep()` with the provider's `processTextStream()`.
pub(crate) fn stream(
    request: StepRequest,
    invocation_id: String,
    dialect: &'static Dialect,
    body: BoxFuture<'static, laravel::Result<Map<String, Value>>>,
) -> StepStream {
    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    Box::pin(async_stream::try_stream! {
        let mut body = body.await?;
        body.insert("stream".into(), json!(true));
        body.insert("stream_options".into(), json!({ "include_usage": true }));
        let body = Value::Object(body);
        let client = self::request(&request.provider, dialect, request.timeout);
        let response = send_stream(request.provider.name(), dialect.errors, || client.clone().post("chat/completions").json(&body)).await?;
        let rules = &dialect.stream;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());

        let message_id = event_id();
        let mut reasoning_id: Option<String> = None;
        let mut started = false;
        let mut text_started = false;
        let mut text = String::new();
        let mut reasoning_text = String::new();
        let mut details: std::collections::BTreeMap<i64, Value> = std::collections::BTreeMap::new();
        let mut pending: Vec<PendingCall> = Vec::new();
        let mut usage: Option<TextUsage> = None;
        let mut finish: Option<String> = None;
        let mut model = request.model.clone();

        let mut events = response.events();
        while let Some(sse) = events.next().await {
            let sse = sse?;
            if sse.data().trim() == "[DONE]" {
                break;
            }
            let Ok(data) = serde_json::from_str::<Value>(sse.data().trim()) else { continue };
            if !data.is_object() {
                continue;
            }
            if !data["error"].is_null() {
                yield StepItem::Event(event(StreamEventKind::Error {
                    code: error_code(&data["error"]["code"], "unknown_error"),
                    message: data["error"]["message"].as_str().unwrap_or("Unknown error").to_owned(),
                    recoverable: false,
                    metadata: None,
                    usage: None,
                }));
                yield StepItem::Done(None);
                return;
            }
            let choice = &data["choices"][0];
            if is_empty(choice) {
                if !data["usage"].is_null() {
                    usage = Some((dialect.usage)(&data));
                }
                continue;
            }
            let delta = &choice["delta"];
            if rules.openrouter && choice["finish_reason"] == "error" {
                let error = &choice["error"];
                yield StepItem::Event(event(StreamEventKind::Error {
                    code: error_code(&error["code"], "provider_error"),
                    message: error["message"].as_str().unwrap_or("An upstream provider error occurred.").to_owned(),
                    recoverable: false,
                    metadata: None,
                    usage: None,
                }));
                yield StepItem::Done(None);
                return;
            }
            if !started {
                started = true;
                model = data["model"].as_str().unwrap_or(&request.model).to_owned();
                yield StepItem::Event(event(StreamEventKind::StreamStart { provider: provider.clone(), model: model.clone(), metadata: None }));
            }
            if rules.openrouter {
                merge_reasoning_details(&mut details, &delta["reasoning_details"]);
            }
            let content = (rules.content)(delta);
            let ends_reasoning = !content.is_empty()
                || !delta["tool_calls"].is_null()
                || (rules.executed_tools && !delta["executed_tools"].is_null());
            if rules.end_reasoning_first && ends_reasoning && let Some(id) = reasoning_id.take() {
                yield StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
            }
            let reasoning = (rules.reasoning)(delta);
            if !reasoning.is_empty() {
                reasoning_text.push_str(&reasoning);
                if reasoning_id.is_none() {
                    let id = event_id();
                    reasoning_id = Some(id.clone());
                    yield StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: id }));
                }
                yield StepItem::Event(event(StreamEventKind::ReasoningDelta {
                    reasoning_id: reasoning_id.clone().unwrap_or_default(),
                    delta: reasoning,
                    summary: None,
                }));
            }
            if !rules.end_reasoning_first && ends_reasoning && let Some(id) = reasoning_id.take() {
                yield StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
            }
            if !content.is_empty() {
                if !text_started {
                    text_started = true;
                    yield StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                }
                text.push_str(&content);
                yield StepItem::Event(event(StreamEventKind::TextDelta { message_id: message_id.clone(), delta: content }));
            }
            if rules.executed_tools {
                for tool in delta["executed_tools"].as_array().cloned().unwrap_or_default() {
                    let tool_type = if tool["name"].is_null() { &tool["type"] } else { &tool["name"] };
                    yield StepItem::Event(event(StreamEventKind::ProviderTool {
                        item_id: php_string(&tool["index"]),
                        tool_type: php_string(tool_type),
                        status: if tool["output"].is_null() { "in_progress" } else { "completed" }.to_owned(),
                        provider: provider.clone(),
                        data: tool,
                    }));
                }
            }
            for call in delta["tool_calls"].as_array().cloned().unwrap_or_default() {
                let key = index_key(&call["index"]);
                let position = match pending.iter().position(|pending| pending.key == key) {
                    Some(position) => position,
                    None => {
                        pending.push(PendingCall {
                            key,
                            id: call["id"].as_str().unwrap_or_default().to_owned(),
                            name: call["function"]["name"].as_str().unwrap_or_default().to_owned(),
                            arguments: String::new(),
                        });
                        let added = pending.last().expect("a call was just added");
                        if filled(&added.id) && filled(&added.name) {
                            yield StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: added.id.clone(), tool_name: added.name.clone() }));
                        }
                        pending.len() - 1
                    }
                };
                if !call["function"]["arguments"].is_null() {
                    let arguments = php_string(&call["function"]["arguments"]);
                    let current = &mut pending[position];
                    current.arguments.push_str(&arguments);
                    if !arguments.is_empty() && filled(&current.id) && filled(&current.name) {
                        yield StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: current.id.clone(), delta: arguments }));
                    }
                }
            }
            if rules.openrouter {
                for annotation in delta["annotations"].as_array().cloned().unwrap_or_default() {
                    if annotation["type"] == "url_citation" {
                        yield StepItem::Event(event(StreamEventKind::Citation { message_id: message_id.clone(), citation: url_citation(&annotation) }));
                    }
                }
            }
            if let Some(reason) = choice["finish_reason"].as_str() {
                finish = Some(reason.to_owned());
            }
            if !data["usage"].is_null() {
                usage = Some((dialect.usage)(&data));
            }
        }
        if let Some(id) = reasoning_id.take() {
            yield StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
        }
        if text_started {
            yield StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
        }
        let mut tool_calls = Vec::new();
        if !pending.is_empty() && finish.as_deref() == Some("tool_calls") {
            for call in &pending {
                let mut tool_call = ToolCall::new(call.id.clone(), call.name.clone(), parse_arguments(&call.arguments));
                tool_call.result_id = Some(call.id.clone());
                yield StepItem::Event(event(StreamEventKind::ToolCall { tool_call: tool_call.clone() }));
                tool_calls.push(tool_call);
            }
        }
        let replay_blocks = match rules.replay {
            Replay::None => Vec::new(),
            Replay::ReasoningContent if filled(&reasoning_text) => vec![json!({ "type": "reasoning", "reasoning_content": reasoning_text })],
            Replay::ReasoningContent => Vec::new(),
            Replay::ReasoningDetails => details.into_values().collect(),
        };
        yield StepItem::Done(Some(StepResponse {
            structured: structured(&request, &text),
            text,
            tool_calls,
            finish_reason: (dialect.finish_reason)(finish.as_deref().unwrap_or_default()),
            usage: usage.unwrap_or_default(),
            meta: Meta::new(&provider, &model),
            replay_blocks,
            ..StepResponse::default()
        }));
    })
}

/// A delta's `content` as most providers stream it.
pub(crate) fn plain_content(delta: &Value) -> String {
    delta["content"].as_str().unwrap_or_default().to_owned()
}

/// The inputs of an embeddings request.
pub(crate) fn embedding_inputs(inputs: &[crate::embeddings::EmbeddingInput]) -> Value {
    Value::Array(
        inputs
            .iter()
            .map(|input| match input {
                crate::embeddings::EmbeddingInput::Text(text) => json!(text),
                crate::embeddings::EmbeddingInput::File(file) => file.to_array(),
            })
            .collect(),
    )
}

/// `(new Collection($data['data'] ?? []))->pluck('embedding')->all()`.
pub(crate) fn plucked_embeddings(data: &Value) -> Vec<Vec<f64>> {
    data["data"]
        .as_array()
        .map(|items| items.iter().map(|item| vector(&item["embedding"])).collect())
        .unwrap_or_default()
}

/// A vector of numbers.
pub(crate) fn vector(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .map(|values| values.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}
