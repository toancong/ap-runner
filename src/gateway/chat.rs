//! The Chat Completions API: `OpenAiCompatibleGateway` and the concerns DeepSeek, Groq, Mistral,
//! Ollama and OpenRouter share with it (`MapsChatCompletionMessages`, `MapsChatCompletionTools`,
//! `PerformsChatCompletionSteps`, `HandlesTextStreaming`).

use serde_json::{Map, Value, json};

use super::{
    DEFAULT_ERROR_HANDLING, ErrorHandling, StepRequest, StepResponse, client, decode_structured_output, json_body,
    send, tool_definitions,
};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall};
use crate::error::AiError;
use crate::files::{FileKind, FileSource};
use crate::lab::Provider;
use crate::messages::Message;
use crate::schema::ObjectSchema;

/// How a provider differs from plain Chat Completions.
pub(crate) struct Flavor {
    /// The class name in errors, such as `OpenAiCompatible`.
    pub label: &'static str,
    /// The error prefix of invalid responses, such as `OpenAI-compatible`.
    pub error_label: &'static str,
    /// The default base URL, or `None` when one must be configured.
    pub default_url: Option<&'static str>,
    /// Whether tools may be strict.
    pub strict_tools: bool,
    /// The default `stream_options`.
    pub stream_options: Option<Value>,
    /// The error handling.
    pub errors: &'static ErrorHandling,
}

pub(crate) const OPENAI_COMPATIBLE: Flavor = Flavor {
    label: "OpenAiCompatible",
    error_label: "OpenAI-compatible",
    default_url: None,
    strict_tools: false,
    stream_options: None,
    errors: &DEFAULT_ERROR_HANDLING,
};

/// The Chat Completions flavor of a driver.
pub(crate) fn flavor(driver: &str) -> Option<&'static Flavor> {
    match driver {
        "openai-compatible" => Some(&OPENAI_COMPATIBLE),
        _ => None,
    }
}

