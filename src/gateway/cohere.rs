//! Cohere's v2 Chat API: `CohereGateway::generateTextStep()` and its streaming.

use serde_json::{Map, Value, json};

use super::chat::Flavor;
use super::{
    DEFAULT_ERROR_HANDLING, StepRequest, StepResponse, client, decode_structured_output, json_body, send,
    tool_definitions,
};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall};
use crate::lab::Provider;
use crate::schema::ObjectSchema;

const COHERE: Flavor = Flavor {
    label: "Cohere",
    error_label: "Cohere",
    default_url: Some("https://api.cohere.com/v2"),
    strict_tools: false,
    stream_options: None,
    errors: &DEFAULT_ERROR_HANDLING,
};

fn request(provider: &Provider, timeout: u64) -> laravel::http::client::PendingRequest {
    let url = provider
        .config()
        .url
        .clone()
        .unwrap_or_else(|| "https://api.cohere.com/v2".to_owned());
    let key = provider.config().key.clone().unwrap_or_default();
    client(
        provider,
        url.trim_end_matches('/'),
        vec![("Authorization".into(), format!("Bearer {key}"))],
        timeout,
    )
}

/// `ComposesSchemaInstructions::composeInstructions()`.
pub(crate) fn compose_instructions(instructions: &str, schema: Option<&crate::schema::Properties>) -> String {
    let Some(properties) = schema else {
        return instructions.to_owned();
    };
    let mut out = Vec::new();
    let formatter = serde_json::ser::PrettyFormatter::with_indent(b"    ");
    let mut serializer = serde_json::Serializer::with_formatter(&mut out, formatter);
    serde::Serialize::serialize(&ObjectSchema::new(properties.clone()).to_schema(), &mut serializer).ok();
    let schema_json = String::from_utf8(out).unwrap_or_default().replace('/', "\\/");
    let instruction = format!(
        "You MUST respond EXCLUSIVELY with a JSON object that strictly adheres to the following schema. Do NOT explain or add other content. Validate your response against this schema:\n{schema_json}"
    );
    if instructions.trim().is_empty() {
        instruction
    } else {
        format!("{instructions}\n\n{instruction}")
    }
}

/// `BuildsTextRequests::buildTextRequestBody()`.
fn body(request: &StepRequest) -> laravel::Result<Map<String, Value>> {
    if let Some(tool) = request.tools.provider_tools.first() {
        let class = format!("{tool:?}");
        let class = class.split('(').next().unwrap_or_default().to_owned();
        return Err(
            crate::error::AiError::Unsupported(format!("Cohere does not support [{class}] provider tools.")).into(),
        );
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    let tools: Vec<Value> = tool_definitions(&request.tools)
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
                        "additionalProperties": false,
                    },
                },
            })
        })
        .collect();
    let has_tools = !tools.is_empty();
    if has_tools {
        body.insert("tools".into(), Value::Array(tools));
    }
    let inline_schema = has_tools && request.schema.is_some();
    let mut chat_request = request.clone();
    if inline_schema {
        chat_request.instructions = compose_instructions(&request.instructions, request.schema.as_ref());
    }
    body.insert(
        "messages".into(),
        Value::Array(super::chat::messages(&chat_request, &COHERE)?),
    );
    if let Some(properties) = request.schema.as_ref().filter(|_| !inline_schema) {
        let mut schema = ObjectSchema::new(properties.clone()).to_schema();
        if let Some(schema) = schema.as_object_mut() {
            schema.remove("name");
        }
        body.insert(
            "response_format".into(),
            json!({ "type": "json_object", "json_schema": schema }),
        );
    }
    if let Some(max_tokens) = request.options.max_tokens {
        body.insert("max_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.options.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.options.top_p {
        body.insert("p".into(), json!(top_p));
    }
    if let Some(options) = &request.options.provider_options {
        body.extend(options.clone());
    }
    Ok(body)
}

