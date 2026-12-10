//! Anthropic's Messages API: `Laravel\Ai\Gateway\Anthropic\AnthropicGateway`.

use serde_json::{Map, Value, json};

use super::{
    DEFAULT_ERROR_HANDLING, StepRequest, StepResponse, client, decode_structured_output, json_body, send,
    tool_definitions,
};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall};
use crate::lab::Provider;
use crate::messages::Message;
use crate::schema::ObjectSchema;

const STRUCTURED_TOOL: &str = "output_structured_data";

pub(crate) fn request(provider: &Provider, timeout: u64) -> laravel::http::client::PendingRequest {
    let config = provider.config();
    let url = config
        .url
        .clone()
        .unwrap_or_else(|| "https://api.anthropic.com/v1".to_owned());
    let version = config
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("2023-06-01")
        .to_owned();
    client(
        provider,
        &url,
        vec![
            ("x-api-key".into(), config.key.clone().unwrap_or_default()),
            ("anthropic-version".into(), version),
        ],
        timeout,
    )
}

/// `supportsNativeStructuredOutput`: `use_native_structured_output`, `true` by default.
fn native_structured_output(provider: &Provider) -> bool {
    provider
        .config()
        .get("use_native_structured_output")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

/// `supportsSamplingParameters`: `^claude-(3-|(opus|sonnet|haiku)-4(-[0-6])?(-\d{8})?$)`.
fn supports_sampling(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("claude-") else {
        return false;
    };
    if rest.starts_with("3-") {
        return true;
    }
    let Some(tail) = ["opus-4", "sonnet-4", "haiku-4"]
        .iter()
        .find_map(|family| rest.strip_prefix(family))
    else {
        return false;
    };
    if tail.is_empty() {
        return true;
    }
    let Some(tail) = tail.strip_prefix('-') else {
        return false;
    };
    let minor = |part: &str| part.len() == 1 && ('0'..='6').contains(&part.chars().next().unwrap_or('x'));
    let date = |part: &str| part.len() == 8 && part.bytes().all(|byte| byte.is_ascii_digit());
    match tail.split('-').collect::<Vec<_>>().as_slice() {
        [part] => minor(part) || date(part),
        [first, second] => minor(first) && date(second),
        _ => false,
    }
}

/// `MapsAttachments::mapAttachments()`, for a file whose local or stored content was inlined.
fn attachment(file: &crate::files::File) -> Value {
    use base64::Engine;

    use crate::files::{FileKind, FileSource};
    let mut part = match (&file.kind, &file.source) {
        (FileKind::Image, FileSource::Provider { id }) => {
            json!({ "type": "image", "source": { "type": "file", "file_id": id } })
        }
        (FileKind::Image, FileSource::Remote { url }) => {
            json!({ "type": "image", "source": { "type": "url", "url": url } })
        }
        (FileKind::Image, _) => json!({
            "type": "image",
            "source": { "type": "base64", "media_type": file.mime, "data": file.base64().unwrap_or_default() },
        }),
        (_, FileSource::Provider { id }) => json!({ "type": "document", "source": { "type": "file", "file_id": id } }),
        (_, FileSource::Remote { url }) => json!({ "type": "document", "source": { "type": "url", "url": url } }),
        (_, _) => {
            // `documentSource()`: PDFs as base64, text as plain text.
            let data = file.base64().unwrap_or_default();
            let raw = base64::engine::general_purpose::STANDARD
                .decode(data)
                .unwrap_or_default();
            if file.mime.as_deref() == Some("application/pdf") || raw.starts_with(b"%PDF-") {
                json!({ "type": "document", "source": { "type": "base64", "media_type": "application/pdf", "data": data } })
            } else {
                json!({
                    "type": "document",
                    "source": { "type": "text", "media_type": "text/plain", "data": String::from_utf8_lossy(&raw) },
                })
            }
        }
    };
    if part["type"] == "document"
        && let Some(name) = file.name.as_ref().filter(|name| !name.is_empty())
    {
        part["title"] = json!(name);
    }
    for (key, value) in &file.provider_options {
        if part.get(key).is_none() {
            part[key] = value.clone();
        }
    }
    part
}

fn messages(request: &StepRequest) -> Vec<Value> {
    let mut mapped = Vec::new();
    for message in &request.messages {
        match message {
            Message::User { content, attachments } => {
                let mut parts: Vec<Value> = attachments.iter().map(attachment).collect();
                parts.push(json!({ "type": "text", "text": content }));
                mapped.push(json!({ "role": "user", "content": parts }));
            }
            Message::Assistant {
                content,
                tool_calls,
                replay_blocks,
                replay_blocks_provider,
            } => {
                if !replay_blocks.is_empty() && replay_blocks_provider.as_deref() == Some("anthropic") {
                    mapped.push(json!({ "role": "assistant", "content": replay_blocks }));
                    continue;
                }
                let mut blocks = Vec::new();
                if !content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": content }));
                }
                for call in tool_calls {
                    blocks.push(json!({
                        "type": "tool_use",
                        "id": call.id,
                        "name": call.name,
                        "input": Value::Object(call.arguments.clone()),
                    }));
                }
                if !blocks.is_empty() {
                    mapped.push(json!({ "role": "assistant", "content": blocks }));
                }
            }
            Message::ToolResult { tool_results } => {
                let content: Vec<Value> = tool_results
                    .iter()
                    .map(|result| {
                        let mut block = json!({
                            "type": "tool_result",
                            "tool_use_id": result.id,
                            "content": super::openai::result_text(&result.result),
                        });
                        if result.failed {
                            block["is_error"] = json!(true);
                        }
                        block
                    })
                    .collect();
                mapped.push(json!({ "role": "user", "content": content }));
            }
        }
    }
    mapped
}

