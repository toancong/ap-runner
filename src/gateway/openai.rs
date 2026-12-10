//! OpenAI's Responses API: `Laravel\Ai\Gateway\OpenAi\OpenAiGateway`.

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

fn base_url(provider: &Provider) -> String {
    provider
        .config()
        .url
        .clone()
        .unwrap_or_else(|| {
            if provider.driver() == "xai" {
                "https://api.x.ai/v1"
            } else {
                "https://api.openai.com/v1"
            }
            .to_owned()
        })
        .trim_end_matches('/')
        .to_owned()
}

/// xAI's `MapsAttachments::mapAttachments()`.
fn xai_attachment(file: &crate::files::File) -> Value {
    use crate::files::{FileKind, FileSource};
    let data_url = |mime: &str| format!("data:{mime};base64,{}", file.base64().unwrap_or_default());
    match (&file.kind, &file.source) {
        (FileKind::Image, FileSource::Remote { url }) => json!({ "type": "input_image", "image_url": url }),
        (FileKind::Image, _) => {
            json!({ "type": "input_image", "image_url": data_url(file.mime.as_deref().unwrap_or("image/png")) })
        }
        (_, FileSource::Provider { id }) => {
            let mut part = json!({ "type": "input_file", "file_id": id });
            if let Some(name) = &file.name {
                part["filename"] = json!(name);
            }
            part
        }
        (_, FileSource::Remote { url }) => {
            let mut part = json!({ "type": "input_file", "file_url": url });
            if let Some(name) = &file.name {
                part["filename"] = json!(name);
            }
            part
        }
        (_, _) => json!({
            "type": "input_file",
            "file_data": data_url(file.mime.as_deref().unwrap_or("application/octet-stream")),
            "filename": file.name.clone().unwrap_or_else(|| crate::files::fallback_filename(file.mime.as_deref())),
        }),
    }
}

/// xAI's `mapAssistantMessage()`: reasoning items, then the calls they led to.
fn xai_assistant(content: &str, tool_calls: &[ToolCall], input: &mut Vec<Value>) {
    let call_item = |call: &ToolCall| {
        json!({
            "id": call.id,
            "call_id": call.result_id,
            "type": "function_call",
            "name": call.name,
            "arguments": if call.arguments.is_empty() { "{}".to_owned() } else { Value::Object(call.arguments.clone()).to_string() },
        })
    };
    let mut seen: Vec<&str> = Vec::new();
    for call in tool_calls {
        if let Some(reasoning) = call.reasoning_id.as_deref()
            && !seen.contains(&reasoning)
        {
            seen.push(reasoning);
            input.push(json!({ "type": "reasoning", "id": reasoning, "summary": call.reasoning_summary.clone().unwrap_or_else(|| json!([])) }));
            for same in tool_calls
                .iter()
                .filter(|other| other.reasoning_id.as_deref() == Some(reasoning))
            {
                input.push(call_item(same));
            }
        }
    }
    for call in tool_calls.iter().filter(|call| call.reasoning_id.is_none()) {
        input.push(call_item(call));
    }
    if !content.is_empty() {
        input.push(json!({ "role": "assistant", "content": [{ "type": "output_text", "text": content }] }));
    }
}

pub(crate) fn request(provider: &Provider, timeout: u64) -> laravel::http::client::PendingRequest {
    let key = provider.config().key.clone().unwrap_or_default();
    if provider.driver() == "azure" {
        // `CreatesAzureOpenAiClient::client()`.
        let base = provider.config().url.clone().unwrap_or_default();
        return client(
            provider,
            &format!("{}/openai/v1", base.trim_end_matches('/')),
            vec![("api-key".into(), key)],
            timeout,
        );
    }
    client(
        provider,
        &base_url(provider),
        vec![("Authorization".into(), format!("Bearer {key}"))],
        timeout,
    )
}

/// `MapsAttachments::mapAttachments()`, for a file whose local or stored content was inlined.
fn attachment(file: &crate::files::File) -> Value {
    use crate::files::{FileKind, FileSource};
    let data_url = |mime: &str| format!("data:{mime};base64,{}", file.base64().unwrap_or_default());
    let mut part = match (&file.kind, &file.source) {
        (FileKind::Image, FileSource::Provider { id }) => json!({ "type": "input_image", "file_id": id }),
        (FileKind::Image, FileSource::Remote { url }) => json!({ "type": "input_image", "image_url": url }),
        (FileKind::Image, _) => {
            json!({ "type": "input_image", "image_url": data_url(file.mime.as_deref().unwrap_or("image/png")) })
        }
        (_, FileSource::Provider { id }) => json!({ "type": "input_file", "file_id": id }),
        (_, FileSource::Remote { url }) => {
            let mut part = json!({ "type": "input_file", "file_url": url });
            if let Some(name) = &file.name {
                part["filename"] = json!(name);
            }
            part
        }
        (_, _) => {
            let mime = file.mime.as_deref().unwrap_or("application/octet-stream");
            json!({
                "type": "input_file",
                "file_data": data_url(mime),
                "filename": file.name.clone().unwrap_or_else(|| crate::files::fallback_filename(file.mime.as_deref())),
            })
        }
    };
    for (key, value) in &file.provider_options {
        if part.get(key).is_none() {
            part[key] = value.clone();
        }
    }
    part
}