/// `CreatesOpenAiCompatibleClient::client()`.
pub(crate) fn request(
    provider: &Provider,
    flavor: &Flavor,
    timeout: u64,
) -> laravel::Result<laravel::http::client::PendingRequest> {
    let url = provider
        .config()
        .url
        .clone()
        .filter(|url| !url.trim().is_empty())
        .or_else(|| flavor.default_url.map(str::to_owned))
        .ok_or_else(|| {
            AiError::InvalidArgument(format!(
                "The [{}] openai-compatible provider requires a 'url' to be configured.",
                provider.name()
            ))
        })?;
    let mut headers = Vec::new();
    if let Some(key) = provider.config().key.clone().filter(|key| !key.is_empty()) {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    Ok(client(provider, url.trim_end_matches('/'), headers, timeout))
}

/// `MapsAttachments::mapAttachments()`: images only, inlined unless remote.
fn attachment(file: &crate::files::File, flavor: &Flavor) -> laravel::Result<Value> {
    if file.kind != FileKind::Image {
        return Err(AiError::InvalidArgument(format!(
            "{} does not support document attachments. Only image attachments are supported.",
            flavor.label
        ))
        .into());
    }
    let url = match &file.source {
        FileSource::Remote { url } => url.clone(),
        FileSource::Base64 { data } => format!("data:{};base64,{data}", file.mime.as_deref().unwrap_or("image/png")),
        _ => {
            return Err(AiError::InvalidArgument(format!(
                "{} does not support document attachments. Only image attachments are supported.",
                flavor.label
            ))
            .into());
        }
    };
    Ok(json!({ "type": "image_url", "image_url": { "url": url } }))
}

/// `mapMessagesToChat()`.
pub(crate) fn messages(request: &StepRequest, flavor: &Flavor) -> laravel::Result<Vec<Value>> {
    let mut chat = Vec::new();
    if !request.instructions.is_empty() {
        chat.push(json!({ "role": "system", "content": request.instructions }));
    }
    for message in &request.messages {
        match message {
            Message::User { content, attachments } => {
                if attachments.is_empty() {
                    chat.push(json!({ "role": "user", "content": content }));
                } else {
                    let mut parts = vec![json!({ "type": "text", "text": content })];
                    for file in attachments {
                        parts.push(attachment(file, flavor)?);
                    }
                    chat.push(json!({ "role": "user", "content": parts }));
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
                if !content.is_empty() {
                    assistant.insert("content".into(), json!(content));
                }
                if !tool_calls.is_empty() {
                    let calls: Vec<Value> = tool_calls
                        .iter()
                        .map(|call| {
                            let arguments = if call.arguments.is_empty() {
                                "{}".to_owned()
                            } else {
                                Value::Object(call.arguments.clone()).to_string()
                            };
                            json!({
                                "id": call.result_id.clone().unwrap_or_else(|| call.id.clone()),
                                "type": "function",
                                "function": { "name": call.name, "arguments": arguments },
                            })
                        })
                        .collect();
                    assistant.insert("tool_calls".into(), Value::Array(calls));
                    // `mapReasoningReplay()`.
                    if let Some(Value::Object(block)) = replay_blocks.iter().find(|block| block["type"] == "reasoning")
                    {
                        for (key, value) in block {
                            if key != "type" {
                                assistant.insert(key.clone(), value.clone());
                            }
                        }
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
    Ok(chat)
}

/// `buildStepBody()`.
pub(crate) fn body(request: &StepRequest, flavor: &Flavor) -> laravel::Result<Map<String, Value>> {
    if let Some(tool) = request.tools.provider_tools.first() {
        return Err(AiError::Unsupported(format!(
            "{} does not support [{}] provider tools.",
            flavor.label,
            provider_tool_class(tool)
        ))
        .into());
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    let tools: Vec<Value> = tool_definitions(&request.tools)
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
            if tool.strict && flavor.strict_tools {
                definition["function"]["strict"] = json!(true);
            }
            definition
        })
        .collect();
    if !tools.is_empty() {
        body.insert("tool_choice".into(), super::completions::tool_choice(&request.options));
        body.insert("tools".into(), Value::Array(tools));
    }
    body.insert("messages".into(), Value::Array(messages(request, flavor)?));
    if let Some(properties) = &request.schema {
        let strict = request.options.strict;
        let mut schema = ObjectSchema::new(properties.clone()).strict(strict).to_schema();
        let name = schema
            .as_object_mut()
            .and_then(|schema| schema.remove("name"))
            .and_then(|name| name.as_str().map(str::to_owned))
            .unwrap_or_else(|| "schema_definition".to_owned());
        body.insert(
            "response_format".into(),
            json!({ "type": "json_schema", "json_schema": { "name": name, "schema": schema, "strict": strict } }),
        );
    }
    if let Some(max_tokens) = request.options.max_tokens {
        body.insert("max_tokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.options.temperature {
        body.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.options.top_p {
        body.insert("top_p".into(), json!(top_p));
    }
    if let Some(options) = &request.options.provider_options {
        for (key, value) in options {
            body.insert(key.clone(), value.clone());
        }
    }
    Ok(body)
}

fn provider_tool_class(tool: &crate::provider_tools::ProviderTool) -> &'static str {
    use crate::provider_tools::ProviderTool;
    match tool {
        ProviderTool::WebSearch(_) => "WebSearch",
        ProviderTool::WebFetch(_) => "WebFetch",
        ProviderTool::CodeExecution(_) => "CodeExecution",
        ProviderTool::FileSearch(_) => "FileSearch",
        ProviderTool::ToolSearch(_) => "ToolSearch",
    }
}

/// `validateTextResponse()`.
fn validate(data: &Value, flavor: &Flavor) -> laravel::Result<()> {
    let empty = match data {
        Value::Null => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    };
    if empty || data.get("error").is_some() {
        return Err(laravel::Error::msg(format!(
            "{} Error: [{}] {}",
            flavor.error_label,
            data["error"]["type"].as_str().unwrap_or("unknown"),
            data["error"]["message"].as_str().unwrap_or("Unknown error.")
        )));
    }
    Ok(())
}

/// `extractUsage()`.
pub(crate) fn usage_of(data: &Value) -> TextUsage {
    let usage = &data["usage"];
    TextUsage {
        input_tokens: usage["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: usage["prompt_tokens_details"]["cached_tokens"].as_u64(),
        cache_write_input_tokens: None,
        reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"].as_u64(),
    }
}

/// `extractFinishReason()`.
pub(crate) fn finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    }
}

fn parse_arguments(arguments: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(if arguments.is_empty() { "{}" } else { arguments })
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

/// `parseTextResponse()`.
pub(crate) fn parse(data: &Value, provider: &Provider, structured: bool) -> StepResponse {
    let choice = &data["choices"][0];
    let message = &choice["message"];
    let text = message["content"].as_str().unwrap_or_default().to_owned();
    let tool_calls: Vec<ToolCall> = message["tool_calls"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|call| {
            let id = call["id"].as_str().unwrap_or_default().to_owned();
            let mut tool_call = ToolCall::new(
                id.clone(),
                call["function"]["name"].as_str().unwrap_or_default(),
                parse_arguments(call["function"]["arguments"].as_str().unwrap_or("{}")),
            );
            tool_call.result_id = call["id"].as_str().map(str::to_owned);
            tool_call
        })
        .collect();
    let reason = finish_reason(choice["finish_reason"].as_str().unwrap_or_default());
    let field = if message.get("reasoning_content").is_some() {
        "reasoning_content"
    } else {
        "reasoning"
    };
    let reasoning = message[field].as_str().unwrap_or_default().to_owned();
    StepResponse {
        finish_reason: if !tool_calls.is_empty() && reason == FinishReason::Stop {
            FinishReason::ToolCalls
        } else {
            reason
        },
        tool_calls,
        usage: usage_of(data),
        meta: Meta::new(provider.name(), data["model"].as_str().unwrap_or_default()),
        structured: structured.then(|| decode_structured_output(&text)),
        replay_blocks: if reasoning.is_empty() {
            Vec::new()
        } else {
            vec![json!({ "type": "reasoning", field: reasoning })]
        },
        reasoning,
        text,
        continuation_token: None,
    }
}

/// `PerformsChatCompletionSteps::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest, flavor: &Flavor) -> laravel::Result<StepResponse> {
    let body = Value::Object(body(request, flavor)?);
    let response = send(request.provider.name(), flavor.errors, || {
        // The URL was checked when the body was built.
        match self::request(&request.provider, flavor, request.timeout) {
            Ok(client) => client.post("chat/completions").json(&body),
            Err(_) => laravel::http::client::post("chat/completions"),
        }
    })
    .await?;
    let data = json_body(&response)?;
    validate(&data, flavor)?;
    Ok(parse(&data, &request.provider, request.schema.is_some()))
}

/// `generateStreamStep()` and `HandlesTextStreaming::processTextStream()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String, flavor: &'static Flavor) -> super::StepStream {
    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    Box::pin(async_stream::try_stream! {
        let mut body = body(&request, flavor)?;
        body.insert("stream".into(), json!(true));
        let stream_options = request.provider.config().get("stream_options").cloned().or_else(|| flavor.stream_options.clone());
        if let Some(options) = stream_options.filter(|options| options.as_object().is_some_and(|options| !options.is_empty())) {
            body.insert("stream_options".into(), options);
        }
        let body = Value::Object(body);
        let client = self::request(&request.provider, flavor, request.timeout)?;
        let response = super::send_stream(request.provider.name(), flavor.errors, || client.clone().post("chat/completions").json(&body)).await?;
        let provider = request.provider.name().to_owned();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());

        let message_id = event_id();
        let mut reasoning_id: Option<String> = None;
        let mut started = false;
        let mut text_started = false;
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut reasoning_field = "reasoning";
        let mut pending: Vec<(String, String, String)> = Vec::new();
        let mut usage: Option<TextUsage> = None;
        let mut reason: Option<String> = None;
        let mut model = request.model.clone();

        let mut events = response.events();
        while let Some(sse) = events.next().await {
            let sse = sse?;
            if sse.data().trim() == "[DONE]" {
                continue;
            }
            let Ok(data) = serde_json::from_str::<Value>(sse.data()) else { continue };
            if data.get("error").is_some() {
                yield super::StepItem::Event(event(StreamEventKind::Error {
                    code: data["error"]["code"].as_str().map_or_else(|| data["error"]["code"].to_string().replace("null", "unknown_error"), str::to_owned),
                    message: data["error"]["message"].as_str().unwrap_or("Unknown error").to_owned(),
                    recoverable: false,
                    metadata: None,
                    usage: None,
                }));
                yield super::StepItem::Done(None);
                return;
            }
            let choice = &data["choices"][0];
            if choice.is_null() {
                if data.get("usage").is_some_and(|usage| !usage.is_null()) {
                    usage = Some(usage_of(&data));
                }
                continue;
            }
            let delta = &choice["delta"];
            if !started {
                started = true;
                model = data["model"].as_str().unwrap_or(&request.model).to_owned();
                yield super::StepItem::Event(event(StreamEventKind::StreamStart { provider: provider.clone(), model: model.clone(), metadata: None }));
            }
            let reasoning_delta = delta["reasoning_content"].as_str().or_else(|| delta["reasoning"].as_str()).unwrap_or_default().to_owned();
            if !reasoning_delta.is_empty() {
                reasoning_field = if delta.get("reasoning_content").is_some() { "reasoning_content" } else { "reasoning" };
                reasoning.push_str(&reasoning_delta);
                if reasoning_id.is_none() {
                    let id = event_id();
                    reasoning_id = Some(id.clone());
                    yield super::StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: id }));
                }
                yield super::StepItem::Event(event(StreamEventKind::ReasoningDelta {
                    reasoning_id: reasoning_id.clone().unwrap_or_default(),
                    delta: reasoning_delta,
                    summary: None,
                }));
            }
            let content = delta["content"].as_str().unwrap_or_default().to_owned();
            if reasoning_id.is_some() && (!content.is_empty() || delta.get("tool_calls").is_some()) {
                yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: reasoning_id.take().unwrap_or_default(), summary: None }));
            }
            if !content.is_empty() {
                if !text_started {
                    text_started = true;
                    yield super::StepItem::Event(event(StreamEventKind::TextStart { message_id: message_id.clone() }));
                }
                text.push_str(&content);
                yield super::StepItem::Event(event(StreamEventKind::TextDelta { message_id: message_id.clone(), delta: content }));
            }
            for call in delta["tool_calls"].as_array().cloned().unwrap_or_default() {
                let index = match call["index"].as_u64() {
                    Some(index) => usize::try_from(index).unwrap_or(0),
                    // `inferToolCallIndex()`.
                    None => {
                        let starts_new = match pending.last() {
                            None => true,
                            Some(last) => match call["id"].as_str() {
                                Some(id) => id != last.0,
                                None => call["function"].get("name").is_some() && !last.1.is_empty(),
                            },
                        };
                        if starts_new { pending.len() } else { pending.len() - 1 }
                    }
                };
                if index >= pending.len() {
                    pending.resize(index + 1, (String::new(), String::new(), String::new()));
                    pending[index] = (
                        call["id"].as_str().unwrap_or_default().to_owned(),
                        call["function"]["name"].as_str().unwrap_or_default().to_owned(),
                        String::new(),
                    );
                    if !pending[index].0.is_empty() && !pending[index].1.is_empty() {
                        yield super::StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: pending[index].0.clone(), tool_name: pending[index].1.clone() }));
                    }
                }
                if let Some(arguments) = call["function"]["arguments"].as_str() {
                    pending[index].2.push_str(arguments);
                    if !arguments.is_empty() && !pending[index].0.is_empty() && !pending[index].1.is_empty() {
                        yield super::StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: pending[index].0.clone(), delta: arguments.to_owned() }));
                    }
                }
            }
            if let Some(finish) = choice["finish_reason"].as_str() {
                reason = Some(finish.to_owned());
            }
            if data.get("usage").is_some_and(|usage| !usage.is_null()) {
                usage = Some(usage_of(&data));
            }
        }
        if let Some(id) = reasoning_id.take() {
            yield super::StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: id, summary: None }));
        }
        if text_started {
            yield super::StepItem::Event(event(StreamEventKind::TextEnd { message_id: message_id.clone() }));
        }
        let mut tool_calls = Vec::new();
        // Some servers finish a tool turn with "stop" rather than "tool_calls".
        if !pending.is_empty() && matches!(reason.as_deref(), Some("tool_calls" | "stop")) {
            for (id, name, arguments) in &pending {
                let mut call = ToolCall::new(id.clone(), name.clone(), parse_arguments(arguments));
                call.result_id = (!id.is_empty()).then(|| id.clone());
                yield super::StepItem::Event(event(StreamEventKind::ToolCall { tool_call: call.clone() }));
                tool_calls.push(call);
            }
        }
        let finish = if tool_calls.is_empty() { finish_reason(reason.as_deref().unwrap_or_default()) } else { FinishReason::ToolCalls };
        yield super::StepItem::Done(Some(StepResponse {
            structured: request.schema.as_ref().map(|_| decode_structured_output(&text)),
            text,
            tool_calls,
            finish_reason: finish,
            usage: usage.unwrap_or_default(),
            meta: Meta::new(&provider, &model),
            replay_blocks: if reasoning.is_empty() { Vec::new() } else { vec![json!({ "type": "reasoning", reasoning_field: reasoning })] },
            reasoning: String::new(),
            continuation_token: None,
        }));
    })
}

