//! Ollama: `OllamaGateway`, the `api/chat` API with NDJSON streaming, and `api/embed`.

use serde_json::{Map, Value, json};

use super::completions;
use super::{
    DEFAULT_ERROR_HANDLING, StepItem, StepRequest, StepResponse, StepStream, client, json_body, send, send_stream,
    tool_definitions,
};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall, Usage};
use crate::error::AiError;
use crate::files::{File, FileKind, FileSource};
use crate::lab::Provider;
use crate::messages::Message;

/// `CreatesOllamaClient::client()`: the key is optional.
fn request(provider: &Provider, timeout: u64) -> laravel::http::client::PendingRequest {
    let url = provider
        .config()
        .url
        .clone()
        .unwrap_or_else(|| "http://localhost:11434".to_owned());
    let mut headers = Vec::new();
    if let Some(key) = provider.config().key.as_deref().filter(|key| completions::filled(key)) {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    client(provider, url.trim_end_matches('/'), headers, timeout)
}

/// `MapsAttachments::mapAttachments()`: base64 images.
async fn attachment(file: File) -> laravel::Result<Value> {
    if file.kind == FileKind::Image {
        match &file.source {
            FileSource::Base64 { data } => return Ok(json!(data)),
            FileSource::Local { .. } | FileSource::Stored { .. } => {
                return Ok(json!(completions::content_and_mime(&file).await?.0));
            }
            FileSource::Remote { .. } => {
                return Err(AiError::InvalidArgument(
                    "Ollama does not support remote image URLs. Use a local or base64 image instead.".into(),
                )
                .into());
            }
            FileSource::Provider { .. } => {}
        }
    }
    Err(AiError::InvalidArgument(
        "Ollama does not support document attachments. Only image attachments are supported.".into(),
    )
    .into())
}

/// `MapsMessages::mapMessagesToChat()`.
fn messages(request: &StepRequest, instructions: &str, parts: Vec<Vec<Value>>) -> Vec<Value> {
    let mut chat = Vec::new();
    if completions::filled(instructions) {
        chat.push(json!({ "role": "system", "content": instructions }));
    }
    for (message, images) in request.messages.iter().zip(parts) {
        match message {
            Message::User { content, attachments } => {
                if attachments.is_empty() {
                    chat.push(json!({ "role": "user", "content": content }));
                } else {
                    chat.push(json!({ "role": "user", "content": content, "images": images }));
                }
            }
            Message::Assistant {
                content, tool_calls, ..
            } => {
                let mut assistant = json!({ "role": "assistant", "content": content });
                if !tool_calls.is_empty() {
                    assistant["tool_calls"] = Value::Array(
                        tool_calls
                            .iter()
                            .map(|call| json!({ "function": { "name": call.name, "arguments": call.arguments } }))
                            .collect(),
                    );
                }
                chat.push(assistant);
            }
            Message::ToolResult { tool_results } => {
                for result in tool_results {
                    chat.push(json!({ "role": "tool", "tool_name": result.name, "content": result.text() }));
                }
            }
        }
    }
    chat
}

/// `MapsTools::mapTools()`.
fn tools(request: &StepRequest) -> laravel::Result<Vec<Value>> {
    if let Some(tool) = request.tools.provider_tools.first() {
        return Err(AiError::Unsupported(format!(
            "Ollama does not support [{}] provider tools.",
            completions::provider_tool_class(tool)
        ))
        .into());
    }
    Ok(tool_definitions(&request.tools)
        .into_iter()
        .map(|tool| {
            let schema = tool.schema.unwrap_or_else(|| json!({}));
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": {
                        "type": "object",
                        "properties": schema.get("properties").cloned().unwrap_or_else(|| json!({})),
                        "required": schema.get("required").cloned().unwrap_or_else(|| json!([])),
                    },
                },
            })
        })
        .collect())
}