/// The `input` items: `MapsMessages::mapMessagesToInput`.
fn input(request: &StepRequest) -> Vec<Value> {
    let mut input = Vec::new();
    if !request.instructions.is_empty() {
        input.push(json!({ "role": "system", "content": request.instructions }));
    }
    for message in &request.messages {
        match message {
            Message::User { content, attachments } => {
                let mut parts = vec![json!({ "type": "input_text", "text": content })];
                if request.provider.driver() == "xai" {
                    parts.extend(attachments.iter().map(xai_attachment));
                    input.push(json!({ "role": "user", "content": parts }));
                    continue;
                }
                parts.extend(attachments.iter().map(attachment));
                input.push(json!({ "role": "user", "content": parts }));
            }
            Message::Assistant {
                content,
                tool_calls,
                replay_blocks,
                replay_blocks_provider,
            } => {
                if request.provider.driver() == "xai" {
                    xai_assistant(content, tool_calls, &mut input);
                    continue;
                }
                if !replay_blocks.is_empty() && replay_blocks_provider.as_deref() == Some("openai") {
                    input.extend(replay_blocks.iter().cloned());
                    continue;
                }
                for call in tool_calls {
                    input.push(json!({
                        "type": "function_call",
                        "call_id": call.result_id.clone().unwrap_or_else(|| call.id.clone()),
                        "name": call.name,
                        "arguments": Value::Object(call.arguments.clone()).to_string(),
                    }));
                }
                if !content.is_empty() {
                    input.push(json!({ "role": "assistant", "content": [{ "type": "output_text", "text": content }] }));
                }
            }
            Message::ToolResult { tool_results } => {
                for result in tool_results {
                    input.push(json!({
                        "type": "function_call_output",
                        "call_id": result.result_id.clone().unwrap_or_else(|| result.id.clone()),
                        "output": result_text(&result.result),
                    }));
                }
            }
        }
    }
    input
}