fn body(request: &StepRequest) -> Value {
    let native = native_structured_output(&request.provider);
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("messages".into(), Value::Array(messages(request)));
    body.insert("max_tokens".into(), json!(request.options.max_tokens.unwrap_or(64_000)));
    if !request.instructions.is_empty() {
        body.insert("system".into(), json!(request.instructions));
    }

    let mut tools: Vec<Value> = tool_definitions(&request.tools)
        .into_iter()
        .map(|tool| {
            let strict = tool.strict && native;
            let mut input_schema = json!({ "type": "object", "properties": {} });
            if let Some(schema) = tool.schema {
                let schema = if strict { sanitize(schema) } else { schema };
                input_schema["properties"] = schema.get("properties").cloned().unwrap_or_else(|| json!({}));
                input_schema["required"] = schema.get("required").cloned().unwrap_or_else(|| json!([]));
            }
            let mut definition =
                json!({ "name": tool.name, "description": tool.description, "input_schema": input_schema });
            if strict {
                definition["strict"] = json!(true);
                definition["input_schema"]["additionalProperties"] = json!(false);
            }
            if tool.defer {
                definition["defer_loading"] = json!(true);
            }
            definition
        })
        .chain(crate::provider_tools::definitions(&request.provider, &request.tools).unwrap_or_default())
        .collect();
    let has_tools = !tools.is_empty();

    if let Some(properties) = &request.schema {
        let schema = ObjectSchema::new(properties.clone()).to_schema();
        if native {
            body.insert(
                "output_config".into(),
                json!({ "format": { "type": "json_schema", "schema": sanitize(schema) } }),
            );
            if has_tools {
                body.insert("tools".into(), Value::Array(tools));
                body.insert("tool_choice".into(), resolve_tool_choice(false, has_tools, request));
            }
        } else {
            tools.push(json!({
                "name": STRUCTURED_TOOL,
                "description": "Output the structured data matching the required schema.",
                "input_schema": {
                    "type": "object",
                    "properties": schema.get("properties").cloned().unwrap_or_else(|| json!({})),
                    "required": schema.get("required").cloned().unwrap_or_else(|| json!([])),
                },
            }));
            let choice = resolve_tool_choice(true, has_tools, request);
            body.insert("tools".into(), Value::Array(tools));
            body.insert("tool_choice".into(), choice);
        }
    } else if has_tools {
        body.insert("tools".into(), Value::Array(tools));
        body.insert("tool_choice".into(), resolve_tool_choice(false, has_tools, request));
    }

    if supports_sampling(&request.model) {
        if let Some(temperature) = request.options.temperature {
            body.insert("temperature".into(), json!(temperature));
        } else if let Some(top_p) = request.options.top_p {
            body.insert("top_p".into(), json!(top_p));
        }
    }
    if let Some(options) = &request.options.provider_options {
        for (key, value) in options {
            body.insert(key.clone(), value.clone());
        }
    }
    apply_prompt_cache_breakpoints(&mut body, request);
    Value::Object(body)
}