/// `OpenAiCompatibleGateway::generateEmbeddings()`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    flavor: &Flavor,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<crate::embeddings::EmbeddingsResponse> {
    if options
        .get("encoding_format")
        .and_then(Value::as_str)
        .unwrap_or("float")
        != "float"
    {
        return Err(AiError::InvalidArgument(
            "This openai-compatible provider only supports float embedding responses.".into(),
        )
        .into());
    }
    let mut body = options.clone();
    body.insert("model".into(), json!(model));
    let input: Vec<Value> = inputs
        .iter()
        .map(|input| match input {
            crate::embeddings::EmbeddingInput::Text(text) => json!(text),
            crate::embeddings::EmbeddingInput::File(file) => file.to_array(),
        })
        .collect();
    body.insert("input".into(), Value::Array(input));
    if dimensions > 0 {
        body.insert("dimensions".into(), json!(dimensions));
    }
    let client = self::request(provider, flavor, timeout)?;
    let response = send(provider.name(), flavor.errors, || {
        let mut request = client.clone().post("embeddings").json(&body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
    })
    .await?;
    let data = json_body(&response)?;
    validate(&data, flavor)?;
    let items = data["data"].as_array().cloned().unwrap_or_default();
    if items.len() != inputs.len() {
        return Err(laravel::Error::msg(format!(
            "{} Error: [invalid_response] The response did not contain the expected number of embeddings.",
            flavor.error_label
        )));
    }
    let mut embeddings = Vec::new();
    for item in items {
        let vector: Option<Vec<f64>> = item["embedding"]
            .as_array()
            .filter(|values| !values.is_empty())
            .and_then(|values| values.iter().map(Value::as_f64).collect());
        embeddings.push(vector.ok_or_else(|| {
            laravel::Error::msg(format!(
                "{} Error: [invalid_response] The response contained an invalid embedding vector.",
                flavor.error_label
            ))
        })?);
    }
    Ok(crate::embeddings::EmbeddingsResponse {
        embeddings,
        usage: crate::data::Usage::new(data["usage"]["prompt_tokens"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}

/// `OpenAiCompatibleGateway::generateTranscription()`.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    flavor: &Flavor,
    prompt: &crate::media::TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::TranscriptionResponse> {
    use crate::media::{TranscriptionResponse, TranscriptionSegment, TranscriptionUsage};

    let mut fields: Vec<(String, String)> = vec![("model".into(), prompt.model.clone())];
    if let Some(language) = prompt.language.as_deref().filter(|language| !language.is_empty()) {
        fields.push(("language".into(), language.to_owned()));
    }
    fields.push((
        "response_format".into(),
        if prompt.diarize { "diarized_json" } else { "json" }.into(),
    ));
    for (key, value) in &prompt.provider_options {
        fields.retain(|(existing, _)| existing != key);
        fields.push((
            key.clone(),
            value.as_str().map_or_else(|| value.to_string(), str::to_owned),
        ));
    }
    let content = prompt.audio.content().await?;
    let mime = prompt.audio.mime_type(Some(&content));
    let file_name = crate::media::audio_filename(&prompt.audio, mime.as_deref());
    let client = self::request(provider, flavor, prompt.timeout.unwrap_or(30))?;
    let response = send(provider.name(), flavor.errors, || {
        let mut attachment = laravel::http::client::Attachment::from_data(content.clone(), file_name.clone());
        if let Some(mime) = &mime {
            attachment = attachment.mime(mime.clone());
        }
        let mut request = client
            .clone()
            .post("audio/transcriptions")
            .attach("file", attachment)
            .form(fields.clone());
        for (name, value) in &headers {
            request = request.header(name, value);
        }
        request
    })
    .await?;
    let data = json_body(&response)?;
    let number = |primary: &Value, fallback: &Value| primary.as_u64().or_else(|| fallback.as_u64()).unwrap_or(0);
    Ok(TranscriptionResponse {
        text: data["text"].as_str().unwrap_or_default().to_owned(),
        segments: data["segments"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|segment| TranscriptionSegment {
                text: segment["text"].as_str().unwrap_or_default().to_owned(),
                speaker: segment["speaker"].as_str().unwrap_or_default().to_owned(),
                start_seconds: segment["start"].as_f64().unwrap_or(0.0),
                end_seconds: segment["end"].as_f64().unwrap_or(0.0),
            })
            .collect(),
        usage: TranscriptionUsage {
            text: TextUsage::new(
                number(&data["usage"]["input_tokens"], &data["usage"]["prompt_tokens"]),
                number(&data["usage"]["output_tokens"], &data["usage"]["completion_tokens"]),
            ),
            audio_seconds: data["usage"]["seconds"].as_f64().or_else(|| data["duration"].as_f64()),
        },
        meta: Meta::new(provider.name(), &prompt.model),
    })
}