/// `ToolResult::text()`: a string as it is, anything else as JSON.
pub(crate) fn result_text(result: &Value) -> String {
    match result {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// The request body: `buildTextRequestBody` with `mergeSharedResponsesRequestOptions`.
/// `isStateless()`: `store` is configured as false.
fn is_stateless(provider: &Provider) -> bool {
    match provider.config().get("store") {
        Some(Value::Bool(store)) => !store,
        Some(Value::String(store)) => matches!(store.to_lowercase().as_str(), "false" | "0" | "off" | "no" | ""),
        Some(Value::Number(store)) => store.as_i64() == Some(0),
        _ => false,
    }
}

/// `isReasoningModel()`.
fn is_reasoning_model(model: &str) -> bool {
    (model.starts_with("gpt-5") && !model.starts_with("gpt-5-chat"))
        || model.starts_with("gpt-6")
        || model.starts_with("o4-mini")
        || model.starts_with("o3")
        || model.starts_with("o1")
}

/// `mapToolChoice()`.
fn tool_choice(choice: Option<&crate::tool_choice::ToolChoice>) -> Value {
    match choice {
        None => json!("auto"),
        Some(choice) => match choice.tool_name() {
            Some(name) if choice.mode() == "tool" => json!({ "type": "function", "name": name }),
            _ => json!(choice.mode()),
        },
    }
}

/// `extractToolResultsInput()`: the last message's tool results, for a continuation.
fn tool_results_input(request: &StepRequest) -> Vec<Value> {
    match request.messages.last() {
        Some(Message::ToolResult { tool_results }) => tool_results
            .iter()
            .map(|result| {
                json!({
                    "type": "function_call_output",
                    "call_id": result.result_id,
                    "output": result.text(),
                })
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn body(request: &StepRequest) -> Value {
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    let xai = request.provider.driver() == "xai";
    // `buildStepBody()`: a continuation sends only the tool results after the previous response.
    match request.continuation_token.as_deref().filter(|token| !token.is_empty()) {
        Some(token) if xai || !is_stateless(&request.provider) => {
            body.insert("previous_response_id".into(), json!(token));
            body.insert("input".into(), Value::Array(tool_results_input(request)));
        }
        _ => {
            body.insert("input".into(), Value::Array(input(request)));
        }
    }

    let tools: Vec<Value> = tool_definitions(&request.tools)
        .into_iter()
        .map(|tool| {
            if request.provider.driver() == "azure" {
                // `AzureOpenAiGateway::mapTool()`: no strict flag, parameters only with a schema.
                let mut definition = json!({ "type": "function", "name": tool.name, "description": tool.description });
                if tool.description.is_empty() {
                    definition
                        .as_object_mut()
                        .map(|definition| definition.remove("description"));
                }
                if let Some(schema) = tool.schema {
                    definition["parameters"] = json!({
                        "type": "object",
                        "properties": schema.get("properties").cloned().unwrap_or_else(|| json!({})),
                        "required": schema.get("required").cloned().unwrap_or_else(|| json!([])),
                    });
                }
                if tool.defer {
                    definition["defer_loading"] = json!(true);
                }
                return definition;
            }
            let schema = tool.schema.unwrap_or_else(|| json!({}));
            let mut definition = json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "strict": tool.strict,
                "parameters": {
                    "type": "object",
                    "properties": schema.get("properties").cloned().unwrap_or_else(|| json!({})),
                    "required": schema.get("required").cloned().unwrap_or_else(|| json!([])),
                    "additionalProperties": false,
                },
            });
            if tool.defer {
                definition["defer_loading"] = json!(true);
            }
            definition
        })
        .chain(crate::provider_tools::definitions(&request.provider, &request.tools).unwrap_or_default())
        .collect();
    if !tools.is_empty() {
        body.insert("tool_choice".into(), tool_choice(request.options.tool_choice.as_ref()));
        body.insert("tools".into(), Value::Array(tools));
    }

    if let Some(properties) = &request.schema {
        let schema = ObjectSchema::new(properties.clone()).strict(request.options.strict);
        body.insert(
            "text".into(),
            json!({
                "format": {
                    "type": "json_schema",
                    "name": schema.schema_name(),
                    "schema": schema.to_schema(),
                    "strict": request.options.strict,
                },
            }),
        );
    }

    if let Some(max_tokens) = request.options.max_tokens {
        body.insert("max_output_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.options.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.options.top_p {
        body.insert("top_p".into(), json!(top_p));
    }
    if let Some(options) = &request.options.provider_options {
        let mut options = options.clone();
        // A `text` option is merged into the schema format rather than replacing it.
        if !xai
            && let (Some(Value::Object(text)), Some(Value::Object(given))) =
                (body.get("text").cloned(), options.get("text").cloned())
        {
            let mut merged = text;
            merged.extend(given);
            options.insert("text".into(), Value::Object(merged));
        }
        for (key, value) in options {
            body.insert(key, value);
        }
    }
    if !xai && is_stateless(&request.provider) {
        body.insert("store".into(), json!(false));
    }
    if !xai && is_reasoning_model(body["model"].as_str().unwrap_or_default()) {
        let mut include: Vec<Value> = body
            .get("include")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !include.contains(&json!("reasoning.encrypted_content")) {
            include.push(json!("reasoning.encrypted_content"));
        }
        body.insert("include".into(), Value::Array(include));
    }

    Value::Object(body)
}

/// Generates one step: `HandlesTextSteps::generateTextStep`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = body(request);
    let response = send(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
        self::request(&request.provider, request.timeout)
            .post("responses")
            .json(&body)
    })
    .await
    .map_err(|error| {
        if request.provider.driver() == "xai" {
            xai_error(error, request.provider.name())
        } else {
            error
        }
    })?;
    let data = json_body(&response)?;
    Ok(parse(&data, request))
}

/// Streams one step: `HandlesTextGeneration::processTextStream()` over the Responses API's
/// server-sent events.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> super::StepStream {
    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    async_stream::try_stream! {
        let mut body = body(&request);
        body["stream"] = json!(true);
        let response = super::send_stream(request.provider.name(), &DEFAULT_ERROR_HANDLING, || {
            self::request(&request.provider, request.timeout).post("responses").json(&body)
        })
        .await
        .map_err(|error| if request.provider.driver() == "xai" { xai_error(error, request.provider.name()) } else { error })?;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());

        let mut message_id = event_id();
        let mut reasoning_id = String::new();
        let mut stream_started = false;
        let mut text_started = false;
        let mut text = String::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut pending: Vec<PendingCall> = Vec::new();
        let mut reasoning_items: Vec<Value> = Vec::new();
        let mut response_data = Value::Null;

        let mut events = response.events();
        while let Some(sse) = events.next().await {
            let sse = sse?;
            let Ok(data) = serde_json::from_str::<Value>(sse.data()) else { continue };
            let kind = data["type"].as_str().unwrap_or_default().to_owned();

            if kind == "error" || kind == "response.failed" {
                let error = if data["response"]["error"].is_object() {
                    data["response"]["error"].clone()
                } else if data["error"].is_object() {
                    data["error"].clone()
                } else {
                    data.clone()
                };
                let usage = data["response"]["usage"].is_object().then(|| usage_of(&data["response"]));
                yield super::StepItem::Event(event(StreamEventKind::Error {
                    code: error["code"].as_str().unwrap_or("unknown_error").to_owned(),
                    message: error["message"].as_str().unwrap_or("Unknown error").to_owned(),
                    recoverable: false,
                    metadata: None,
                    usage,
                }));
                yield super::StepItem::Done(None);
                return;
            }
            if kind == "response.created" && !stream_started {
                stream_started = true;
                yield super::StepItem::Event(event(StreamEventKind::StreamStart {
                    provider: provider.clone(),
                    model: data["response"]["model"].as_str().unwrap_or(&request.model).to_owned(),
                    metadata: None,
                }));
                continue;
            }
            if kind == "response.output_text.delta" {
                let delta = data["delta"].as_str().unwrap_or_default().to_owned();
                text.push_str(&delta);
                if !delta.is_empty() {
                    if !text_started {
                        text_started = true;
                        yield super::StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                    }
                    yield super::StepItem::Event(event(StreamEventKind::TextDelta { message_id: message_id.clone(), delta }));
                }
                continue;
            }
            if kind == "response.output_text.annotation.added" {
                let annotation = &data["annotation"];
                if annotation["type"] == "url_citation" {
                    yield super::StepItem::Event(event(StreamEventKind::Citation {
                        message_id: message_id.clone(),
                        citation: crate::data::UrlCitation {
                            url: annotation["url"].as_str().unwrap_or_default().to_owned(),
                            title: annotation["title"].as_str().map(str::to_owned),
                            start_index: annotation["start_index"].as_u64(),
                            end_index: annotation["end_index"].as_u64(),
                        },
                    }));
                }
                continue;
            }
            if kind == "response.output_text.done" && text_started {
                yield super::StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
                text_started = false;
                message_id = event_id();
                continue;
            }
            if kind == "response.reasoning_summary_text.delta" || kind == "response.reasoning_text.delta" {
                let delta = data["delta"].as_str().unwrap_or_default().to_owned();
                if !delta.is_empty() {
                    if reasoning_id.is_empty() {
                        reasoning_id = event_id();
                        yield super::StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                    }
                    yield super::StepItem::Event(event(StreamEventKind::ReasoningDelta {
                        reasoning_id: reasoning_id.clone(),
                        delta,
                        summary: None,
                    }));
                }
                continue;
            }
            let item_type = data["item"]["type"].as_str().unwrap_or_default().to_owned();
            if kind == "response.output_item.done" && item_type == "reasoning" {
                reasoning_items.push(data["item"].clone());
                if !reasoning_id.is_empty() {
                    yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd {
                        reasoning_id: std::mem::take(&mut reasoning_id),
                        summary: None,
                    }));
                }
                continue;
            }
            if kind == "response.output_item.done" && item_type != "function_call" && item_type.ends_with("_call") {
                yield super::StepItem::Event(event(StreamEventKind::ProviderTool {
                    item_id: data["item"]["id"].as_str().unwrap_or_default().to_owned(),
                    tool_type: item_type.clone(),
                    data: data["item"].clone(),
                    status: "completed".to_owned(),
                    provider: provider.clone(),
                }));
                continue;
            }
            if let Some((tool_type, status)) = provider_tool_progress(&kind) {
                yield super::StepItem::Event(event(StreamEventKind::ProviderTool {
                    item_id: data["item_id"].as_str().unwrap_or_default().to_owned(),
                    tool_type,
                    data: data.clone(),
                    status,
                    provider: provider.clone(),
                }));
                continue;
            }
            if item_type == "function_call" && kind == "response.output_item.added" {
                let id = data["item"]["id"].as_str().unwrap_or_default().to_owned();
                let name = data["item"]["name"].as_str().unwrap_or_default().to_owned();
                let reasoning = reasoning_items.last().cloned();
                pending.push((id.clone(), data["item"]["call_id"].as_str().map(str::to_owned), name.clone(), String::new(), reasoning));
                if !id.is_empty() && !name.is_empty() {
                    yield super::StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: id, tool_name: name }));
                }
                continue;
            }
            if kind == "response.function_call_arguments.delta" {
                let id = data["item_id"].as_str().unwrap_or_default();
                let delta = data["delta"].as_str().unwrap_or_default().to_owned();
                if let Some(call) = pending.iter_mut().find(|call| call.0 == id) {
                    call.3.push_str(&delta);
                    if !delta.is_empty() && !call.2.is_empty() {
                        yield super::StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: id.to_owned(), delta }));
                    }
                }
                continue;
            }
            if kind == "response.function_call_arguments.done" {
                let id = data["item_id"].as_str().unwrap_or_default();
                let arguments = data["arguments"].as_str().unwrap_or_default();
                if let Some(call) = pending.iter_mut().find(|call| call.0 == id) {
                    if !arguments.is_empty() {
                        call.3 = arguments.to_owned();
                    }
                    let parsed = serde_json::from_str::<Map<String, Value>>(if call.3.is_empty() { "{}" } else { &call.3 })
                        .unwrap_or_default();
                    let mut tool_call = ToolCall::new(call.0.clone(), call.2.clone(), parsed);
                    tool_call.result_id = call.1.clone();
                    if let Some(reasoning) = &call.4 {
                        tool_call.reasoning_id = reasoning["id"].as_str().map(str::to_owned);
                        tool_call.reasoning_summary = Some(reasoning["summary"].clone());
                        tool_call.reasoning_encrypted_content = reasoning["encrypted_content"].as_str().map(str::to_owned);
                    }
                    tool_calls.push(tool_call.clone());
                    yield super::StepItem::Event(event(StreamEventKind::ToolCall { tool_call }));
                }
                continue;
            }
            if kind == "response.completed" || kind == "response.incomplete" {
                response_data = data["response"].clone();
            }
        }

        if response_data.is_null() {
            yield super::StepItem::Done(None);
            return;
        }
        let mut parsed = parse(&response_data, &request);
        parsed.text = text;
        parsed.tool_calls = tool_calls;
        yield super::StepItem::Done(Some(parsed));
    }
    .boxed()
}