/// `applyPromptCacheBreakpoints()`: `cache_control` on the last system block and on the last
/// tool that isn't deferred.
fn apply_prompt_cache_breakpoints(body: &mut Map<String, Value>, request: &StepRequest) {
    let cache_control = |ttl: &Option<String>| match ttl {
        Some(ttl) if !ttl.is_empty() => json!({ "type": "ephemeral", "ttl": ttl }),
        _ => json!({ "type": "ephemeral" }),
    };
    if let (Some(system), Some(cache)) = (body.get_mut("system"), &request.options.cache_instructions) {
        if let Value::String(text) = system {
            *system = json!([{ "type": "text", "text": text }]);
        }
        if let Some(last) = system.as_array_mut().and_then(|blocks| blocks.last_mut()) {
            last["cache_control"] = cache_control(&cache.ttl);
        }
    }
    if let (Some(Value::Array(tools)), Some(cache)) = (body.get_mut("tools"), &request.options.cache_tool_definitions)
        && let Some(last) = tools.iter_mut().rev().find(|tool| tool["defer_loading"] != json!(true))
    {
        last["cache_control"] = cache_control(&cache.ttl);
    }
}

/// Generates one step: `AnthropicGateway::generateTextStep`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    validate(request)?;
    let body = body(request);
    let response = send(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
        self::request(&request.provider, request.timeout)
            .post("messages")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    Ok(parse(&data, request))
}

/// `textSeparator()`: a blank line between text before and after a tool, unless one side has it.
fn text_separator(before: &str, after: &str) -> &'static str {
    if before.ends_with('\n') || after.starts_with('\n') {
        ""
    } else {
        "\n\n"
    }
}

fn is_provider_tool_result_block(kind: &str) -> bool {
    kind.ends_with("_tool_result")
}

fn is_tool_block(kind: &str) -> bool {
    kind == "server_tool_use" || is_provider_tool_result_block(kind)
}

