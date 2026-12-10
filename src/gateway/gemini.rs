//! Gemini's Interactions API: `Laravel\Ai\Gateway\Gemini\GeminiGateway`.

use serde_json::{Map, Value, json};

use super::{
    DEFAULT_ERROR_HANDLING, StepRequest, StepResponse, client, decode_structured_output, json_body, send,
    tool_definitions,
};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall, Usage};
use crate::embeddings::EmbeddingsResponse;
use crate::lab::Provider;
use crate::messages::Message;
use crate::schema::ObjectSchema;

pub(crate) fn request(provider: &Provider, timeout: u64) -> laravel::http::client::PendingRequest {
    let config = provider.config();
    let url = config
        .url
        .clone()
        .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta/".to_owned());
    let mut headers = Vec::new();
    if let Some(key) = config.key.clone().filter(|key| !key.is_empty()) {
        headers.push(("x-goog-api-key".to_owned(), key));
    }
    client(provider, &url, headers, timeout)
}

/// `MapsAttachments::mapAttachment()`, for a file whose content was inlined, remote files too.
fn attachment(file: &crate::files::File) -> Value {
    use crate::files::{FileKind, FileSource};
    let (kind, default_mime) = match file.kind {
        FileKind::Image => ("image", "image/png"),
        FileKind::Document => ("document", "application/octet-stream"),
        FileKind::Audio => ("audio", "audio/mp3"),
        FileKind::Video => ("video", "video/mp4"),
    };
    match &file.source {
        FileSource::Provider { id } => json!({ "type": kind, "uri": id }),
        _ => json!({
            "type": kind,
            "mime_type": file.mime.as_deref().unwrap_or(default_mime),
            "data": file.base64().unwrap_or_default(),
        }),
    }
}

fn input(request: &StepRequest) -> Vec<Value> {
    let mut input = Vec::new();
    for message in &request.messages {
        match message {
            Message::User { content, attachments } => {
                let mut parts = if content.is_empty() {
                    Vec::new()
                } else {
                    vec![json!({ "type": "text", "text": content })]
                };
                parts.extend(attachments.iter().map(attachment));
                input.push(json!({ "type": "user_input", "content": parts }));
            }
            Message::Assistant {
                content,
                tool_calls,
                replay_blocks,
                replay_blocks_provider,
            } => {
                if !replay_blocks.is_empty() && replay_blocks_provider.as_deref() == Some("gemini") {
                    input.extend(replay_blocks.iter().cloned());
                    continue;
                }
                if !content.is_empty() {
                    input.push(json!({ "type": "model_output", "content": [{ "type": "text", "text": content }] }));
                }
                for call in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "id": call.id,
                        "name": call.name,
                        "arguments": Value::Object(call.arguments.clone()),
                    }));
                }
            }
            Message::ToolResult { tool_results } => {
                for result in tool_results {
                    input.push(json!({
                        "type": "function_result",
                        "name": result.name,
                        "call_id": result.id,
                        "result": [{ "type": "text", "text": super::openai::result_text(&result.result) }],
                    }));
                }
            }
        }
    }
    input
}

/// `convertNullableTypes`: `["string", "null"]` becomes `"string"` with `nullable: true`.
fn convert_nullable_types(mut schema: Map<String, Value>) -> Map<String, Value> {
    schema.remove("additionalProperties");
    if let Some(Value::Array(types)) = schema.get("type").cloned()
        && types.iter().any(|kind| kind == "null")
    {
        let remaining: Vec<Value> = types.into_iter().filter(|kind| kind != "null").collect();
        if remaining.len() == 1 {
            schema.insert("type".into(), remaining[0].clone());
            schema.insert("nullable".into(), json!(true));
        }
    }
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        for property in properties.values_mut() {
            if let Value::Object(map) = property.take() {
                *property = Value::Object(convert_nullable_types(map));
            }
        }
    }
    if let Some(Value::Object(items)) = schema.get("items").cloned() {
        schema.insert("items".into(), Value::Object(convert_nullable_types(items)));
    }
    schema
}