/// A function call being streamed: its ID, call ID, name, arguments so far, and the reasoning
/// item before it.
type PendingCall = (String, Option<String>, String, String, Option<Value>);

/// `response.{type}_call[_code].{status}`: a provider tool's progress.
fn provider_tool_progress(kind: &str) -> Option<(String, String)> {
    let rest = kind.strip_prefix("response.")?;
    let (head, status) = rest.split_once('.')?;
    let (tool, code) = match head.strip_suffix("_code") {
        Some(tool) => (tool, true),
        None => (head, false),
    };
    if !tool.ends_with("_call") || tool == "function_call" || !tool.chars().all(|c| c.is_ascii_lowercase() || c == '_')
    {
        return None;
    }
    Some((
        tool.to_owned(),
        if code {
            format!("code_{status}")
        } else {
            status.to_owned()
        },
    ))
}

/// `ParsesTextResponses::parseTextResponse`.
fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let output = data["output"].as_array().cloned().unwrap_or_default();

    let text: String = output
        .iter()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter(|part| part["type"] == "output_text")
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect::<Vec<_>>()
        .join("");

    let tool_calls: Vec<ToolCall> = output
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| {
            let arguments = item["arguments"]
                .as_str()
                .and_then(|arguments| serde_json::from_str::<Map<String, Value>>(arguments).ok())
                .unwrap_or_default();
            let mut call = ToolCall::new(
                item["id"].as_str().unwrap_or_default(),
                item["name"].as_str().unwrap_or_default(),
                arguments,
            );
            call.result_id = item["call_id"].as_str().map(str::to_owned);
            call
        })
        .collect();

    let usage = usage_of(data);

    let structured = request.schema.as_ref().map(|_| decode_structured_output(&text));

    StepResponse {
        text,
        finish_reason: finish_reason(data, &output),
        tool_calls,
        usage,
        meta: Meta::new(
            request.provider.name(),
            data["model"].as_str().unwrap_or(&request.model),
        ),
        structured,
        replay_blocks: output,
        continuation_token: data["id"].as_str().filter(|id| !id.is_empty()).map(str::to_owned),
        ..StepResponse::default()
    }
}