fn usage_of(usage: &Value) -> TextUsage {
    TextUsage {
        input_tokens: usage["tokens"]["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["tokens"]["output_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: usage["cached_tokens"].as_u64(),
        ..TextUsage::default()
    }
}

fn finish_reason(reason: Option<&str>) -> FinishReason {
    match reason {
        Some("COMPLETE" | "STOP_SEQUENCE") => FinishReason::Stop,
        Some("TOOL_CALL") => FinishReason::ToolCalls,
        Some("MAX_TOKENS") => FinishReason::Length,
        Some("ERROR" | "TIMEOUT") => FinishReason::Error,
        _ => FinishReason::Unknown,
    }
}

fn arguments(text: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(if text.is_empty() { "{}" } else { text })
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// `CohereGateway::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = Value::Object(body(request)?);
    let response = send(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
        self::request(&request.provider, request.timeout)
            .post("/chat")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    let message = &data["message"];
    if !message.is_object() {
        return Err(laravel::Error::msg(format!(
            "Cohere Error: {}",
            message.as_str().unwrap_or("Unknown Cohere error.")
        )));
    }
    let blocks = message["content"].as_array().cloned().unwrap_or_default();
    let text: String = blocks
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect();
    let reasoning: Vec<&str> = blocks
        .iter()
        .filter(|block| block["type"] == "thinking")
        .filter_map(|block| block["thinking"].as_str())
        .filter(|thinking| !thinking.trim().is_empty())
        .collect();
    let tool_calls = message["tool_calls"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|call| {
            let id = call["id"].as_str().unwrap_or_default().to_owned();
            let mut tool_call = ToolCall::new(
                id,
                call["function"]["name"].as_str().unwrap_or_default(),
                arguments(call["function"]["arguments"].as_str().unwrap_or_default()),
            );
            tool_call.result_id = call["id"].as_str().map(str::to_owned);
            tool_call
        })
        .collect();
    Ok(StepResponse {
        structured: request.schema.as_ref().map(|_| decode_structured_output(&text)),
        text,
        tool_calls,
        finish_reason: finish_reason(data["finish_reason"].as_str()),
        usage: usage_of(&data["usage"]),
        meta: Meta::new(request.provider.name(), &request.model),
        replay_blocks: Vec::new(),
        reasoning: reasoning.join("\n\n"),
        continuation_token: None,
    })
}

/// `CohereGateway::generateStreamStep()` and `HandlesTextStreaming::processTextStream()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> super::StepStream {
    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    Box::pin(async_stream::try_stream! {
        let mut body = body(&request)?;
        body.insert("stream".into(), json!(true));
        let body = Value::Object(body);
        let response = super::send_stream(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
            self::request(&request.provider, request.timeout).post("/chat").json(&body)
        })
        .await?;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());
        let message_id = event_id();
        let mut reasoning_id: Option<String> = None;
        let mut text_started = false;
        let mut text = String::new();
        let mut pending: std::collections::BTreeMap<u64, (String, String, String)> = std::collections::BTreeMap::new();
        let mut usage: Option<TextUsage> = None;
        let mut reason: Option<String> = None;

        yield super::StepItem::Event(event(StreamEventKind::StreamStart { provider: provider.clone(), model: request.model.clone(), metadata: None }));

        let mut events = response.events();
        while let Some(sse) = events.next().await {
            let sse = sse?;
            let Ok(data) = serde_json::from_str::<Value>(sse.data()) else { continue };
            let delta = &data["delta"];
            let index = data["index"].as_u64().unwrap_or(0);
            match data["type"].as_str().unwrap_or_default() {
                "content-delta" => {
                    let thinking = delta["message"]["content"]["thinking"].as_str().unwrap_or_default().to_owned();
                    let content = delta["message"]["content"]["text"].as_str().unwrap_or_default().to_owned();
                    if !thinking.is_empty() {
                        if reasoning_id.is_none() {
                            let id = event_id();
                            reasoning_id = Some(id.clone());
                            yield super::StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: id }));
                        }
                        yield super::StepItem::Event(event(StreamEventKind::ReasoningDelta { reasoning_id: reasoning_id.clone().unwrap_or_default(), delta: thinking, summary: None }));
                    }
                    if !content.is_empty() {
                        if let Some(id) = reasoning_id.take() {
                            yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
                        }
                        if !text_started {
                            text_started = true;
                            yield super::StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                        }
                        text.push_str(&content);
                        yield super::StepItem::Event(event(StreamEventKind::TextDelta { message_id: message_id.clone(), delta: content }));
                    }
                }
                "tool-call-start" => {
                    if let Some(id) = reasoning_id.take() {
                        yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
                    }
                    let call = &delta["message"]["tool_calls"];
                    let entry = (
                        call["id"].as_str().unwrap_or_default().to_owned(),
                        call["function"]["name"].as_str().unwrap_or_default().to_owned(),
                        call["function"]["arguments"].as_str().unwrap_or_default().to_owned(),
                    );
                    if !entry.0.is_empty() && !entry.1.is_empty() {
                        yield super::StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: entry.0.clone(), tool_name: entry.1.clone() }));
                        if !entry.2.is_empty() {
                            yield super::StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: entry.0.clone(), delta: entry.2.clone() }));
                        }
                    }
                    pending.insert(index, entry);
                }
                "tool-call-delta" => {
                    if let Some(entry) = pending.get_mut(&index) {
                        let delta = delta["message"]["tool_calls"]["function"]["arguments"].as_str().unwrap_or_default().to_owned();
                        entry.2.push_str(&delta);
                        if !delta.is_empty() && !entry.0.is_empty() && !entry.1.is_empty() {
                            yield super::StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: entry.0.clone(), delta }));
                        }
                    }
                }
                "message-end" => {
                    if let Some(error) = delta["error"].as_str().filter(|error| !error.is_empty()) {
                        yield super::StepItem::Event(event(StreamEventKind::Error {
                            code: delta["finish_reason"].as_str().unwrap_or("error").to_lowercase(),
                            message: error.to_owned(),
                            recoverable: false,
                            metadata: None,
                            usage: None,
                        }));
                        yield super::StepItem::Done(None);
                        return;
                    }
                    reason = delta["finish_reason"].as_str().map(str::to_owned);
                    usage = Some(usage_of(&delta["usage"]));
                }
                _ => {}
            }
        }
        if let Some(id) = reasoning_id.take() {
            yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
        }
        if text_started {
            yield super::StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
        }
        let finish = finish_reason(reason.as_deref());
        let mut tool_calls = Vec::new();
        for (id, name, raw) in pending.into_values() {
            let mut call = ToolCall::new(id.clone(), name, arguments(&raw));
            call.result_id = (!id.is_empty()).then_some(id);
            tool_calls.push(call.clone());
            // `wasCutOff()`: a call cut off by the token limit isn't announced.
            let complete = raw.is_empty() || serde_json::from_str::<Value>(&raw).is_ok();
            if finish == FinishReason::Length && !complete {
                continue;
            }
            yield super::StepItem::Event(event(StreamEventKind::ToolCall { tool_call: call }));
        }
        yield super::StepItem::Done(Some(StepResponse {
            structured: request.schema.as_ref().map(|_| decode_structured_output(&text)),
            text,
            tool_calls,
            finish_reason: finish,
            usage: usage.unwrap_or_default(),
            meta: Meta::new(&provider, &request.model),
            replay_blocks: Vec::new(),
            reasoning: String::new(),
            continuation_token: None,
        }));
    })
}