/// `assembleRequestBody`.
fn body(request: &StepRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("input".into(), Value::Array(input(request)));
    body.insert("store".into(), json!(false));
    if !request.instructions.is_empty() {
        body.insert("system_instruction".into(), json!(request.instructions));
    }

    let tools: Vec<Value> = tool_definitions(&request.tools)
        .into_iter()
        .map(|tool| {
            let mut definition = json!({ "type": "function", "name": tool.name, "description": tool.description });
            if let Some(schema) = tool.schema {
                let mut parameters = Map::new();
                parameters.insert("type".into(), json!("object"));
                parameters.insert(
                    "properties".into(),
                    schema.get("properties").cloned().unwrap_or_else(|| json!({})),
                );
                parameters.insert(
                    "required".into(),
                    schema.get("required").cloned().unwrap_or_else(|| json!([])),
                );
                definition["parameters"] = Value::Object(convert_nullable_types(parameters));
            }
            definition
        })
        .chain(crate::provider_tools::definitions(&request.provider, &request.tools).unwrap_or_default())
        .collect();
    if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
    }

    if let Some(properties) = &request.schema {
        body.insert(
            "response_format".into(),
            json!({ "type": "text", "mime_type": "application/json", "schema": ObjectSchema::new(properties.clone()).to_schema() }),
        );
    }

    let mut generation = Map::new();
    // `toolChoiceConfig()`.
    if let Some(choice) = &request.options.tool_choice {
        let value = match choice.mode() {
            "none" => json!("none"),
            "required" => json!("any"),
            "tool" => json!({ "allowed_tools": { "mode": "any", "tools": [choice.tool_name()] } }),
            _ => json!("auto"),
        };
        generation.insert("tool_choice".into(), value);
    }
    if let Some(max_tokens) = request.options.max_tokens {
        generation.insert("max_output_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.options.temperature {
        generation.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.options.top_p {
        generation.insert("top_p".into(), json!(top_p));
    }
    if let Some(options) = &request.options.provider_options {
        for (key, value) in options {
            match (key.as_str(), value) {
                ("generation_config" | "generationConfig", Value::Object(config)) => generation.extend(config.clone()),
                _ => {
                    generation.insert(key.clone(), value.clone());
                }
            }
        }
    }
    if !generation.is_empty() {
        body.insert("generation_config".into(), Value::Object(generation));
    }
    Value::Object(body)
}

/// Generates one step: `GeminiGateway::generateTextStep`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = body(request);
    let response = send(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
        self::request(&request.provider, request.timeout)
            .post("interactions")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    Ok(parse(&data, request))
}

/// `appendStepText()`.
fn append_step_text(step: &mut Map<String, Value>, kind: &str, text: &str, key: &str) {
    step.entry("type").or_insert_with(|| json!(kind));
    let blocks = step
        .entry(key)
        .or_insert_with(|| json!([{ "type": "text", "text": "" }]));
    if !blocks.is_array() || blocks.as_array().is_some_and(Vec::is_empty) {
        *blocks = json!([{ "type": "text", "text": "" }]);
    }
    let first = &mut blocks[0];
    let current = first["text"].as_str().unwrap_or_default().to_owned();
    first["text"] = json!(format!("{current}{text}"));
    if first.get("type").is_none() {
        first["type"] = json!("text");
    }
}

/// `isProviderToolStep()`.
fn is_provider_tool_step(step: &Map<String, Value>) -> bool {
    let kind = step.get("type").and_then(Value::as_str).unwrap_or_default();
    kind != "function_call" && kind != "function_result" && (kind.ends_with("_call") || kind.ends_with("_result"))
}

/// Streams one step: `HandlesTextStreaming::processTextStream()` over the Interactions API's
/// server-sent events.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> super::StepStream {
    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    async_stream::try_stream! {
        let mut body = body(&request);
        body["stream"] = json!(true);
        let response = super::send_stream(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
            self::request(&request.provider, request.timeout).post("interactions?alt=sse").json(&body)
        })
        .await?;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());

        let message_id = event_id();
        let mut reasoning_id = String::new();
        let mut stream_started = false;
        let mut text_started = false;
        let mut in_reasoning = false;
        let mut text = String::new();
        let mut steps: std::collections::BTreeMap<u64, Map<String, Value>> = std::collections::BTreeMap::new();
        let mut partial: std::collections::BTreeMap<u64, String> = std::collections::BTreeMap::new();
        let mut last = Value::Null;

        let mut events = response.events();
        while let Some(sse) = events.next().await {
            let sse = sse?;
            let Ok(data) = serde_json::from_str::<Value>(sse.data()) else { continue };
            let kind = data["event_type"].as_str().unwrap_or_default().to_owned();

            if kind == "error" || data.get("error").is_some() {
                yield super::StepItem::Event(event(StreamEventKind::Error {
                    code: data["error"]["code"].as_str().map(str::to_owned)
                        .or_else(|| data["error"]["code"].as_i64().map(|code| code.to_string()))
                        .unwrap_or_else(|| "unknown_error".to_owned()),
                    message: data["error"]["message"].as_str().unwrap_or("Unknown error").to_owned(),
                    recoverable: false,
                    metadata: None,
                    usage: None,
                }));
                yield super::StepItem::Done(None);
                return;
            }
            if !stream_started {
                stream_started = true;
                let model = data["interaction"]["model"].as_str().or_else(|| data["model"].as_str()).unwrap_or(&request.model).to_owned();
                yield super::StepItem::Event(event(StreamEventKind::StreamStart { provider: provider.clone(), model, metadata: None }));
            }
            if kind == "interaction.completed" {
                last = if data["interaction"].is_object() { data["interaction"].clone() } else { data.clone() };
                continue;
            }
            let index = data["index"].as_u64().unwrap_or(0);
            if let Some(step) = data["step"].as_object() {
                let entry = steps.entry(index).or_default();
                for (key, value) in step {
                    entry.insert(key.clone(), value.clone());
                }
            }
            if kind == "step.start" {
                let step = steps.entry(index).or_default();
                if step.get("type").and_then(Value::as_str) == Some("function_call") {
                    let id = step.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                    let name = step.get("name").and_then(Value::as_str).unwrap_or_default().to_owned();
                    if !id.is_empty() && !name.is_empty() {
                        yield super::StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: id, tool_name: name }));
                    }
                }
            }
            if let Some(delta) = data["delta"].as_object() {
                let delta_type = delta.get("type").and_then(Value::as_str).unwrap_or_default().to_owned();
                {
                    let step = steps.entry(index).or_default();
                    for (key, value) in delta {
                        if !matches!(key.as_str(), "type" | "text" | "content") {
                            step.insert(key.clone(), value.clone());
                        }
                    }
                }
                if delta_type == "thought" || delta_type == "thought_summary" {
                    let reasoning = delta.get("content").and_then(|content| content["text"].as_str())
                        .or_else(|| delta.get("text").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_owned();
                    append_step_text(steps.entry(index).or_default(), "thought", &reasoning, "summary");
                    if !reasoning.is_empty() {
                        if !in_reasoning {
                            in_reasoning = true;
                            reasoning_id = event_id();
                            yield super::StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                        }
                        yield super::StepItem::Event(event(StreamEventKind::ReasoningDelta {
                            reasoning_id: reasoning_id.clone(),
                            delta: reasoning,
                            summary: None,
                        }));
                    }
                } else if delta_type == "text" {
                    let delta_text = delta.get("text").and_then(Value::as_str).unwrap_or_default().to_owned();
                    append_step_text(steps.entry(index).or_default(), "model_output", &delta_text, "content");
                    if in_reasoning {
                        in_reasoning = false;
                        yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd {
                            reasoning_id: std::mem::take(&mut reasoning_id),
                            summary: None,
                        }));
                    }
                    if !delta_text.is_empty() {
                        if !text_started {
                            text_started = true;
                            yield super::StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                        }
                        text.push_str(&delta_text);
                        yield super::StepItem::Event(event(StreamEventKind::TextDelta { message_id: message_id.clone(), delta: delta_text }));
                    }
                } else if delta_type == "arguments_delta" {
                    let fragment = delta.get("arguments").and_then(Value::as_str).unwrap_or_default().to_owned();
                    let arguments = partial.entry(index).or_default();
                    arguments.push_str(&fragment);
                    let decoded = serde_json::from_str::<Value>(arguments).ok().filter(Value::is_object).unwrap_or_else(|| json!({}));
                    let step = steps.entry(index).or_default();
                    step.entry("type").or_insert_with(|| json!("function_call"));
                    step.insert("arguments".into(), decoded);
                    let id = step.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
                    let has_name = step.get("name").and_then(Value::as_str).is_some_and(|name| !name.is_empty());
                    if !fragment.is_empty() && !id.is_empty() && has_name {
                        yield super::StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: id, delta: fragment }));
                    }
                }
            }
            if kind == "step.stop"
                && let Some(step) = steps.get(&index)
                && is_provider_tool_step(step)
            {
                let step_type = step.get("type").and_then(Value::as_str).unwrap_or_default().to_owned();
                yield super::StepItem::Event(event(StreamEventKind::ProviderTool {
                    item_id: step.get("id").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    tool_type: step_type.trim_end_matches("_call").trim_end_matches("_result").to_owned(),
                    data: Value::Object(step.clone()),
                    status: if step_type.ends_with("_result") { "result_received".to_owned() } else { "completed".to_owned() },
                    provider: provider.clone(),
                }));
            }
        }

        if in_reasoning {
            yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: reasoning_id.clone(), summary: None }));
        }
        if text_started {
            yield super::StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
        }

        let mut data = if last.is_object() { last.clone() } else { json!({}) };
        let finished_by_length = data["status"] == "incomplete";
        // `wasCutOff()`: function calls whose arguments the length limit cut off are dropped.
        let cut_off: Vec<u64> = partial
            .iter()
            .filter(|(_, arguments)| finished_by_length && !(arguments.is_empty() || serde_json::from_str::<Value>(arguments).is_ok()))
            .map(|(index, _)| *index)
            .collect();
        data["steps"] = Value::Array(
            steps
                .into_iter()
                .filter(|(index, _)| !cut_off.contains(index))
                .map(|(_, step)| Value::Object(step))
                .collect(),
        );
        let mut parsed = parse(&data, &request);
        if !text.is_empty() {
            parsed.text = text;
        }
        if last.is_null() {
            parsed.usage = TextUsage::default();
        }
        for tool_call in &parsed.tool_calls {
            yield super::StepItem::Event(event(StreamEventKind::ToolCall { tool_call: tool_call.clone() }));
        }
        for citation in &parsed.meta.citations {
            yield super::StepItem::Event(event(StreamEventKind::Citation { message_id: message_id.clone(), citation: citation.clone() }));
        }
        parsed.meta = crate::data::Meta { citations: parsed.meta.citations.clone(), ..crate::data::Meta::new(&provider, &request.model) };
        yield super::StepItem::Done(Some(parsed));
    }
    .boxed()
}