/// `extractUsage`.
fn usage_of(data: &Value) -> TextUsage {
    let usage = &data["usage"];
    TextUsage {
        input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: usage["input_tokens_details"]["cached_tokens"].as_u64(),
        cache_write_input_tokens: usage["input_tokens_details"]["cache_write_tokens"].as_u64(),
        reasoning_tokens: usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
    }
}

/// `extractFinishReason`.
fn finish_reason(data: &Value, output: &[Value]) -> FinishReason {
    if data["status"] == "incomplete" {
        return match data["incomplete_details"]["reason"].as_str() {
            Some("max_output_tokens") => FinishReason::Length,
            Some("content_filter") => FinishReason::ContentFilter,
            _ => FinishReason::Unknown,
        };
    }
    if output.iter().any(|item| item["type"] == "function_call") {
        return FinishReason::ToolCalls;
    }
    match data["status"].as_str() {
        Some("failed") => FinishReason::Error,
        Some("completed") | None => match output.last().map(|item| item["type"].as_str().unwrap_or_default()) {
            Some("message") | None => FinishReason::Stop,
            Some(_) => FinishReason::Unknown,
        },
        Some(_) => FinishReason::Unknown,
    }
}

/// `OpenAiGateway::generateEmbeddings`.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    provider_options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<EmbeddingsResponse> {
    let mut body = provider_options.clone();
    body.insert("model".into(), json!(model));
    let input: Vec<Value> = inputs
        .iter()
        .map(|input| match input {
            crate::embeddings::EmbeddingInput::Text(text) => json!(text),
            crate::embeddings::EmbeddingInput::File(file) => file.to_array(),
        })
        .collect();
    body.insert("input".into(), Value::Array(input));
    body.insert("dimensions".into(), json!(dimensions));
    let body = Value::Object(body);

    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        with_headers(request(provider, timeout), headers)
            .post("embeddings")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;

    let mut items = data["data"].as_array().cloned().unwrap_or_default();
    items.sort_by_key(|item| item["index"].as_u64().unwrap_or(0));
    let embeddings = items
        .iter()
        .map(|item| {
            item["embedding"]
                .as_array()
                .map(|values| values.iter().filter_map(Value::as_f64).collect())
                .unwrap_or_default()
        })
        .collect();

    Ok(EmbeddingsResponse {
        embeddings,
        usage: Usage {
            input_tokens: data["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
            output_tokens: 0,
        },
        meta: Meta::new(provider.name(), model),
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

fn form_value(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "1".to_owned(),
        Value::Bool(false) => String::new(),
        other => other.to_string(),
    }
}

/// `OpenAiGateway::generateImage()`: `images/generations`, or `images/edits` with attachments.
pub(crate) async fn generate_image(
    provider: &Provider,
    prompt: &crate::media::ImagePrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::ImageResponse> {
    use crate::media::{GeneratedImage, ImageResponse, ImageUsage};

    if provider.driver() == "xai" {
        // `XaiImageGateway::generateImage()`.
        let mut body = prompt.provider_options.clone();
        body.insert("model".into(), json!(prompt.model));
        body.insert("prompt".into(), json!(prompt.prompt));
        body.insert("response_format".into(), json!("b64_json"));
        if let Some(size) = prompt.size.as_deref().filter(|size| !size.is_empty()) {
            body.insert("aspect_ratio".into(), json!(size));
        }
        let resolution = match prompt.quality.as_deref() {
            Some("low" | "1K") => Some("1k"),
            Some("medium" | "2K" | "high" | "4K") => Some("2k"),
            _ => None,
        };
        if let Some(resolution) = resolution {
            body.insert("resolution".into(), json!(resolution));
        }
        let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
            with_headers(request(provider, prompt.timeout.unwrap_or(120)), &headers)
                .post("images/generations")
                .json(&body)
        })
        .await
        .map_err(|error| xai_error(error, provider.name()))?;
        let data = json_body(&response)?;
        return Ok(ImageResponse {
            images: data["data"]
                .as_array()
                .map(|images| {
                    images
                        .iter()
                        .map(|image| {
                            GeneratedImage::new(image["b64_json"].as_str().unwrap_or_default(), Some("image/jpeg"))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            usage: ImageUsage::default(),
            meta: Meta::new(provider.name(), &prompt.model),
        });
    }

    let model = prompt.model.as_str();
    let mut options = prompt.provider_options.clone();
    let has_attachments = !prompt.attachments.is_empty();
    if provider.driver() == "azure" && has_attachments {
        return Err(crate::error::AiError::Unsupported("Azure OpenAI does not support image editing.".into()).into());
    }
    if !has_attachments && options.contains_key("mask") {
        return Err(crate::error::AiError::InvalidArgument(
            "An image mask can only be used when editing an attached image.".into(),
        )
        .into());
    }
    // Azure always asks for low moderation and never for a response format.
    let gpt_image =
        provider.driver() == "azure" || model.starts_with("gpt-image") || model.starts_with("chatgpt-image");
    // `defaultImageOptions()`.
    let size = prompt.size.as_deref().map(|size| match size {
        "1:1" => "1024x1024",
        "2:3" => "1024x1536",
        "3:2" => "1536x1024",
        other => other,
    });
    let timeout = prompt.timeout.unwrap_or(120);

    let response = if has_attachments {
        let mask = options.remove("mask");
        let mut images = Vec::new();
        for attachment in &prompt.attachments {
            images.push(attachment.content().await?);
        }
        let mask = match mask {
            Some(mask) => {
                let file = serde_json::from_value::<crate::files::File>(mask.clone())
                    .ok()
                    .or_else(|| crate::files::File::from_array(&mask))
                    .ok_or_else(|| {
                        crate::error::AiError::InvalidArgument("Unsupported image attachment type [mask]".into())
                    })?;
                Some(file.content().await?)
            }
            None => None,
        };
        let mut fields: Vec<(String, String)> = options
            .iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(key, value)| (key.clone(), form_value(value)))
            .collect();
        let mut set = |key: &str, value: Option<String>| {
            fields.retain(|(existing, _)| existing != key);
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                fields.push((key.to_owned(), value));
            }
        };
        set("model", Some(model.to_owned()));
        set("prompt", Some(prompt.prompt.clone()));
        set("size", size.map(str::to_owned));
        set("quality", prompt.quality.clone());
        if gpt_image {
            set(
                "moderation",
                Some(options.get("moderation").map_or_else(|| "low".to_owned(), form_value)),
            );
        } else {
            set("response_format", Some("b64_json".to_owned()));
        }
        let field = if gpt_image { "image[]" } else { "image" };
        send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
            let mut request = with_headers(request(provider, timeout), &headers).post("images/edits");
            for image in &images {
                request = request.attach(
                    field,
                    laravel::http::client::Attachment::from_data(image.clone(), "image.png"),
                );
            }
            if let Some(mask) = &mask {
                request = request.attach(
                    "mask",
                    laravel::http::client::Attachment::from_data(mask.clone(), "mask.png"),
                );
            }
            request.form(fields.clone())
        })
        .await?
    } else {
        let mut body = options.clone();
        body.insert("model".into(), json!(model));
        body.insert("prompt".into(), json!(prompt.prompt));
        if let Some(size) = size {
            body.insert("size".into(), json!(size));
        }
        if let Some(quality) = &prompt.quality {
            body.insert("quality".into(), json!(quality));
        }
        if gpt_image {
            body.insert(
                "moderation".into(),
                options.get("moderation").cloned().unwrap_or_else(|| json!("low")),
            );
        } else {
            body.insert("response_format".into(), json!("b64_json"));
        }
        send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
            with_headers(request(provider, timeout), &headers)
                .post("images/generations")
                .json(&body)
        })
        .await?
    };

    let data = json_body(&response)?;
    let usage = &data["usage"];
    Ok(ImageResponse {
        images: data["data"]
            .as_array()
            .map(|images| {
                images
                    .iter()
                    .map(|image| GeneratedImage::new(image["b64_json"].as_str().unwrap_or_default(), Some("image/png")))
                    .collect()
            })
            .unwrap_or_default(),
        usage: ImageUsage {
            text: TextUsage {
                input_tokens: usage["input_tokens"].as_u64().unwrap_or(0),
                output_tokens: usage["output_tokens"].as_u64().unwrap_or(0),
                cache_read_input_tokens: usage["input_tokens_details"]["cached_tokens"].as_u64(),
                ..TextUsage::default()
            },
            image_input_tokens: usage["input_tokens_details"]["image_tokens"].as_u64(),
            image_output_tokens: usage["output_tokens_details"]["image_tokens"].as_u64(),
        },
        meta: Meta::new(provider.name(), model),
    })
}