/// Streams one step: `HandlesTextStreaming::processTextStream()` over the Messages API's
/// server-sent events.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> super::StepStream {
    use futures_util::StreamExt;

    use crate::data::UrlCitation;
    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    async_stream::try_stream! {
        validate(&request)?;
        let mut body = body(&request);
        body["stream"] = json!(true);
        let response = super::send_stream(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
            self::request(&request.provider, request.timeout).post("messages").json(&body)
        })
        .await?;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());

        let message_id = event_id();
        let mut reasoning_id = String::new();
        let mut stream_started = false;
        let mut text_started = false;
        let mut reasoning_started = false;
        let mut block_type = String::new();
        let mut block_index: usize = 0;
        let mut block_text = String::new();
        let mut thinking = String::new();
        let mut signature = String::new();
        let mut server_tool_input = String::new();
        let mut tool_calls: Vec<(String, String, String)> = Vec::new();
        let mut incomplete: Vec<(StreamEvent, String)> = Vec::new();
        let mut content: std::collections::BTreeMap<usize, Value> = std::collections::BTreeMap::new();
        let mut after_tool = false;
        let mut last_text = String::new();
        let mut message_usage = Map::new();
        let mut usage: Option<Value> = None;
        let mut stop_reason = String::new();
        let mut model = request.model.clone();
        let mut cited: Vec<String> = Vec::new();

        let mut events = response.events();
        while let Some(sse) = events.next().await {
            let sse = sse?;
            let Ok(data) = serde_json::from_str::<Value>(sse.data()) else { continue };
            let kind = data["type"].as_str().unwrap_or_default().to_owned();

            if kind == "error" {
                let usage = usage
                    .clone()
                    .or_else(|| (!message_usage.is_empty()).then(|| Value::Object(message_usage.clone())))
                    .map(|usage| usage_from(&usage));
                yield super::StepItem::Event(event(StreamEventKind::Error {
                    code: data["error"]["type"].as_str().unwrap_or("unknown_error").to_owned(),
                    message: data["error"]["message"].as_str().unwrap_or("Unknown error").to_owned(),
                    recoverable: false,
                    metadata: None,
                    usage,
                }));
                yield super::StepItem::Done(None);
                return;
            }
            if kind == "message_start" && !stream_started {
                stream_started = true;
                message_usage = data["message"]["usage"].as_object().cloned().unwrap_or_default();
                model = data["message"]["model"].as_str().unwrap_or(&request.model).to_owned();
                yield super::StepItem::Event(event(StreamEventKind::StreamStart {
                    provider: provider.clone(),
                    model: model.clone(),
                    metadata: None,
                }));
                continue;
            }
            if kind == "content_block_start" {
                let block = &data["content_block"];
                block_type = block["type"].as_str().unwrap_or_default().to_owned();
                block_index = data["index"].as_u64().map_or(content.len(), |index| index as usize);
                if is_tool_block(&block_type) {
                    after_tool = true;
                }
                match block_type.as_str() {
                    "text" => {
                        block_text.clear();
                        if !text_started {
                            text_started = true;
                            yield super::StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                        }
                    }
                    "thinking" => {
                        thinking.clear();
                        signature.clear();
                        if !reasoning_started {
                            reasoning_started = true;
                            reasoning_id = event_id();
                            yield super::StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                        }
                    }
                    "tool_use" => {
                        let id = block["id"].as_str().unwrap_or_default().to_owned();
                        let name = block["name"].as_str().unwrap_or_default().to_owned();
                        tool_calls.push((id.clone(), name.clone(), String::new()));
                        if !id.is_empty() && !name.is_empty() {
                            yield super::StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: id, tool_name: name }));
                        }
                    }
                    "server_tool_use" => {
                        server_tool_input.clear();
                        yield super::StepItem::Event(event(StreamEventKind::ProviderTool {
                            item_id: block["id"].as_str().unwrap_or_default().to_owned(),
                            tool_type: block_type.clone(),
                            data: block.clone(),
                            status: "started".to_owned(),
                            provider: provider.clone(),
                        }));
                    }
                    other if is_provider_tool_result_block(other) => {
                        let fetched = &block["content"];
                        if other == "web_fetch_tool_result"
                            && fetched["type"] == "web_fetch_result"
                            && let Some(url) = fetched["url"].as_str().filter(|url| !url.is_empty())
                            && !cited.iter().any(|cited| cited == url)
                        {
                            cited.push(url.to_owned());
                            yield super::StepItem::Event(event(StreamEventKind::Citation {
                                message_id: message_id.clone(),
                                citation: UrlCitation {
                                    url: url.to_owned(),
                                    title: fetched["content"]["title"].as_str().map(str::to_owned),
                                    start_index: None,
                                    end_index: None,
                                },
                            }));
                        }
                        yield super::StepItem::Event(event(StreamEventKind::ProviderTool {
                            item_id: block["tool_use_id"].as_str().or_else(|| block["id"].as_str()).unwrap_or_default().to_owned(),
                            tool_type: block_type.clone(),
                            data: block.clone(),
                            status: "result_received".to_owned(),
                            provider: provider.clone(),
                        }));
                    }
                    _ => {}
                }
                if block.is_object() {
                    content.insert(block_index, block.clone());
                }
                continue;
            }
            if kind == "content_block_delta" {
                let delta = &data["delta"];
                match delta["type"].as_str().unwrap_or_default() {
                    "text_delta" => {
                        let text = delta["text"].as_str().unwrap_or_default().to_owned();
                        if !text.is_empty() {
                            let separator = if after_tool && !last_text.is_empty() { text_separator(&last_text, &text) } else { "" };
                            after_tool = false;
                            last_text = text.clone();
                            if !text_started {
                                text_started = true;
                                yield super::StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                            }
                            block_text.push_str(&text);
                            yield super::StepItem::Event(event(StreamEventKind::TextDelta {
                                message_id: message_id.clone(),
                                delta: format!("{separator}{text}"),
                            }));
                        }
                    }
                    "thinking_delta" => {
                        let text = delta["thinking"].as_str().unwrap_or_default().to_owned();
                        if !text.is_empty() {
                            if !reasoning_started {
                                reasoning_started = true;
                                reasoning_id = event_id();
                                yield super::StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                            }
                            thinking.push_str(&text);
                            yield super::StepItem::Event(event(StreamEventKind::ReasoningDelta {
                                reasoning_id: reasoning_id.clone(),
                                delta: text,
                                summary: None,
                            }));
                        }
                    }
                    "signature_delta" => signature.push_str(delta["signature"].as_str().unwrap_or_default()),
                    "citations_delta" if block_type == "text" => {
                        let citation = &delta["citation"];
                        if citation["type"] == "web_search_result_location" {
                            let url = citation["url"].as_str().unwrap_or_default().to_owned();
                            if !cited.contains(&url) {
                                cited.push(url.clone());
                                yield super::StepItem::Event(event(StreamEventKind::Citation {
                                    message_id: message_id.clone(),
                                    citation: UrlCitation {
                                        url,
                                        title: citation["title"].as_str().map(str::to_owned),
                                        start_index: None,
                                        end_index: None,
                                    },
                                }));
                            }
                        }
                    }
                    "input_json_delta" => {
                        let partial = delta["partial_json"].as_str().unwrap_or_default().to_owned();
                        if block_type == "tool_use" {
                            if let Some(call) = tool_calls.last_mut() {
                                call.2.push_str(&partial);
                                if !partial.is_empty() && !call.0.is_empty() && !call.1.is_empty() {
                                    yield super::StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: call.0.clone(), delta: partial }));
                                }
                            }
                        } else if block_type == "server_tool_use" {
                            server_tool_input.push_str(&partial);
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if kind == "content_block_stop" {
                match block_type.as_str() {
                    "text" => {
                        if let Some(block) = content.get_mut(&block_index) {
                            block["text"] = json!(block_text);
                        }
                    }
                    "thinking" if reasoning_started => {
                        if let Some(block) = content.get_mut(&block_index) {
                            block["thinking"] = json!(thinking);
                            block["signature"] = json!(signature);
                        }
                        yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd {
                            reasoning_id: std::mem::take(&mut reasoning_id),
                            summary: None,
                        }));
                        reasoning_started = false;
                    }
                    "tool_use" => {
                        if let Some(call) = tool_calls.last() {
                            let arguments = serde_json::from_str::<Map<String, Value>>(if call.2.is_empty() { "{}" } else { &call.2 }).unwrap_or_default();
                            let index = data["index"].as_u64().map_or(block_index, |index| index as usize);
                            if let Some(block) = content.get_mut(&index) {
                                block["input"] = Value::Object(arguments.clone());
                            }
                            let mut tool_call = ToolCall::new(call.0.clone(), call.1.clone(), arguments);
                            tool_call.result_id = Some(call.0.clone());
                            let streamed = event(StreamEventKind::ToolCall { tool_call });
                            if call.2.is_empty() || serde_json::from_str::<Value>(&call.2).is_ok() {
                                yield super::StepItem::Event(streamed);
                            } else {
                                incomplete.push((streamed, call.2.clone()));
                            }
                        }
                    }
                    "server_tool_use" => {
                        let index = data["index"].as_u64().map_or(block_index, |index| index as usize);
                        if !server_tool_input.is_empty()
                            && let Some(block) = content.get_mut(&index)
                        {
                            block["input"] = serde_json::from_str(&server_tool_input).unwrap_or_else(|_| json!({}));
                        }
                        let block = content.get(&index).cloned().unwrap_or_else(|| json!({}));
                        yield super::StepItem::Event(event(StreamEventKind::ProviderTool {
                            item_id: block["id"].as_str().unwrap_or_default().to_owned(),
                            tool_type: block_type.clone(),
                            data: block,
                            status: "completed".to_owned(),
                            provider: provider.clone(),
                        }));
                    }
                    _ => {}
                }
                block_type.clear();
                continue;
            }
            if kind == "message_delta" {
                stop_reason = data["delta"]["stop_reason"].as_str().unwrap_or_default().to_owned();
                let mut merged = message_usage.clone();
                if let Some(delta) = data["usage"].as_object() {
                    for (key, value) in delta {
                        merged.insert(key.clone(), value.clone());
                    }
                }
                usage = Some(Value::Object(merged));
            }
        }

        if text_started {
            yield super::StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
        }
        let data = json!({
            "content": content.into_values().collect::<Vec<_>>(),
            "usage": usage.unwrap_or_else(|| json!({ "input_tokens": 0, "output_tokens": 0 })),
            "stop_reason": stop_reason,
            "model": model,
        });
        let parsed = parse(&data, &request);
        for (streamed, input) in incomplete {
            // `wasCutOff()`: a call cut off by the length limit is left for the loop to report.
            let cut_off = parsed.finish_reason == FinishReason::Length && !(input.is_empty() || serde_json::from_str::<Value>(&input).is_ok());
            if !cut_off {
                yield super::StepItem::Event(streamed);
            }
        }
        yield super::StepItem::Done(Some(parsed));
    }
    .boxed()
}