/// `BuildsTextRequests::buildChatRequestBody()`.
async fn body(request: &StepRequest, stream: bool) -> laravel::Result<Map<String, Value>> {
    let schema = completions::schema_of(request);
    let instructions = super::cohere::compose_instructions(&request.instructions, schema);
    let parts = completions::attachment_parts(request, |file| attachment(file.clone())).await?;
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("messages".into(), Value::Array(messages(request, &instructions, parts)));
    body.insert("stream".into(), json!(stream));
    let tools = tools(request)?;
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(properties) = schema {
        body.insert(
            "format".into(),
            crate::schema::ObjectSchema::new(properties.clone()).to_schema(),
        );
    }
    let mut options = Map::new();
    if let Some(temperature) = request.options.temperature {
        options.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.options.top_p {
        options.insert("top_p".into(), json!(top_p));
    }
    if let Some(max_tokens) = request.options.max_tokens {
        options.insert("num_predict".into(), json!(max_tokens));
    }
    let mut provider_options = request.options.provider_options.clone().unwrap_or_default();
    // Hoist keys that belong at the top level; a schema-driven format already on the body wins.
    for key in ["format", "keep_alive", "think", "logprobs", "top_logprobs"] {
        if let Some(value) = provider_options.remove(key)
            && body.get(key).is_none_or(Value::is_null)
        {
            body.insert(key.into(), value);
        }
    }
    options.extend(provider_options);
    if !options.is_empty() {
        body.insert("options".into(), Value::Object(options));
    }
    Ok(body)
}

/// `validateTextResponse()`.
fn validate(data: &Value) -> laravel::Result<()> {
    if completions::is_empty(data) || !data["error"].is_null() {
        let error = if data["error"].is_null() {
            "Unknown Ollama error.".to_owned()
        } else {
            completions::php_string(&data["error"])
        };
        return Err(AiError::Provider(format!("Ollama Error: {error}")).into());
    }
    Ok(())
}

/// `mapToolCall()`: arguments as an object or a JSON string.
fn tool_call(call: &Value) -> ToolCall {
    let id = call["id"]
        .as_str()
        .map_or_else(|| laravel::str::uuid7().to_string().to_lowercase(), str::to_owned);
    let arguments = match &call["function"]["arguments"] {
        Value::Object(arguments) => arguments.clone(),
        Value::Array(items) if items.is_empty() => Map::new(),
        Value::Null => Map::new(),
        Value::String(arguments) => completions::parse_arguments(arguments),
        _ => Map::new(),
    };
    let mut tool_call = ToolCall::new(id, call["function"]["name"].as_str().unwrap_or_default(), arguments);
    tool_call.result_id = call["id"].as_str().map(str::to_owned);
    tool_call
}

/// `extractUsage()`.
fn usage(data: &Value) -> TextUsage {
    TextUsage {
        cache_read_input_tokens: data["prompt_eval_cached_count"].as_u64(),
        ..TextUsage::new(
            data["prompt_eval_count"].as_u64().unwrap_or(0),
            data["eval_count"].as_u64().unwrap_or(0),
        )
    }
}

/// `extractFinishReason()`.
fn finish_reason(data: &Value) -> FinishReason {
    match data["done_reason"].as_str().unwrap_or_default() {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        _ => FinishReason::Unknown,
    }
}

/// `OllamaGateway::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = Value::Object(body(request, false).await?);
    let response = send(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
        self::request(&request.provider, request.timeout)
            .post("api/chat")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    validate(&data)?;
    let message = &data["message"];
    let text = message["content"].as_str().unwrap_or_default().to_owned();
    let tool_calls: Vec<ToolCall> = message["tool_calls"]
        .as_array()
        .map(|calls| calls.iter().map(tool_call).collect())
        .unwrap_or_default();
    Ok(StepResponse {
        finish_reason: if tool_calls.is_empty() {
            finish_reason(&data)
        } else {
            FinishReason::ToolCalls
        },
        tool_calls,
        usage: usage(&data),
        meta: Meta::new(request.provider.name(), data["model"].as_str().unwrap_or_default()),
        structured: completions::structured(request, &text),
        reasoning: completions::php_string(&message["thinking"]),
        text,
        ..StepResponse::default()
    })
}

/// `OllamaGateway::generateStreamStep()` and `HandlesTextStreaming::processTextStream()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> StepStream {
    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    Box::pin(async_stream::try_stream! {
        let body = Value::Object(body(&request, true).await?);
        let client = self::request(&request.provider, request.timeout);
        let response = send_stream(request.provider.name(), &DEFAULT_ERROR_HANDLING, || client.clone().post("api/chat").json(&body)).await?;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());

        let message_id = event_id();
        let mut reasoning_id: Option<String> = None;
        let mut started = false;
        let mut text_started = false;
        let mut text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut usage_of: Option<TextUsage> = None;
        let mut last = json!({});

        // `parseNdjsonStream()`: one JSON object per line.
        let mut chunks = response.chunks();
        let mut buffer: Vec<u8> = Vec::new();
        let mut lines: std::collections::VecDeque<Value> = std::collections::VecDeque::new();
        let mut finished = false;
        'read: loop {
            while let Some(data) = lines.pop_front() {
                let data = if data.is_object() { data } else { json!({}) };
                if !data["error"].is_null() {
                    let error = &data["error"];
                    let (code, message) = if error.is_object() || error.is_array() {
                        (
                            if error["code"].is_null() { "unknown_error".to_owned() } else { completions::php_string(&error["code"]) },
                            error["message"].as_str().unwrap_or("Unknown error").to_owned(),
                        )
                    } else {
                        ("unknown_error".to_owned(), completions::php_string(error))
                    };
                    yield StepItem::Event(event(StreamEventKind::Error { code, message, recoverable: false, metadata: None, usage: None }));
                    yield StepItem::Done(None);
                    return;
                }
                if !started {
                    started = true;
                    yield StepItem::Event(event(StreamEventKind::StreamStart {
                        provider: provider.clone(),
                        model: data["model"].as_str().unwrap_or(&request.model).to_owned(),
                        metadata: None,
                    }));
                }
                let thinking = completions::php_string(&data["message"]["thinking"]);
                let content = completions::php_string(&data["message"]["content"]);
                if !thinking.is_empty() {
                    if reasoning_id.is_none() {
                        let id = event_id();
                        reasoning_id = Some(id.clone());
                        yield StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: id }));
                    }
                    yield StepItem::Event(event(StreamEventKind::ReasoningDelta { reasoning_id: reasoning_id.clone().unwrap_or_default(), delta: thinking, summary: None }));
                }
                let has_calls = data["message"]["tool_calls"].as_array().is_some_and(|calls| !calls.is_empty())
                    || data["message"]["tool_calls"].as_object().is_some_and(|calls| !calls.is_empty());
                if (!content.is_empty() || has_calls) && let Some(id) = reasoning_id.take() {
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
                for call in data["message"]["tool_calls"].as_array().cloned().unwrap_or_default() {
                    if call["function"].is_object() || call["function"].is_array() {
                        tool_calls.push(tool_call(&call));
                    }
                }
                if !data["prompt_eval_count"].is_null() || !data["eval_count"].is_null() {
                    usage_of = Some(usage(&data));
                }
                if data["done"].as_bool().unwrap_or(false) {
                    last = data;
                    break 'read;
                }
            }
            if finished {
                break;
            }
            match chunks.next().await {
                Some(chunk) => {
                    buffer.extend_from_slice(&chunk?);
                    while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
                        let line: Vec<u8> = buffer.drain(..=position).collect();
                        let line = String::from_utf8_lossy(&line);
                        let line = line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        if let Ok(data) = serde_json::from_str::<Value>(line)
                            && !data.is_null()
                        {
                            lines.push_back(data);
                        }
                    }
                }
                None => {
                    finished = true;
                    let rest = String::from_utf8_lossy(&buffer).trim().to_owned();
                    if !rest.is_empty()
                        && let Ok(data) = serde_json::from_str::<Value>(&rest)
                        && !data.is_null()
                    {
                        lines.push_back(data);
                    }
                }
            }
        }
        if let Some(id) = reasoning_id.take() {
            yield StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
        }
        if text_started {
            yield StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
        }
        for call in &tool_calls {
            yield StepItem::Event(event(StreamEventKind::ToolCall { tool_call: call.clone() }));
        }
        yield StepItem::Done(Some(StepResponse {
            structured: completions::structured(&request, &text),
            text,
            finish_reason: if tool_calls.is_empty() { finish_reason(&last) } else { FinishReason::ToolCalls },
            tool_calls,
            usage: usage_of.unwrap_or_default(),
            meta: Meta::new(&provider, last["model"].as_str().unwrap_or(&request.model)),
            ..StepResponse::default()
        }));
    })
}

/// `OllamaGateway::generateEmbeddings()`: `api/embed`.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<crate::embeddings::EmbeddingsResponse> {
    let mut body = options.clone();
    if !model.is_empty() && model != "0" {
        body.insert("model".into(), json!(model));
    }
    if !inputs.is_empty() {
        body.insert("input".into(), completions::embedding_inputs(inputs));
    }
    if dimensions > 0 {
        body.insert("dimensions".into(), json!(dimensions));
    }
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(request(provider, timeout), headers)
            .post("api/embed")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    validate(&data)?;
    Ok(crate::embeddings::EmbeddingsResponse {
        embeddings: data["embeddings"]
            .as_array()
            .map(|vectors| vectors.iter().map(completions::vector).collect())
            .unwrap_or_default(),
        usage: Usage::new(data["prompt_eval_count"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}