/// `OpenAiGateway::generateAudio()`: `audio/speech`, as MP3.
pub(crate) async fn generate_audio(
    provider: &Provider,
    prompt: &crate::media::AudioPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::AudioResponse> {
    use base64::Engine;

    let voice = match prompt.voice.as_str() {
        "default-male" => json!("ash"),
        "default-female" => json!("alloy"),
        voice if voice.starts_with("voice_") => json!({ "id": voice }),
        voice => json!(voice),
    };
    let mut body = Map::new();
    body.insert("speed".into(), json!(1.0));
    for (key, value) in &prompt.provider_options {
        body.insert(key.clone(), value.clone());
    }
    body.insert("model".into(), json!(prompt.model));
    body.insert("input".into(), json!(prompt.text));
    body.insert("voice".into(), voice);
    body.insert("response_format".into(), json!("mp3"));
    if let Some(instructions) = prompt.instructions.as_deref().filter(|text| !text.is_empty()) {
        body.insert("instructions".into(), json!(instructions));
    }
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        with_headers(request(provider, prompt.timeout), &headers)
            .post("audio/speech")
            .json(&body)
    })
    .await?;
    Ok(crate::media::AudioResponse::new(
        base64::engine::general_purpose::STANDARD.encode(response.bytes()),
        Usage::default(),
        Meta::new(provider.name(), &prompt.model),
        Some("audio/mpeg"),
    ))
}