/// The usage of an Anthropic `usage` object.
fn usage_from(usage: &Value) -> TextUsage {
    let cache_read = usage["cache_read_input_tokens"].as_u64();
    let cache_write = usage["cache_creation_input_tokens"].as_u64();
    TextUsage {
        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0) + cache_read.unwrap_or(0) + cache_write.unwrap_or(0),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: cache_read,
        cache_write_input_tokens: cache_write,
        reasoning_tokens: usage["output_tokens_details"]["thinking_tokens"].as_u64(),
    }
}

fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let content = data["content"].as_array().cloned().unwrap_or_default();
    let text: String = content
        .iter()
        .filter(|block| block["type"] == "text")
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("");
    let reasoning: String = content
        .iter()
        .filter(|block| block["type"] == "thinking")
        .filter_map(|block| block["thinking"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    let all_calls: Vec<ToolCall> = content
        .iter()
        .filter(|block| block["type"] == "tool_use")
        .map(|block| {
            ToolCall::new(
                block["id"].as_str().unwrap_or_default(),
                block["name"].as_str().unwrap_or_default(),
                block["input"].as_object().cloned().unwrap_or_default(),
            )
        })
        .collect();
    let structured_call = all_calls.iter().find(|call| call.name == STRUCTURED_TOOL).cloned();
    let tool_calls: Vec<ToolCall> = all_calls
        .into_iter()
        .filter(|call| call.name != STRUCTURED_TOOL)
        .collect();

    let structured = if request.schema.is_some() || structured_call.is_some() {
        let mut data = structured_call.map(|call| call.arguments).unwrap_or_default();
        if data.is_empty() && !text.is_empty() {
            data = decode_structured_output(&text);
        }
        Some(data)
    } else {
        None
    };

    let usage = usage_from(&data["usage"]);

    let mut finish_reason = match data["stop_reason"].as_str().unwrap_or_default() {
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        "tool_use" => FinishReason::ToolCalls,
        "pause_turn" => FinishReason::Continue,
        "max_tokens" | "model_context_window_exceeded" => FinishReason::Length,
        "refusal" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    };
    // Only the structured output "tool" was called: the answer is complete.
    if finish_reason == FinishReason::ToolCalls && tool_calls.is_empty() {
        finish_reason = FinishReason::Stop;
    }

    StepResponse {
        text,
        tool_calls,
        finish_reason,
        usage,
        meta: Meta::new(
            request.provider.name(),
            data["model"].as_str().unwrap_or(&request.model),
        ),
        structured,
        replay_blocks: content,
        reasoning,
        continuation_token: None,
    }
}

const NUMERIC_KEYWORDS: [&str; 5] = [
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
];
const REJECTED_KEYWORDS: [&str; 38] = [
    "minimum",
    "exclusiveMinimum",
    "maximum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "maxItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "prefixItems",
    "unevaluatedItems",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "propertyNames",
    "dependentRequired",
    "dependentSchemas",
    "unevaluatedProperties",
    "not",
    "if",
    "then",
    "else",
    "examples",
    "deprecated",
    "readOnly",
    "writeOnly",
    "contentEncoding",
    "contentMediaType",
    "contentSchema",
    "$schema",
    "$id",
    "$anchor",
    "$comment",
    "$dynamicRef",
];
const SUPPORTED_FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

/// `AnthropicSchemaSanitizer::sanitize`: moves the constraints Anthropic's native structured
/// output rejects into the description.
pub(crate) fn sanitize(schema: Value) -> Value {
    match schema {
        Value::Object(map) => node(map),
        other => other,
    }
}

fn node(schema: Map<String, Value>) -> Value {
    let mut schema = match expand_union_type(schema) {
        Value::Object(map) => map,
        other => return other,
    };
    let mut notes: Vec<String> = Vec::new();

    if let Some(min_items) = schema.get("minItems").and_then(Value::as_u64)
        && min_items > 1
    {
        notes.push(format!("Must contain at least {min_items} items."));
        schema.insert("minItems".into(), json!(1));
    }
    if let Some(format) = schema.get("format").and_then(Value::as_str).map(str::to_owned)
        && !SUPPORTED_FORMATS.contains(&format.as_str())
    {
        notes.push(format!("Format: {format}."));
        schema.remove("format");
    }
    if let Some(members) = schema.get("enum").cloned() {
        let supported = members
            .as_array()
            .is_some_and(|members| members.iter().all(|member| !member.is_array() && !member.is_object()));
        if !supported {
            notes.push(format!("Must be one of: {members}."));
            schema.remove("enum");
        }
    }
    if schema.contains_key("additionalProperties") {
        schema.insert("additionalProperties".into(), json!(false));
    }
    if let Some(Value::Array(one_of)) = schema.remove("oneOf") {
        let mut any_of = schema
            .remove("anyOf")
            .and_then(|value| value.as_array().cloned())
            .unwrap_or_default();
        any_of.extend(one_of);
        schema.insert("anyOf".into(), Value::Array(any_of));
    }
    for keyword in REJECTED_KEYWORDS.iter().chain(["$dynamicAnchor", "$vocabulary"].iter()) {
        if let Some(value) = schema.remove(*keyword)
            && let Some(note) = note(keyword, &value)
        {
            notes.push(note);
        }
    }

    if !notes.is_empty() {
        let mut description = schema
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
        if !description.is_empty() && !description.ends_with(['.', '!', '?', ':', ';']) {
            description.push('.');
        }
        schema.insert(
            "description".into(),
            json!(format!("{description} {}", notes.join(" ")).trim()),
        );
    }

    for keyword in ["properties", "$defs", "definitions"] {
        if let Some(Value::Object(children)) = schema.get_mut(keyword) {
            for child in children.values_mut() {
                *child = sanitize(child.take());
            }
        }
    }
    for keyword in ["anyOf", "allOf"] {
        if let Some(Value::Array(children)) = schema.get_mut(keyword) {
            for child in children.iter_mut() {
                *child = sanitize(child.take());
            }
        }
    }
    if let Some(items) = schema.get_mut("items") {
        *items = match items.take() {
            Value::Array(list) => Value::Array(list.into_iter().map(sanitize).collect()),
            other => sanitize(other),
        };
    }
    Value::Object(schema)
}

fn expand_union_type(mut schema: Map<String, Value>) -> Value {
    let Some(Value::Array(types)) = schema.get("type").cloned() else {
        return Value::Object(schema);
    };
    let mut unique: Vec<String> = Vec::new();
    for kind in types.iter().filter_map(Value::as_str) {
        if !unique.iter().any(|existing| existing == kind) {
            unique.push(kind.to_owned());
        }
    }
    if unique.len() == 1 {
        schema.insert("type".into(), json!(unique[0]));
        return Value::Object(schema);
    }
    let description = schema.remove("description");
    schema.remove("type");
    let branches: Vec<Value> = unique
        .iter()
        .map(|kind| {
            if kind == "null" {
                json!({ "type": "null" })
            } else {
                let mut branch = schema.clone();
                branch.insert("type".into(), json!(kind));
                // `['type' => $type, ...$schema]`: the type comes first.
                let mut ordered = Map::new();
                ordered.insert("type".into(), json!(kind));
                ordered.extend(branch.into_iter().filter(|(key, _)| key != "type"));
                Value::Object(ordered)
            }
        })
        .collect();
    let mut expanded = Map::new();
    expanded.insert("anyOf".into(), Value::Array(branches));
    if let Some(description) = description.filter(|description| !description.is_null()) {
        expanded.insert("description".into(), description);
    }
    Value::Object(expanded)
}

fn note(keyword: &str, value: &Value) -> Option<String> {
    if NUMERIC_KEYWORDS.contains(&keyword) && !value.is_number() {
        return None;
    }
    let text = match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    let characters = |value: &Value| {
        let count = value.as_u64().unwrap_or(0);
        format!("{text} {}", if count == 1 { "character" } else { "characters" })
    };
    Some(match keyword {
        "minimum" => format!("Must be at least {text}."),
        "exclusiveMinimum" => format!("Must be greater than {text}."),
        "maximum" => format!("Must be at most {text}."),
        "exclusiveMaximum" => format!("Must be less than {text}."),
        "multipleOf" => format!("Must be a multiple of {text}."),
        "minLength" => format!("Must be at least {}.", characters(value)),
        "maxLength" => format!("Must be at most {}.", characters(value)),
        "pattern" => format!("Must match the pattern {text}."),
        "maxItems" => format!("Must contain at most {text} items."),
        "minContains" => format!("Must contain at least {text} matching items."),
        "maxContains" => format!("Must contain at most {text} matching items."),
        "uniqueItems" if value == &Value::Bool(true) => "All items must be unique.".to_owned(),
        "minProperties" => format!("Must have at least {text} properties."),
        "maxProperties" => format!("Must have at most {text} properties."),
        _ => return None,
    })
}

fn thinking(request: &StepRequest) -> bool {
    request
        .options
        .provider_options
        .as_ref()
        .is_some_and(|options| options.contains_key("thinking"))
}

/// `resolveToolChoice()`.
fn resolve_tool_choice(structured: bool, has_tools: bool, request: &StepRequest) -> Value {
    if structured {
        if thinking(request) {
            return json!({ "type": "auto" });
        }
        return if has_tools {
            json!({ "type": "any" })
        } else {
            json!({ "type": "tool", "name": STRUCTURED_TOOL })
        };
    }
    match request.options.tool_choice.as_ref() {
        None => json!({ "type": "auto" }),
        Some(choice) => match choice.mode() {
            "none" => json!({ "type": "none" }),
            "required" => json!({ "type": "any" }),
            "tool" => json!({ "type": "tool", "name": choice.tool_name() }),
            _ => json!({ "type": "auto" }),
        },
    }
}

/// `resolveToolChoice()`'s refusal: Anthropic can't force a tool while thinking.
pub(crate) fn validate(request: &StepRequest) -> laravel::Result<()> {
    let options = &request.options;
    crate::prompt_cache::ensure_valid_order(
        options.cache_instructions.as_ref(),
        options.cache_tool_definitions.as_ref(),
    )?;
    let automatic_ttl = options
        .provider_options
        .as_ref()
        .and_then(|options| options.get("cache_control"))
        .and_then(|cache| cache.get("ttl"))
        .and_then(Value::as_str);
    if automatic_ttl == Some("1h")
        && (options
            .cache_instructions
            .as_ref()
            .is_some_and(|cache| cache.ttl.as_deref() != Some("1h"))
            || options
                .cache_tool_definitions
                .as_ref()
                .is_some_and(|cache| cache.ttl.as_deref() != Some("1h")))
    {
        return Err(crate::error::AiError::InvalidArgument(
            "A one-hour automatic cache requires all explicit cache breakpoints to also use a one-hour TTL.".into(),
        )
        .into());
    }
    if thinking(request)
        && request
            .options
            .tool_choice
            .as_ref()
            .is_some_and(crate::tool_choice::ToolChoice::forces_a_call)
    {
        return Err(crate::error::AiError::InvalidArgument(
            "Anthropic cannot force tool use while extended thinking is enabled. Use ToolChoice::auto or ToolChoice::none, or disable thinking.".into(),
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sampling_parameters_follow_php() {
        assert!(supports_sampling("claude-3-haiku-20240307"));
        assert!(supports_sampling("claude-sonnet-4"));
        assert!(supports_sampling("claude-sonnet-4-5"));
        assert!(supports_sampling("claude-opus-4-1-20250805"));
        assert!(!supports_sampling("claude-sonnet-4-7"));
        assert!(!supports_sampling("claude-sonnet-5-5"));
    }

    #[test]
    fn the_sanitizer_moves_constraints_into_descriptions() {
        let schema = json!({
            "type": "object",
            "properties": {
                "name": { "type": "string", "minLength": 1, "maxLength": 5, "description": "The name" },
                "age": { "type": ["integer", "null"], "minimum": 0 },
            },
        });
        assert_eq!(
            sanitize(schema),
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "The name. Must be at least 1 character. Must be at most 5 characters." },
                    "age": { "anyOf": [{ "type": "integer", "description": "Must be at least 0." }, { "type": "null" }] },
                },
            })
        );
    }
}