fn text_of(step: &Value) -> String {
    let blocks = step
        .get("summary")
        .or_else(|| step.get("content"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    blocks
        .iter()
        .filter_map(|block| block["text"].as_str())
        .collect::<Vec<_>>()
        .join("")
}

fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let steps = data["steps"].as_array().cloned().unwrap_or_default();
    let text: String = steps
        .iter()
        .filter(|step| step["type"] == "model_output")
        .map(text_of)
        .collect();
    let reasoning: String = steps
        .iter()
        .filter(|step| step["type"] == "thought")
        .map(text_of)
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");

    let tool_calls: Vec<ToolCall> = steps
        .iter()
        .filter(|step| step["type"] == "function_call")
        .map(|step| {
            ToolCall::new(
                step["id"].as_str().unwrap_or_default(),
                step["name"].as_str().unwrap_or_default(),
                step["arguments"].as_object().cloned().unwrap_or_default(),
            )
        })
        .collect();

    let finish_reason = if !tool_calls.is_empty() {
        FinishReason::ToolCalls
    } else if data["errors"].as_array().is_some_and(|errors| {
        errors.iter().any(|error| {
            let code = error["code"].as_str().unwrap_or_default().to_lowercase();
            code.contains("safety") || code.contains("blocked") || code.contains("prohibited")
        })
    }) {
        FinishReason::ContentFilter
    } else {
        match data["status"].as_str() {
            Some("completed") => FinishReason::Stop,
            Some("incomplete") => FinishReason::Length,
            Some("requires_action") => FinishReason::ToolCalls,
            _ => FinishReason::Unknown,
        }
    };

    let usage = &data["usage"];
    let reasoning_tokens = usage["total_thought_tokens"].as_u64();
    let usage = TextUsage {
        input_tokens: usage["total_input_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["total_output_tokens"].as_u64().unwrap_or(0) + reasoning_tokens.unwrap_or(0),
        cache_read_input_tokens: usage["total_cached_tokens"].as_u64(),
        cache_write_input_tokens: None,
        reasoning_tokens,
    };

    let structured = request.schema.as_ref().map(|_| decode_structured_output(&text));

    StepResponse {
        text,
        tool_calls,
        finish_reason,
        usage,
        meta: Meta::new(request.provider.name(), &request.model),
        structured,
        replay_blocks: steps,
        reasoning,
        continuation_token: None,
    }
}

/// `GeminiGateway::generateEmbeddings`, with `batchEmbedContents`.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    provider_options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    let model = model.strip_prefix("models/").unwrap_or(model).to_owned();
    let mut requests: Vec<Value> = Vec::new();
    for input in inputs {
        // `mapEmbeddingInput()`: the embeddings endpoint still takes content parts.
        let part = match input {
            crate::embeddings::EmbeddingInput::Text(text) => json!({ "text": text }),
            crate::embeddings::EmbeddingInput::File(file) => {
                let block = attachment(&file.inlined(true).await?);
                let mut data = Map::new();
                if let Some(mime) = block.get("mime_type").filter(|mime| !mime.is_null()) {
                    data.insert("mimeType".into(), mime.clone());
                }
                if let Some(uri) = block.get("uri") {
                    data.insert("fileUri".into(), uri.clone());
                    json!({ "fileData": data })
                } else {
                    if let Some(bytes) = block
                        .get("data")
                        .filter(|bytes| bytes.as_str().is_some_and(|bytes| !bytes.is_empty()))
                    {
                        data.insert("data".into(), bytes.clone());
                    }
                    json!({ "inlineData": data })
                }
            }
        };
        let mut item = provider_options.clone();
        item.remove("output_dimensionality");
        item.insert("model".into(), json!(format!("models/{model}")));
        item.insert("content".into(), json!({ "parts": [part] }));
        item.insert("outputDimensionality".into(), json!(dimensions));
        requests.push(Value::Object(item));
    }
    let body = json!({ "requests": requests });
    let path = format!("models/{model}:batchEmbedContents");

    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        with_headers(request(provider, timeout), headers)
            .post(&path)
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;

    let embeddings = data["embeddings"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|item| {
            item["values"]
                .as_array()
                .map(|values| values.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default()
        })
        .collect();

    Ok(EmbeddingsResponse {
        embeddings,
        usage: Usage {
            input_tokens: data["usageMetadata"]["promptTokenCount"].as_u64().unwrap_or(0),
            output_tokens: 0,
        },
        meta: Meta::new(provider.name(), &model),
    })
}

fn with_headers(
    mut request: laravel::http::client::PendingRequest,
    headers: &[(String, String)],
) -> laravel::http::client::PendingRequest {
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request
}

/// `ParsesTextResponses::extractUsage()`.
fn extract_usage(data: &Value) -> TextUsage {
    let usage = &data["usage"];
    let reasoning_tokens = usage["total_thought_tokens"].as_u64();
    TextUsage {
        input_tokens: usage["total_input_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["total_output_tokens"].as_u64().unwrap_or(0) + reasoning_tokens.unwrap_or(0),
        cache_read_input_tokens: usage["total_cached_tokens"].as_u64(),
        cache_write_input_tokens: None,
        reasoning_tokens,
    }
}

/// `ParsesTextResponses::extractText()`: the text of the `model_output` steps.
fn extract_text(data: &Value) -> String {
    data["steps"]
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .filter(|step| step["type"] == "model_output")
                .map(text_of)
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// `outputBlocks()`: the content blocks of a type that carry data.
fn output_blocks(data: &Value, kind: &str) -> Vec<Value> {
    data["steps"]
        .as_array()
        .map(|steps| {
            steps
                .iter()
                .filter_map(|step| step["content"].as_array())
                .flatten()
                .filter(|block| block["type"] == kind && block.get("data").is_some())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// `array_replace_recursive()`.
fn replace_recursive(mut base: Value, replacements: Value) -> Value {
    match (&mut base, replacements) {
        (Value::Object(base_map), Value::Object(replacements)) => {
            for (key, value) in replacements {
                let merged = match base_map.remove(&key) {
                    Some(existing) => replace_recursive(existing, value),
                    None => value,
                };
                base_map.insert(key, merged);
            }
            base
        }
        (Value::Array(base_list), Value::Array(replacements)) => {
            for (index, value) in replacements.into_iter().enumerate() {
                if index < base_list.len() {
                    let existing = std::mem::take(&mut base_list[index]);
                    base_list[index] = replace_recursive(existing, value);
                } else {
                    base_list.push(value);
                }
            }
            base
        }
        (_, replacement) => replacement,
    }
}

/// `array_merge(['store' => false], $providerOptions, $body)`.
fn interaction_body(options: &Map<String, Value>, body: Map<String, Value>) -> Map<String, Value> {
    let mut merged = Map::new();
    merged.insert("store".into(), json!(false));
    for (key, value) in options {
        merged.insert(key.clone(), value.clone());
    }
    for (key, value) in body {
        merged.insert(key, value);
    }
    merged
}

/// `GeminiGateway::generateImage()`.
pub(crate) async fn generate_image(
    provider: &Provider,
    prompt: &crate::media::ImagePrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::ImageResponse> {
    use crate::media::{GeneratedImage, ImageResponse, ImageUsage};

    let mut content = vec![json!({ "type": "text", "text": prompt.prompt })];
    for file in &prompt.attachments {
        content.push(attachment(&file.inlined(true).await?));
    }
    // `defaultImageOptions()`.
    let image_size = match prompt.quality.as_deref() {
        Some("medium" | "2K") => "2K",
        Some("high" | "4K") => "4K",
        _ => "1K",
    };
    let mut format = Map::new();
    format.insert("type".into(), json!("image"));
    format.insert("image_size".into(), json!(image_size));
    if let Some(size) = prompt.size.as_deref().filter(|size| !size.is_empty()) {
        format.insert("aspect_ratio".into(), json!(size));
    }
    let response_format = replace_recursive(
        prompt
            .provider_options
            .get("response_format")
            .cloned()
            .unwrap_or_else(|| json!({})),
        Value::Object(format),
    );
    let mut body = Map::new();
    body.insert("model".into(), json!(prompt.model));
    body.insert("input".into(), Value::Array(content));
    body.insert("response_format".into(), response_format);
    let body = interaction_body(&prompt.provider_options, body);
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        with_headers(request(provider, prompt.timeout.unwrap_or(120)), &headers)
            .post("interactions")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    let text = extract_usage(&data);
    let modality = |key: &str| {
        data["usage"][key].as_array().and_then(|details| {
            details
                .iter()
                .find(|detail| {
                    detail["modality"]
                        .as_str()
                        .is_some_and(|modality| modality.eq_ignore_ascii_case("IMAGE"))
                })
                .and_then(|detail| detail["tokens"].as_u64())
        })
    };
    Ok(ImageResponse {
        images: output_blocks(&data, "image")
            .iter()
            .map(|block| {
                GeneratedImage::new(
                    block["data"].as_str().unwrap_or_default(),
                    Some(block["mime_type"].as_str().unwrap_or("image/png")),
                )
            })
            .collect(),
        usage: ImageUsage {
            text,
            image_input_tokens: modality("input_tokens_by_modality"),
            image_output_tokens: modality("output_tokens_by_modality"),
        },
        meta: Meta::new(provider.name(), &prompt.model),
    })
}

/// `GeminiGateway::generateAudio()`: speech as PCM, wrapped as WAV.
pub(crate) async fn generate_audio(
    provider: &Provider,
    prompt: &crate::media::AudioPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::AudioResponse> {
    use base64::Engine;

    let input = match prompt
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        Some(instructions) => format!("{instructions}\n\n{}", prompt.text),
        None => prompt.text.clone(),
    };
    let voice = match prompt.voice.as_str() {
        "default-female" => "Kore",
        "default-male" => "Puck",
        voice => voice,
    };
    let generation_config = replace_recursive(
        prompt
            .provider_options
            .get("generation_config")
            .cloned()
            .unwrap_or_else(|| json!({})),
        json!({ "speech_config": [{ "voice": voice }] }),
    );
    let mut body = Map::new();
    body.insert("model".into(), json!(prompt.model));
    body.insert("input".into(), json!(input));
    body.insert("response_format".into(), json!({ "type": "audio" }));
    body.insert("generation_config".into(), generation_config);
    let body = interaction_body(&prompt.provider_options, body);
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        with_headers(request(provider, prompt.timeout), &headers)
            .post("interactions")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    let audio = output_blocks(&data, "audio").into_iter().next().unwrap_or_default();
    let encoded = audio["data"]
        .as_str()
        .filter(|data| !data.is_empty())
        .ok_or_else(|| crate::error::AiError::Unsupported("No audio data received from Gemini API.".into()))?;
    let pcm = base64::engine::general_purpose::STANDARD
        .decode(encoded)
        .map_err(|_| crate::error::AiError::Unsupported("Gemini returned invalid audio data.".into()))?;
    let sample_rate = audio["sample_rate"]
        .as_u64()
        .and_then(|rate| u32::try_from(rate).ok())
        .unwrap_or(24_000);
    let channels = audio["channels"]
        .as_u64()
        .and_then(|channels| u16::try_from(channels).ok())
        .unwrap_or(1);
    let usage = extract_usage(&data);
    Ok(crate::media::AudioResponse::new(
        base64::engine::general_purpose::STANDARD.encode(crate::media::pcm_to_wav(&pcm, sample_rate, channels)),
        Usage::new(usage.input_tokens, usage.output_tokens),
        Meta::new(provider.name(), &prompt.model),
        Some("audio/wav"),
    ))
}

/// `GeminiGateway::generateTranscription()`: with a transcription config for the transcribe
/// models, and by asking a general model otherwise.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    prompt: &crate::media::TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::TranscriptionResponse> {
    use base64::Engine;

    use crate::media::{TranscriptionResponse, TranscriptionSegment, TranscriptionUsage};

    let content = prompt.audio.content().await?;
    let audio_block = json!({
        "type": "audio",
        "mime_type": prompt.audio.mime_type(Some(&content)).unwrap_or_else(|| "audio/mp3".to_owned()),
        "data": base64::engine::general_purpose::STANDARD.encode(&content),
    });
    let timeout = prompt.timeout.unwrap_or(30);
    let language = prompt.language.as_deref();
    let options = &prompt.provider_options;
    let post = |body: Map<String, Value>| {
        let headers = headers.clone();
        async move {
            let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
                with_headers(request(provider, timeout), &headers)
                    .post("interactions")
                    .json(&body)
            })
            .await?;
            json_body(&response)
        }
    };

    let (text, segments, data) = if prompt.model.contains("transcribe") {
        // `transcribeWithConfig()`.
        let mut config = Map::new();
        if let Some(language) = language {
            config.insert("language_codes".into(), json!([language]));
        }
        if prompt.diarize {
            config.insert(
                "mode".into(),
                json!({ "type": "verbatim", "diarization_mode": "speaker", "timestamp_granularities": ["word"] }),
            );
        }
        let generation_config = replace_recursive(
            options.get("generation_config").cloned().unwrap_or_else(|| json!({})),
            if config.is_empty() {
                json!({})
            } else {
                json!({ "transcription_config": config })
            },
        );
        let mut body = Map::new();
        body.insert("model".into(), json!(prompt.model));
        body.insert("input".into(), json!([audio_block]));
        if generation_config.as_object().is_some_and(|config| !config.is_empty()) {
            body.insert("generation_config".into(), generation_config);
        }
        let data = post(interaction_body(options, body)).await?;
        let text = extract_text(&data).trim().to_owned();
        let segments = speaker_segments(&data);
        (text, segments, data)
    } else if prompt.diarize {
        // `transcribeWithPrompt()`, with timestamps.
        let instruction = match language {
            Some(language) => format!(
                "Transcribe this audio with timestamps in {language}. Return the full transcript and a list of segments. Use MM:SS or HH:MM:SS timestamps, with optional fractional seconds, for start_time and end_time."
            ),
            None => "Transcribe this audio with timestamps. Return the full transcript and a list of segments. Use MM:SS or HH:MM:SS timestamps, with optional fractional seconds, for start_time and end_time.".to_owned(),
        };
        let mut body = Map::new();
        body.insert("model".into(), json!(prompt.model));
        body.insert(
            "input".into(),
            json!([{ "type": "text", "text": instruction }, audio_block]),
        );
        body.insert(
            "response_format".into(),
            json!({
                "type": "text",
                "mime_type": "application/json",
                "schema": {
                    "type": "object",
                    "properties": {
                        "transcript": { "type": "string" },
                        "segments": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "text": { "type": "string" },
                                    "start_time": { "type": "string" },
                                    "end_time": { "type": "string" },
                                },
                                "required": ["text", "start_time", "end_time"],
                            },
                        },
                    },
                    "required": ["transcript", "segments"],
                },
            }),
        );
        let data = post(interaction_body(options, body)).await?;
        let output = extract_text(&data);
        let parsed: Value = serde_json::from_str(if output.is_empty() { "{}" } else { &output }).unwrap_or(Value::Null);
        let text = parsed["transcript"].as_str().unwrap_or_default().trim().to_owned();
        let segments = parsed["segments"]
            .as_array()
            .map(|segments| {
                segments
                    .iter()
                    .map(|segment| TranscriptionSegment {
                        text: segment["text"].as_str().unwrap_or_default().to_owned(),
                        speaker: String::new(),
                        start_seconds: timestamp_to_seconds(segment["start_time"].as_str().unwrap_or("0:00")),
                        end_seconds: timestamp_to_seconds(segment["end_time"].as_str().unwrap_or("0:00")),
                    })
                    .collect()
            })
            .unwrap_or_default();
        (text, segments, data)
    } else {
        // `transcribeWithPrompt()`.
        let instruction = match language {
            Some(language) => format!("Transcribe this audio. Output only the transcription in {language}."),
            None => "Transcribe this audio. Output only the transcription text.".to_owned(),
        };
        let mut body = Map::new();
        body.insert("model".into(), json!(prompt.model));
        body.insert(
            "input".into(),
            json!([{ "type": "text", "text": instruction }, audio_block]),
        );
        let data = post(interaction_body(options, body)).await?;
        let text = extract_text(&data).trim().to_owned();
        (text, Vec::new(), data)
    };

    Ok(TranscriptionResponse {
        text,
        segments,
        usage: TranscriptionUsage::from(extract_usage(&data), None),
        meta: Meta::new(provider.name(), &prompt.model),
    })
}

/// `speakerSegments()`: the word annotations grouped into one segment per speaker turn.
fn speaker_segments(data: &Value) -> Vec<crate::media::TranscriptionSegment> {
    let mut segments: Vec<crate::media::TranscriptionSegment> = Vec::new();
    let words = data["steps"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|step| step["content"].as_array())
        .flatten()
        .filter_map(|block| block["annotations"].as_array())
        .flatten()
        .filter(|annotation| annotation["type"] == "word_info");
    for word in words {
        let text = word["text"].as_str().unwrap_or_default();
        let speaker = word["speaker"]
            .as_str()
            .map_or_else(|| value_text(&word["speaker"]), str::to_owned);
        let end = offset_to_seconds(word["end_offset"].as_str().unwrap_or_default());
        if let Some(last) = segments.last_mut()
            && last.speaker == speaker
        {
            last.text = format!("{} {text}", last.text).trim().to_owned();
            last.end_seconds = end;
            continue;
        }
        segments.push(crate::media::TranscriptionSegment {
            text: text.to_owned(),
            speaker,
            start_seconds: offset_to_seconds(word["start_offset"].as_str().unwrap_or_default()),
            end_seconds: end,
        });
    }
    segments
}

fn value_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// `offsetToSeconds()`: a duration such as `1.500s`.
fn offset_to_seconds(offset: &str) -> f64 {
    timestamp_to_seconds(offset.trim_end_matches('s'))
}

/// `timestampToSeconds()`: seconds, `MM:SS` or `HH:MM:SS`, with optional fractions.
fn timestamp_to_seconds(timestamp: &str) -> f64 {
    let timestamp = timestamp.trim().replace(',', ".");
    let is_number = |text: &str| {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
        !whole.is_empty()
            && whole.bytes().all(|byte| byte.is_ascii_digit())
            && !fraction.is_empty()
            && fraction.bytes().all(|byte| byte.is_ascii_digit())
    };
    if is_number(&timestamp) {
        return timestamp.parse().unwrap_or(0.0);
    }
    let parts: Vec<&str> = timestamp.split(':').collect();
    let valid = (2..=3).contains(&parts.len())
        && parts[..parts.len() - 1]
            .iter()
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
        && is_number(parts[parts.len() - 1]);
    if !valid {
        return 0.0;
    }
    parts
        .iter()
        .rev()
        .zip([1.0, 60.0, 3600.0])
        .map(|(part, factor)| part.parse::<f64>().unwrap_or(0.0) * factor)
        .sum()
}

#[cfg(test)]
mod media_tests {
    use super::timestamp_to_seconds;

    #[test]
    fn timestamps_are_read_like_php() {
        assert!((timestamp_to_seconds("1.5") - 1.5).abs() < f64::EPSILON);
        assert!((timestamp_to_seconds("01:30") - 90.0).abs() < f64::EPSILON);
        assert!((timestamp_to_seconds("1:02:03,5") - 3723.5).abs() < f64::EPSILON);
        assert!(timestamp_to_seconds("abc").abs() < f64::EPSILON);
        assert!(timestamp_to_seconds("1:2:3:4").abs() < f64::EPSILON);
    }
}