/// `OpenAiGateway::generateTranscription()`: `audio/transcriptions`.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    prompt: &crate::media::TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::TranscriptionResponse> {
    use crate::error::AiError;
    use crate::media::{TranscriptionResponse, TranscriptionSegment, TranscriptionUsage};

    let mut model = prompt.model.clone();
    let uses_languages = model.starts_with("gpt-transcribe");
    if uses_languages && prompt.diarize {
        return Err(AiError::Unsupported(format!("OpenAI model [{model}] does not support diarization.")).into());
    }
    let mut options = prompt.provider_options.clone();
    let has_prompt = options
        .get("prompt")
        .is_some_and(|value| !value.is_null() && value.as_str() != Some("") && value != &json!([]));
    if prompt.diarize && has_prompt {
        return Err(AiError::Unsupported(
            "OpenAI does not support the `prompt` option for diarized transcriptions.".into(),
        )
        .into());
    }
    if provider.driver() == "openai" && !prompt.diarize {
        model = model.replace("-diarize", "");
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut languages = Vec::new();
    if uses_languages {
        let given = match &prompt.language {
            Some(language) => Some(json!(language)),
            None => options.get("languages").or_else(|| options.get("language")).cloned(),
        };
        languages = match given {
            Some(Value::Array(values)) => values.iter().map(form_value).collect(),
            Some(Value::Null) | None => Vec::new(),
            Some(value) => vec![form_value(&value)],
        };
        options.remove("language");
        options.remove("languages");
    }
    for (key, value) in &options {
        if !value.is_null() {
            fields.push((key.clone(), form_value(value)));
        }
    }
    for language in languages {
        fields.push(("languages[]".into(), language));
    }
    let mut set = |key: &str, value: Option<String>| {
        fields.retain(|(existing, _)| existing != key);
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            fields.push((key.to_owned(), value));
        }
    };
    set("model", Some(model.clone()));
    set("language", if uses_languages { None } else { prompt.language.clone() });
    set(
        "response_format",
        Some(if prompt.diarize { "diarized_json" } else { "json" }.to_owned()),
    );

    let content = prompt.audio.content().await?;
    let mime = prompt.audio.mime_type(Some(&content));
    let file_name = crate::media::audio_filename(&prompt.audio, mime.as_deref());
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        let mut attachment = laravel::http::client::Attachment::from_data(content.clone(), file_name.clone());
        if let Some(mime) = &mime {
            attachment = attachment.mime(mime.clone());
        }
        with_headers(request(provider, prompt.timeout.unwrap_or(30)), &headers)
            .post("audio/transcriptions")
            .attach("file", attachment)
            .form(fields.clone())
    })
    .await?;
    let data = json_body(&response)?;
    Ok(TranscriptionResponse {
        text: data["text"].as_str().unwrap_or_default().to_owned(),
        segments: data["segments"]
            .as_array()
            .map(|segments| {
                segments
                    .iter()
                    .map(|segment| TranscriptionSegment {
                        text: segment["text"].as_str().unwrap_or_default().to_owned(),
                        speaker: segment["speaker"].as_str().unwrap_or_default().to_owned(),
                        start_seconds: segment["start"].as_f64().unwrap_or(0.0),
                        end_seconds: segment["end"].as_f64().unwrap_or(0.0),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        usage: TranscriptionUsage {
            text: TextUsage::new(
                data["usage"]["input_tokens"].as_u64().unwrap_or(0),
                data["usage"]["output_tokens"].as_u64().unwrap_or(0),
            ),
            audio_seconds: data["usage"]["seconds"].as_f64().or_else(|| data["duration"].as_f64()),
        },
        meta: Meta::new(provider.name(), &model),
    })
}

/// `HandlesXaiErrors::isInvalidApiKey()`: xAI also answers a wrong key with `400` and an
/// `Incorrect API key` error.
pub(crate) fn xai_error(error: laravel::Error, provider: &str) -> laravel::Error {
    if let Some(crate::error::AiError::Provider(message)) = error.downcast_ref::<crate::error::AiError>()
        && let Some(body) = message.strip_prefix("HTTP request returned status code 400: ")
        && serde_json::from_str::<Value>(body.trim_end_matches(" (truncated...)"))
            .ok()
            .and_then(|body| {
                body["error"]
                    .as_str()
                    .map(|error| error.starts_with("Incorrect API key"))
            })
            .unwrap_or_else(|| body.contains("\"error\":\"Incorrect API key"))
    {
        return crate::error::AiError::InvalidApiKey {
            provider: provider.to_owned(),
            message: message.clone(),
        }
        .into();
    }
    error
}
