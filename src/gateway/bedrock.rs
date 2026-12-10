//! Amazon Bedrock: `Laravel\Ai\Gateway\Bedrock\BedrockTextGateway` (Converse steps, their
//! streaming and embeddings), `BedrockImageGateway` and `BedrockRerankingGateway`, over the
//! Bedrock Runtime HTTP API the AWS SDK calls.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use laravel::http::client::{self, Error as ClientError, PendingRequest, Response};
use serde_json::{Map, Value, json};

use super::bedrock_auth::{self, Auth, SigningRequest, raw_url_encode};
use super::bedrock_eventstream::Decoder;
use super::{StepItem, StepRequest, StepResponse, StepStream, decode_structured_output};
use crate::data::{FinishReason, Meta, TextUsage, ToolCall, Usage};
use crate::error::AiError;
use crate::files::{File, FileKind, FileSource};
use crate::lab::Provider;
use crate::messages::Message;
use crate::schema::{JsonSchema, ObjectSchema, Properties};

const STRUCTURED_OUTPUT_TOOL: &str = "structured_output";

/// Substring match on the model ID, so application inference profile ARNs are not detected.
const MODELS_REJECTING_FORCED_TOOL_CHOICE: [&str; 4] = [
    "claude-sonnet-5-5",
    "claude-opus-5-5",
    "claude-fable-5-1",
    "claude-mythos-5-1",
];

/// `BedrockException::$insufficientCreditPatterns`.
const INSUFFICIENT_CREDIT_PATTERNS: [&str; 6] = [
    "credit balance",
    "insufficient",
    "quota exceeded",
    "exceeded your current quota",
    "billing",
    "service quota",
];

// ---------------------------------------------------------------------------------------------
// The Bedrock Runtime client: `CreatesBedrockClient`
// ---------------------------------------------------------------------------------------------

/// A Bedrock Runtime operation on a model.
struct Operation {
    /// The SDK's command name, as its errors name it.
    name: &'static str,
    /// The path after `/model/{modelId}/`.
    suffix: &'static str,
    /// Whether it sends `Accept: application/json`, as `invokeModel` with `accept` does.
    accept: bool,
}

const CONVERSE: Operation = Operation {
    name: "Converse",
    suffix: "converse",
    accept: false,
};
const CONVERSE_STREAM: Operation = Operation {
    name: "ConverseStream",
    suffix: "converse-stream",
    accept: false,
};
const INVOKE_MODEL: Operation = Operation {
    name: "InvokeModel",
    suffix: "invoke",
    accept: true,
};

/// The provider's `headers` option, then the call's own headers: `withHeaders()` merges them
/// into the provider's configuration.
fn custom_headers(provider: &Provider, headers: &[(String, String)]) -> Vec<(String, String)> {
    provider
        .config()
        .get("headers")
        .and_then(Value::as_object)
        .map(|configured| {
            configured
                .iter()
                .filter_map(|(name, value)| value.as_str().map(|value| (name.clone(), value.to_owned())))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .into_iter()
        .chain(headers.iter().cloned())
        .collect()
}

fn set_header(headers: &mut Vec<(String, String)>, name: &str, value: String) {
    headers.retain(|(existing, _)| !existing.eq_ignore_ascii_case(name));
    headers.push((name.to_owned(), value));
}

/// The request to `https://bedrock-runtime.{region}.amazonaws.com/model/{modelId}/{operation}`,
/// authenticated as `resolveAuthConfig()` says.
async fn prepare(
    provider: &Provider,
    model: &str,
    operation: &Operation,
    body: &[u8],
    timeout: Option<u64>,
    headers: &[(String, String)],
) -> laravel::Result<(PendingRequest, String)> {
    let region = bedrock_auth::region(provider);
    let host = format!("bedrock-runtime.{region}.amazonaws.com");
    let path = format!("/model/{}/{}", raw_url_encode(model), operation.suffix);
    let url = format!("https://{host}{path}");

    let mut sent = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    if operation.accept {
        sent.push(("Accept".to_owned(), "application/json".to_owned()));
    }
    for (name, value) in custom_headers(provider, headers) {
        set_header(&mut sent, &name, value);
    }

    let auth = match bedrock_auth::resolve(provider, timeout).await {
        Ok(auth) => auth,
        Err(error) => return Err(to_ai_error(error, provider.name())),
    };
    match auth {
        Auth::Bearer(token) => set_header(&mut sent, "Authorization", format!("Bearer {token}")),
        Auth::Signed(credentials) => {
            let signed = bedrock_auth::sign(&SigningRequest {
                credentials: &credentials,
                method: "POST",
                host: &host,
                path: &path,
                query: "",
                headers: &sent,
                body,
                region: &region,
                service: "bedrock",
                amz_date: &bedrock_auth::amz_date(std::time::SystemTime::now()),
            });
            for (name, value) in signed {
                set_header(&mut sent, &name, value);
            }
        }
        Auth::Anonymous => {}
    }

    let content_type = sent
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    let mut request = client::post(url.clone());
    for (name, value) in sent
        .iter()
        .filter(|(name, _)| !name.eq_ignore_ascii_case("content-type"))
    {
        request = request.header(name, value);
    }
    if let Some(timeout) = timeout.filter(|timeout| *timeout > 0) {
        request = request.timeout(std::time::Duration::from_secs(timeout));
    }
    Ok((request.body(body.to_vec(), content_type), url))
}

/// Calls the operation, turning a failed response into the error `BedrockException` makes of the
/// SDK's exception.
async fn call(
    provider: &Provider,
    model: &str,
    operation: &Operation,
    body: &Value,
    timeout: Option<u64>,
    headers: &[(String, String)],
) -> laravel::Result<Response> {
    let bytes = serde_json::to_vec(body)?;
    let (request, url) = prepare(provider, model, operation, &bytes, timeout, headers).await?;
    let response = request
        .await
        .map_err(|error| connection_error(provider.name(), operation, &url, error))?;
    if response.successful() {
        return Ok(response);
    }
    Err(service_error(
        provider.name(),
        operation,
        &url,
        response.status(),
        response.header("x-amzn-errortype"),
        response.bytes(),
    ))
}

/// The error of a request that got no response, as the SDK wraps it: a `BedrockRuntimeException`
/// without an error code.
fn connection_error(provider: &str, operation: &Operation, url: &str, error: ClientError) -> laravel::Error {
    match error {
        ClientError::Connection(_) => AiError::Provider(format!(
            "AWS Bedrock error for provider [{provider}]: Error executing \"{}\" on \"{url}\"; AWS HTTP error: {error}",
            operation.name
        ))
        .into(),
        other => other.into(),
    }
}

/// `BedrockException::toAiException()` for a `BedrockRuntimeException` from a failed response.
fn service_error(
    provider: &str,
    operation: &Operation,
    url: &str,
    status: laravel::http::StatusCode,
    error_type: Option<&str>,
    body: &[u8],
) -> laravel::Error {
    let data: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    // `RestJsonErrorParser`: the code from `x-amzn-ErrorType`, else the body's `__type` or `code`.
    let code = error_type
        .map(|header| header.split(':').next().unwrap_or_default().to_owned())
        .or_else(|| {
            data["__type"]
                .as_str()
                .or_else(|| data["code"].as_str())
                .map(|code| code.rsplit('#').next().unwrap_or(code).to_owned())
        })
        .filter(|code| !code.is_empty());

    match code.as_deref() {
        Some("ThrottlingException") => return AiError::rate_limited(provider).into(),
        Some(
            "ServiceUnavailableException"
            | "ModelNotReadyException"
            | "ModelTimeoutException"
            | "ModelStreamErrorException"
            | "InternalServerException",
        ) => {
            return AiError::ProviderOverloaded(format!("AI provider [{provider}] is overloaded or unavailable."))
                .into();
        }
        Some("ServiceQuotaExceededException") => return AiError::insufficient_credits(provider).into(),
        _ => {}
    }

    // `WrappedHttpHandler::parseError()` around Guzzle's `RequestException` message.
    let status_code = status.as_u16();
    let label = if status.is_server_error() {
        "Server error"
    } else {
        "Client error"
    };
    let reason = status.canonical_reason().unwrap_or_default();
    let summary = body_summary(body)
        .map(|summary| format!(":\n{summary}\n"))
        .unwrap_or_default();
    let mut message = format!(
        "Error executing \"{}\" on \"{url}\"; AWS HTTP error: {label}: `POST {url}` resulted in a `{status_code} {reason}` response{summary}",
        operation.name
    );
    if let Some(code) = &code {
        let kind = if status.is_server_error() { "server" } else { "client" };
        let aws_message = data["message"]
            .as_str()
            .or_else(|| data["Message"].as_str())
            .unwrap_or_default();
        message.push_str(&format!(
            " {code} ({kind}): {aws_message} - {}",
            String::from_utf8_lossy(body)
        ));
    }
    AiError::Provider(format!("AWS Bedrock error for provider [{provider}]: {message}")).into()
}

/// Guzzle's `Message::bodySummary()`: the first 120 bytes, or nothing for a binary body.
fn body_summary(body: &[u8]) -> Option<String> {
    if body.is_empty() {
        return None;
    }
    let head = &body[..body.len().min(120)];
    let mut summary = std::str::from_utf8(head).ok()?.to_owned();
    if summary
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return None;
    }
    if body.len() > 120 {
        summary.push_str(" (truncated...)");
    }
    Some(summary)
}

/// `BedrockException::toAiException()` for an error that isn't the Bedrock Runtime's own, such as
/// failing to get credentials.
fn to_ai_error(error: laravel::Error, provider: &str) -> laravel::Error {
    if let Some(error) = error.downcast_ref::<AiError>() {
        let message = error.to_string().to_lowercase();
        if INSUFFICIENT_CREDIT_PATTERNS
            .iter()
            .any(|pattern| message.contains(pattern))
        {
            return AiError::insufficient_credits(provider).into();
        }
    }
    error
}

// ---------------------------------------------------------------------------------------------
// Converse request bodies
// ---------------------------------------------------------------------------------------------

/// PHP's truthiness of a string.
fn truthy(text: &str) -> bool {
    !text.is_empty() && text != "0"
}

/// `rejectsForcedToolChoice()`.
fn rejects_forced_tool_choice(model: &str) -> bool {
    MODELS_REJECTING_FORCED_TOOL_CHOICE
        .iter()
        .any(|name| model.contains(name))
}

/// `json_encode()`'s default output: slashes and non-ASCII escaped, empty objects as PHP's empty
/// arrays.
fn php_json(value: &Value) -> String {
    fn arrays(value: &Value) -> Value {
        match value {
            Value::Object(map) if map.is_empty() => json!([]),
            Value::Object(map) => Value::Object(map.iter().map(|(key, value)| (key.clone(), arrays(value))).collect()),
            Value::Array(items) => Value::Array(items.iter().map(arrays).collect()),
            other => other.clone(),
        }
    }
    let mut out = String::new();
    for character in arrays(value).to_string().chars() {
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

fn schema_of(properties: &Properties) -> Value {
    ObjectSchema::new(properties.clone()).to_schema()
}

/// `formatTools()`: the agent's own tools; provider tools aren't `Tool`s and are left out.
fn format_tools(request: &StepRequest) -> Vec<Value> {
    request
        .tools
        .tools
        .iter()
        .map(|tool| {
            json!({
                "toolSpec": {
                    "name": tool.name(),
                    "description": tool.description(),
                    "inputSchema": { "json": schema_of(&tool.schema(&JsonSchema)) },
                },
            })
        })
        .collect()
}

/// `buildSchemaTools()`: the synthetic structured-output tool, then the real tools.
fn schema_tools(schema: &Properties, request: &StepRequest) -> Vec<Value> {
    let mut tools = vec![json!({
        "toolSpec": {
            "name": STRUCTURED_OUTPUT_TOOL,
            "description": "Return the response as a structured JSON object matching the provided schema.",
            "inputSchema": { "json": schema_of(schema) },
        },
    })];
    tools.extend(format_tools(request));
    tools
}

/// `jsonInstruction()`.
fn json_instruction(schema: &Properties) -> String {
    format!(
        "JSON schema:\n{}\n\nYou must answer with only a JSON object that matches the JSON schema above. Do not wrap it in markdown fences or include any other text.",
        php_json(&schema_of(schema))
    )
}

/// `ToolResult::text()`.
fn tool_result_text(result: &Value) -> String {
    match result {
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => result.to_string(),
        Value::Bool(true) => "1".to_owned(),
        Value::Bool(false) | Value::Null => String::new(),
        Value::Number(number) => number.to_string(),
    }
}

/// `ensureToolInputIsObject()`: `(object) ($block['toolUse']['input'] ?? [])`.
fn ensure_tool_input_is_object(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| {
            let mut block = block.clone();
            if let Some(tool_use) = block.get_mut("toolUse").and_then(Value::as_object_mut) {
                let input = match tool_use.remove("input") {
                    Some(Value::Object(map)) => Value::Object(map),
                    Some(Value::Array(items)) => Value::Object(
                        items
                            .into_iter()
                            .enumerate()
                            .map(|(index, item)| (index.to_string(), item))
                            .collect(),
                    ),
                    Some(Value::Null) | None => json!({}),
                    Some(scalar) => json!({ "scalar": scalar }),
                };
                tool_use.insert("input".into(), input);
            }
            block
        })
        .collect()
}

/// `formatMessages()`.
async fn format_messages(messages: &[Message]) -> laravel::Result<Vec<Value>> {
    let mut formatted = Vec::new();
    for message in messages {
        formatted.push(match message {
            Message::User { content, attachments } => {
                let mut blocks = vec![json!({ "text": content })];
                for attachment in attachments {
                    blocks.push(map_attachment(attachment).await?);
                }
                json!({ "role": "user", "content": blocks })
            }
            Message::Assistant {
                content,
                tool_calls,
                replay_blocks,
                ..
            } => {
                if !replay_blocks.is_empty() {
                    json!({ "role": "assistant", "content": ensure_tool_input_is_object(replay_blocks) })
                } else {
                    let mut blocks = Vec::new();
                    if truthy(content) {
                        blocks.push(json!({ "text": content }));
                    }
                    for call in tool_calls {
                        blocks.push(json!({
                            "toolUse": {
                                "toolUseId": call.id,
                                "name": call.name,
                                "input": Value::Object(call.arguments.clone()),
                            },
                        }));
                    }
                    json!({ "role": "assistant", "content": blocks })
                }
            }
            Message::ToolResult { tool_results } => {
                let blocks: Vec<Value> = tool_results
                    .iter()
                    .map(|result| {
                        json!({
                            "toolResult": {
                                "toolUseId": result.id,
                                "content": [{ "text": tool_result_text(&result.result) }],
                            },
                        })
                    })
                    .collect();
                json!({ "role": "user", "content": blocks })
            }
        });
    }
    Ok(formatted)
}

/// PHP's class name of an attachment, as `mapAttachments()` reports an unsupported one.
fn class_name(file: &File) -> String {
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

/// The attachment's content, read as `mapAttachments()` reads each kind.
async fn content(file: &File) -> laravel::Result<Vec<u8>> {
    file.content().await
}

/// The attachment's name: the given one, or the path's base name for a local or stored file.
fn attachment_name(file: &File) -> Option<String> {
    file.name.clone().or_else(|| match &file.source {
        FileSource::Local { path } | FileSource::Stored { path, .. } => {
            Some(path.rsplit('/').next().unwrap_or(path).to_owned())
        }
        _ => None,
    })
}

/// `mimeType()`: the given type, or for a local or stored file the one its content shows, as
/// `finfo` reads it.
fn mime_of(file: &File, bytes: &[u8]) -> Option<String> {
    match file.source {
        FileSource::Base64 { .. } => file.mime.clone(),
        _ => file.mime_type(Some(bytes)),
    }
}

/// `MapsAttachments::mapAttachments()`.
async fn map_attachment(file: &File) -> laravel::Result<Value> {
    let invalid = |message: String| -> laravel::Error { AiError::InvalidArgument(message).into() };
    let local = matches!(
        file.source,
        FileSource::Base64 { .. } | FileSource::Local { .. } | FileSource::Stored { .. }
    );
    match (&file.kind, &file.source) {
        (FileKind::Document, _) if local => {
            let bytes = content(file).await?;
            let mut document = Map::new();
            if let Some(format) = document_format(file, &bytes) {
                document.insert("format".into(), json!(format));
            }
            document.insert("name".into(), json!(document_name(attachment_name(file).as_deref())));
            document.insert("source".into(), json!({ "bytes": STANDARD.encode(&bytes) }));
            Ok(json!({ "document": document }))
        }
        (FileKind::Image, _) if local => {
            let bytes = content(file).await?;
            Ok(json!({
                "image": {
                    "format": image_format(file, &bytes)?,
                    "source": { "bytes": STANDARD.encode(&bytes) },
                },
            }))
        }
        (FileKind::Document | FileKind::Image, FileSource::Remote { .. }) => Err(invalid(
            "Remote attachments are not supported by Bedrock; download the file and pass it as a Base64, Local, or Stored attachment.".into(),
        )),
        (FileKind::Document | FileKind::Image, FileSource::Provider { .. }) => {
            Err(invalid("Provider-stored attachments are not supported by Bedrock.".into()))
        }
        _ => Err(invalid(format!("Unsupported attachment type [{}].", class_name(file)))),
    }
}

/// `getDocumentFormat()`.
fn document_format(file: &File, bytes: &[u8]) -> Option<&'static str> {
    let mime = mime_of(file, bytes).unwrap_or_default();
    let mime = mime.split(';').next().unwrap_or_default().trim().to_lowercase();
    Some(match mime.as_str() {
        "application/pdf" => "pdf",
        "text/csv" => "csv",
        "application/msword" => "doc",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => "docx",
        "application/vnd.ms-excel" => "xls",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet" => "xlsx",
        "text/html" => "html",
        "text/markdown" | "text/x-markdown" => "md",
        "text/plain" => "txt",
        _ => return None,
    })
}

/// `getDocumentName()`: unique within a message and limited to alphanumerics, whitespace,
/// hyphens, parentheses, and square brackets.
fn document_name(name: Option<&str>) -> String {
    let name = name.unwrap_or("document");
    let base = name.rsplit('/').next().unwrap_or(name);
    let file_name = match base.rfind('.') {
        Some(dot) => &base[..dot],
        None => base,
    };
    let name = if file_name.is_empty() { name } else { file_name };
    let mut replaced = String::new();
    let mut in_run = false;
    for c in name.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '(' | ')' | '[' | ']' | ' ') {
            replaced.push(c);
            in_run = false;
        } else if !in_run {
            replaced.push('-');
            in_run = true;
        }
    }
    let collapsed = replaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        "document".to_owned()
    } else {
        collapsed
    }
}

/// `getImageFormat()`: JPEG, PNG, GIF and WebP.
fn image_format(file: &File, bytes: &[u8]) -> laravel::Result<&'static str> {
    let Some(mime) = mime_of(file, bytes).filter(|mime| !mime.is_empty()) else {
        return Err(AiError::InvalidArgument(format!(
            "Unable to determine MIME type for image [{}].",
            attachment_name(file).unwrap_or_default()
        ))
        .into());
    };
    Ok(match mime.trim().to_lowercase().as_str() {
        "image/jpeg" | "image/jpg" => "jpeg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return Err(AiError::InvalidArgument(format!("Unsupported image MIME type [{mime}].")).into()),
    })
}

/// `buildStepBody()` with `buildConverseParameters()`: the Converse parameters, `modelId`
/// included.
async fn step_parameters(request: &StepRequest, is_final_step: bool) -> laravel::Result<Map<String, Value>> {
    let model = &request.model;
    let messages = format_messages(&request.messages).await?;
    let json_schema = request.schema.as_ref().filter(|_| rejects_forced_tool_choice(model));
    let schema_tools = request
        .schema
        .as_ref()
        .filter(|_| json_schema.is_none())
        .map(|schema| schema_tools(schema, request));
    let tools_empty = request.tools.tools.is_empty() && request.tools.provider_tools.is_empty();
    let formatted_tools = (schema_tools.is_none() && !tools_empty).then(|| format_tools(request));

    let mut parameters = Map::new();
    parameters.insert("modelId".into(), json!(model));
    parameters.insert("messages".into(), Value::Array(messages));
    if truthy(&request.instructions) {
        parameters.insert("system".into(), json!([{ "text": request.instructions }]));
    }

    // `buildToolConfig()`: the structured-output tool is only forced on the final step, so real
    // tools can be called before it.
    if let Some(tools) = schema_tools {
        let choice = if is_final_step || tools_empty {
            json!({ "tool": { "name": STRUCTURED_OUTPUT_TOOL } })
        } else {
            json!({ "auto": {} })
        };
        parameters.insert("toolConfig".into(), json!({ "tools": tools, "toolChoice": choice }));
    } else if let Some(tools) = formatted_tools {
        parameters.insert("toolConfig".into(), json!({ "tools": tools }));
    }

    // `buildInferenceConfig()`.
    let mut inference = Map::new();
    if let Some(max_tokens) = request.options.max_tokens {
        inference.insert("maxTokens".into(), json!(max_tokens));
    }
    if let Some(temperature) = request.options.temperature {
        inference.insert("temperature".into(), json!(temperature));
    }
    if let Some(top_p) = request.options.top_p {
        inference.insert("topP".into(), json!(top_p));
    }
    if !inference.is_empty() {
        parameters.insert("inferenceConfig".into(), Value::Object(inference));
    }

    if let Some(options) = &request.options.provider_options {
        for (key, value) in options {
            parameters.insert(key.clone(), value.clone());
        }
    }

    if let Some(schema) = json_schema {
        let instruction = json!({ "text": json_instruction(schema) });
        match parameters.get_mut("system") {
            Some(Value::Array(system)) => system.push(instruction),
            _ => {
                parameters.insert("system".into(), json!([instruction]));
            }
        }
    }

    let options = &request.options;
    crate::prompt_cache::ensure_valid_order(
        options.cache_instructions.as_ref(),
        options.cache_tool_definitions.as_ref(),
    )?;
    let cache_point = |ttl: &Option<String>| match ttl {
        Some(ttl) => json!({ "cachePoint": { "type": "default", "ttl": ttl } }),
        None => json!({ "cachePoint": { "type": "default" } }),
    };
    if let (Some(Value::Array(system)), Some(cache)) = (parameters.get_mut("system"), &options.cache_instructions) {
        system.push(cache_point(&cache.ttl));
    }
    if let (Some(Value::Array(tools)), Some(cache)) = (
        parameters
            .get_mut("toolConfig")
            .and_then(|config| config.get_mut("tools")),
        &options.cache_tool_definitions,
    ) {
        tools.push(cache_point(&cache.ttl));
    }
    Ok(parameters)
}

/// The model the parameters name, and the body without it: `modelId` goes in the path.
fn split_model(mut parameters: Map<String, Value>, fallback: &str) -> (String, Value) {
    let model = match parameters.remove("modelId") {
        Some(Value::String(model)) => model,
        _ => fallback.to_owned(),
    };
    (model, Value::Object(parameters))
}

// ---------------------------------------------------------------------------------------------
// Converse responses
// ---------------------------------------------------------------------------------------------

/// `extractUsage()`: input tokens include the cached ones.
fn extract_usage(data: &Value) -> TextUsage {
    let usage = &data["usage"];
    let cache_read = usage["cacheReadInputTokens"].as_u64();
    let cache_write = usage["cacheWriteInputTokens"].as_u64();
    TextUsage {
        input_tokens: usage["inputTokens"].as_u64().unwrap_or(0) + cache_read.unwrap_or(0) + cache_write.unwrap_or(0),
        output_tokens: usage["outputTokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: cache_read,
        cache_write_input_tokens: cache_write,
        ..TextUsage::default()
    }
}

/// `extractFinishReason()`.
fn extract_finish_reason(reason: Option<&str>) -> FinishReason {
    match reason.unwrap_or_default() {
        "end_turn" | "stop_sequence" => FinishReason::Stop,
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" => FinishReason::Length,
        "content_filtered" | "guardrail_intervened" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    }
}

fn arguments_of(input: &Value) -> Map<String, Value> {
    input.as_object().cloned().unwrap_or_default()
}

/// `parseTextResponse()`.
fn parse_text_response(data: &Value, request: &StepRequest) -> StepResponse {
    let structured = request.schema.is_some();
    let usage = extract_usage(data);
    let mut output = String::new();
    let mut tool_calls = Vec::new();
    let mut replay_blocks = Vec::new();
    let mut structured_output: Option<String> = None;

    for block in data["output"]["message"]["content"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        replay_blocks.push(block.clone());
        if let Some(text) = block.get("text").filter(|text| !text.is_null()) {
            output.push_str(text.as_str().unwrap_or_default());
            continue;
        }
        let Some(tool_use) = block.get("toolUse").filter(|tool_use| !tool_use.is_null()) else {
            continue;
        };
        let name = tool_use["name"].as_str().unwrap_or_default();
        if structured && name == STRUCTURED_OUTPUT_TOOL {
            structured_output = Some(php_json(&tool_use.get("input").cloned().unwrap_or_else(|| json!([]))));
            continue;
        }
        tool_calls.push(ToolCall::new(
            tool_use["toolUseId"].as_str().unwrap_or_default(),
            name,
            arguments_of(&tool_use["input"]),
        ));
    }

    if structured && tool_calls.is_empty() && rejects_forced_tool_choice(&request.model) {
        structured_output = Some(output.clone());
    }
    let mut finish_reason = extract_finish_reason(data["stopReason"].as_str());
    if tool_calls.is_empty() && structured && finish_reason == FinishReason::ToolCalls {
        finish_reason = FinishReason::Stop;
    }
    let reasoning = replay_blocks
        .iter()
        .filter_map(|block| block["reasoningContent"]["reasoningText"]["text"].as_str())
        .filter(|text| !text.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    let text = structured_output.unwrap_or(output);
    StepResponse {
        structured: structured.then(|| decode_structured_output(&text)),
        text,
        tool_calls,
        finish_reason,
        usage,
        meta: Meta::new(request.provider.name(), &request.model),
        replay_blocks,
        reasoning,
        ..StepResponse::default()
    }
}

/// `BedrockTextGateway::generateTextStep()`.
///
/// `is_final_step` is `StepContext::$isFinalStep`.
pub(crate) async fn generate_text_step(request: &StepRequest, is_final_step: bool) -> laravel::Result<StepResponse> {
    let (model, body) = split_model(step_parameters(request, is_final_step).await?, &request.model);
    let response = call(&request.provider, &model, &CONVERSE, &body, Some(request.timeout), &[]).await?;
    let data: Value = response.json()?;
    Ok(parse_text_response(&data, request))
}

/// The SDK's `EventParsingIterator`: each event as `[eventType => payload]`, or the error an
/// error or exception message throws.
fn parse_event(message: &super::bedrock_eventstream::Message) -> laravel::Result<Option<(String, Value)>> {
    match message.header(":message-type") {
        Some("error") => {
            return Err(laravel::Error::msg(
                message.header(":error-message").unwrap_or_default().to_owned(),
            ));
        }
        Some("exception") => {
            let payload: Value = serde_json::from_slice(&message.payload).unwrap_or(Value::Null);
            let text = payload["message"]
                .as_str()
                .or_else(|| payload["Message"].as_str())
                .unwrap_or_default()
                .to_owned();
            return Err(laravel::Error::msg(text));
        }
        Some("event") | None => {}
        Some(_) => return Err(laravel::Error::msg("Failed to parse unknown message type.")),
    }
    let Some(event_type) = message
        .header(":event-type")
        .filter(|event_type| !event_type.is_empty())
    else {
        return Err(laravel::Error::msg("Failed to parse without event type."));
    };
    let payload = if message.payload.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&message.payload)?
    };
    Ok(Some((event_type.to_owned(), payload)))
}

/// A tool call being streamed.
struct PendingToolCall {
    id: String,
    name: String,
    input: String,
}

/// `isCompleteToolInput()`.
fn is_complete_tool_input(input: &str) -> bool {
    input.is_empty() || serde_json::from_str::<Value>(input).is_ok()
}

/// Starts `ConverseStream`, turning a failed response into the error `BedrockException` makes of
/// the SDK's exception.
async fn open_stream(
    provider: &Provider,
    model: &str,
    body: &[u8],
    timeout: u64,
) -> laravel::Result<client::StreamedResponse> {
    let (request, url) = prepare(provider, model, &CONVERSE_STREAM, body, Some(timeout), &[]).await?;
    let response = request
        .stream()
        .await
        .map_err(|error| connection_error(provider.name(), &CONVERSE_STREAM, &url, error))?;
    if response.successful() {
        return Ok(response);
    }
    let status = response.status();
    let error_type = response.header("x-amzn-errortype").map(str::to_owned);
    let body = response
        .into_response()
        .await
        .map(|response| response.bytes().to_vec())
        .unwrap_or_default();
    Err(service_error(
        provider.name(),
        &CONVERSE_STREAM,
        &url,
        status,
        error_type.as_deref(),
        &body,
    ))
}

/// `BedrockTextGateway::generateStreamStep()` and `processTextStream()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String, is_final_step: bool) -> StepStream {
    use std::collections::BTreeMap;

    use futures_util::StreamExt;

    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    Box::pin(async_stream::try_stream! {
        let (model, body) = split_model(step_parameters(&request, is_final_step).await?, &request.model);
        let bytes = serde_json::to_vec(&body)?;
        let provider = request.provider.clone();
        let response = open_stream(&provider, &model, &bytes, request.timeout).await?;

        let structured = request.schema.is_some();
        let event = |kind| StreamEvent::new(kind).with_invocation_id(invocation_id.clone());
        let message_id = event_id();
        let mut total_usage = TextUsage::default();

        yield StepItem::Event(event(StreamEventKind::StreamStart {
            provider: provider.name().to_owned(),
            model: request.model.clone(),
            metadata: None,
        }));

        let mut assistant_text = String::new();
        let mut pending: BTreeMap<i64, PendingToolCall> = BTreeMap::new();
        let mut incomplete: Vec<(ToolCall, String)> = Vec::new();
        let mut tool_calls: Vec<ToolCall> = Vec::new();
        let mut structured_output: Option<String> = None;
        let mut current_index: Option<i64> = None;
        let mut current_type = "";
        let mut response_content: BTreeMap<i64, Value> = BTreeMap::new();
        let mut reasoning_id = String::new();
        let mut text_id = String::new();
        let mut current_text = String::new();
        let mut reasoning_text = String::new();
        let mut reasoning_signature = String::new();
        let mut reasoning_redacted: Vec<u8> = Vec::new();
        let mut has_reasoning_blocks = false;
        let mut stop_reason = "stop".to_owned();

        let mut decoder = Decoder::default();
        let mut chunks = response.chunks();
        loop {
            let message = match decoder.next().map_err(laravel::Error::msg)? {
                Some(message) => message,
                None => match chunks.next().await {
                    Some(chunk) => {
                        decoder.feed(&chunk?);
                        continue;
                    }
                    None => break,
                },
            };
            let Some((event_type, data)) = parse_event(&message)? else { continue };
            match event_type.as_str() {
                "contentBlockStart" => {
                    let index = data["contentBlockIndex"].as_i64().unwrap_or(0);
                    current_index = Some(index);
                    let start = &data["start"];
                    let tool_use = start.get("toolUse").filter(|tool_use| !tool_use.is_null());
                    current_type = if tool_use.is_some() { "toolUse" } else { "" };
                    if let Some(tool_use) = tool_use {
                        let call = PendingToolCall {
                            id: tool_use["toolUseId"].as_str().unwrap_or_default().to_owned(),
                            name: tool_use["name"].as_str().unwrap_or_default().to_owned(),
                            input: String::new(),
                        };
                        if !call.id.is_empty() && !call.name.is_empty() {
                            yield StepItem::Event(event(StreamEventKind::ToolInputStart { tool_id: call.id.clone(), tool_name: call.name.clone() }));
                        }
                        pending.insert(index, call);
                    }
                }
                "contentBlockDelta" => {
                    let index = data["contentBlockIndex"].as_i64().or(current_index).unwrap_or(0);
                    let delta = &data["delta"];
                    let reasoning = &delta["reasoningContent"];
                    let non_empty = |value: &Value| value.as_str().filter(|text| !text.is_empty()).map(str::to_owned);
                    if let Some(text) = delta.get("text").filter(|text| !text.is_null()) {
                        current_type = "text";
                        let text = text.as_str().unwrap_or_default().to_owned();
                        if !text.is_empty() {
                            if text_id.is_empty() {
                                text_id = event_id();
                                yield StepItem::Event(event(StreamEventKind::TextStart { message_id: text_id.clone() }));
                            }
                            assistant_text.push_str(&text);
                            current_text.push_str(&text);
                            yield StepItem::Event(event(StreamEventKind::TextDelta { message_id: text_id.clone(), delta: text }));
                        }
                    } else if let Some(text) = non_empty(&reasoning["text"]) {
                        current_type = "reasoning";
                        has_reasoning_blocks = true;
                        if reasoning_id.is_empty() {
                            reasoning_id = event_id();
                            yield StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                        }
                        reasoning_text.push_str(&text);
                        yield StepItem::Event(event(StreamEventKind::ReasoningDelta { reasoning_id: reasoning_id.clone(), delta: text, summary: None }));
                    } else if let Some(signature) = non_empty(&reasoning["signature"]) {
                        current_type = "reasoning";
                        has_reasoning_blocks = true;
                        if reasoning_id.is_empty() {
                            reasoning_id = event_id();
                            yield StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                        }
                        reasoning_signature.push_str(&signature);
                    } else if let Some(redacted) = non_empty(&reasoning["redactedContent"]) {
                        // A blob: the SDK decodes each piece before they're joined.
                        current_type = "reasoning";
                        has_reasoning_blocks = true;
                        if reasoning_id.is_empty() {
                            reasoning_id = event_id();
                            yield StepItem::Event(event(StreamEventKind::ReasoningStart { reasoning_id: reasoning_id.clone() }));
                        }
                        reasoning_redacted.extend(STANDARD.decode(redacted.trim()).unwrap_or_default());
                    } else if let (Some(input), Some(call)) = (delta["toolUse"]["input"].as_str(), pending.get_mut(&index)) {
                        call.input.push_str(input);
                        if !input.is_empty() && !call.id.is_empty() && !call.name.is_empty() {
                            yield StepItem::Event(event(StreamEventKind::ToolInputDelta { tool_id: call.id.clone(), delta: input.to_owned() }));
                        }
                    }
                }
                "contentBlockStop" => {
                    let index = data["contentBlockIndex"].as_i64().or(current_index).unwrap_or(0);
                    if current_type == "reasoning" {
                        let block = if reasoning_redacted.is_empty() {
                            let mut text = json!({ "text": reasoning_text });
                            if !reasoning_signature.is_empty() {
                                text["signature"] = json!(reasoning_signature);
                            }
                            json!({ "reasoningContent": { "reasoningText": text } })
                        } else {
                            json!({ "reasoningContent": { "redactedContent": STANDARD.encode(&reasoning_redacted) } })
                        };
                        response_content.insert(index, block);
                        yield StepItem::Event(event(StreamEventKind::ReasoningEnd { reasoning_id: reasoning_id.clone(), summary: None }));
                        reasoning_text.clear();
                        reasoning_signature.clear();
                        reasoning_redacted.clear();
                        reasoning_id.clear();
                    } else if current_type == "text" {
                        response_content.insert(index, json!({ "text": current_text }));
                        if !text_id.is_empty() {
                            yield StepItem::Event(event(StreamEventKind::TextEnd { message_id: text_id.clone() }));
                        }
                        current_text.clear();
                        text_id.clear();
                    } else if current_type == "toolUse" && let Some(call) = pending.remove(&index) {
                        let decoded: Value = serde_json::from_str(if call.input.is_empty() { "{}" } else { &call.input })
                            .unwrap_or(Value::Null);
                        if structured && call.name == STRUCTURED_OUTPUT_TOOL {
                            let arguments = if decoded.is_null() { Value::Array(Vec::new()) } else { decoded };
                            structured_output = Some(php_json(&arguments));
                        } else {
                            let arguments = arguments_of(&decoded);
                            let tool_call = ToolCall::new(call.id.clone(), call.name.clone(), arguments.clone());
                            tool_calls.push(tool_call.clone());
                            response_content.insert(index, json!({
                                "toolUse": { "toolUseId": call.id, "name": call.name, "input": Value::Object(arguments) },
                            }));
                            if is_complete_tool_input(&call.input) {
                                yield StepItem::Event(event(StreamEventKind::ToolCall { tool_call }));
                            } else {
                                incomplete.push((tool_call, call.input));
                            }
                        }
                    }
                    current_type = "";
                }
                "messageStop" => {
                    stop_reason = data["stopReason"].as_str().unwrap_or("stop").to_owned();
                }
                "metadata" if data.get("usage").is_some_and(|usage| !usage.is_null()) => {
                    total_usage = total_usage.add(&extract_usage(&data));
                }
                _ => {}
            }
        }

        if let Some(output) = &structured_output {
            yield StepItem::Event(event(StreamEventKind::TextDelta { message_id: message_id.clone(), delta: output.clone() }));
        }
        let mut finish_reason = extract_finish_reason(Some(&stop_reason));
        if tool_calls.is_empty() && structured && finish_reason == FinishReason::ToolCalls {
            finish_reason = FinishReason::Stop;
        }
        for (tool_call, input) in incomplete {
            // `wasCutOff()`: a call cut off by the token limit is left for the loop to report.
            if !(finish_reason == FinishReason::Length && !is_complete_tool_input(&input)) {
                yield StepItem::Event(event(StreamEventKind::ToolCall { tool_call }));
            }
        }
        let mut replay_blocks: Vec<Value> = response_content.into_values().collect();
        if !has_reasoning_blocks {
            replay_blocks.retain(|block| block.get("text").is_none_or(|text| text.as_str() != Some("")));
        }
        yield StepItem::Done(Some(StepResponse {
            structured: structured_output.as_deref().map(decode_structured_output),
            text: assistant_text,
            tool_calls,
            finish_reason,
            usage: total_usage,
            meta: Meta::new(provider.name(), &request.model),
            replay_blocks,
            ..StepResponse::default()
        }));
    })
}

// ---------------------------------------------------------------------------------------------
// Embeddings
// ---------------------------------------------------------------------------------------------

fn embedding_input(input: &crate::embeddings::EmbeddingInput) -> Value {
    match input {
        crate::embeddings::EmbeddingInput::Text(text) => json!(text),
        crate::embeddings::EmbeddingInput::File(file) => file.to_array(),
    }
}

fn vector(value: &Value) -> Vec<f64> {
    value
        .as_array()
        .map(|values| values.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default()
}

/// `BedrockTextGateway::generateEmbeddings()`: Titan models one input per call, Cohere models in
/// one batched call.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    provider_options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<crate::embeddings::EmbeddingsResponse> {
    use crate::embeddings::EmbeddingsResponse;

    if model.contains("cohere.embed-") {
        let mut body = Map::new();
        body.insert("input_type".into(), json!("search_document"));
        body.extend(provider_options.clone());
        body.insert(
            "texts".into(),
            Value::Array(inputs.iter().map(embedding_input).collect()),
        );
        let response = call(
            provider,
            model,
            &INVOKE_MODEL,
            &Value::Object(body),
            Some(timeout),
            headers,
        )
        .await?;
        let data: Value = serde_json::from_slice(response.bytes()).unwrap_or(Value::Null);
        // `parseCohereEmbeddings()`: a list of vectors, or an object keyed by type.
        let embeddings = match &data["embeddings"] {
            Value::Array(items) => items.iter().map(vector).collect(),
            Value::Object(types) if !types.is_empty() => match types.get("float") {
                Some(Value::Array(items)) => items.iter().map(vector).collect(),
                _ => {
                    let names: Vec<&str> = types.keys().map(String::as_str).collect();
                    return Err(AiError::Provider(format!(
                        "Cohere returned [{}] embeddings, but only float embeddings are supported.",
                        names.join(", ")
                    ))
                    .into());
                }
            },
            _ => Vec::new(),
        };
        // Cohere's Bedrock response body carries no usage, but the input token count is reported
        // in the `x-amzn-bedrock-input-token-count` header.
        let input_tokens = response
            .header("x-amzn-bedrock-input-token-count")
            .and_then(|count| count.trim().parse::<u64>().ok())
            .unwrap_or(0);
        return Ok(EmbeddingsResponse {
            embeddings,
            usage: Usage::new(input_tokens, 0),
            meta: Meta::new(provider.name(), model),
        });
    }

    let mut embeddings = Vec::new();
    let mut total_tokens = 0;
    for input in inputs {
        let mut body = provider_options.clone();
        body.insert("inputText".into(), embedding_input(input));
        body.insert("dimensions".into(), json!(dimensions));
        let response = call(
            provider,
            model,
            &INVOKE_MODEL,
            &Value::Object(body),
            Some(timeout),
            headers,
        )
        .await?;
        let data: Value = serde_json::from_slice(response.bytes()).unwrap_or(Value::Null);
        if let Some(embedding) = data.get("embedding").filter(|embedding| !embedding.is_null()) {
            embeddings.push(vector(embedding));
        }
        total_tokens += data["inputTextTokenCount"].as_u64().unwrap_or(0);
    }
    Ok(EmbeddingsResponse {
        embeddings,
        usage: Usage::new(total_tokens, 0),
        meta: Meta::new(provider.name(), model),
    })
}

// ---------------------------------------------------------------------------------------------
// Images
// ---------------------------------------------------------------------------------------------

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
        (_, replacement) => replacement,
    }
}

/// `BedrockImageGateway::prepareImageRequestBody()`.
fn image_request_body(model: &str, prompt: &str, size: Option<&str>, quality: &str) -> Value {
    // `parseSize()`.
    let (width, height) = match size {
        Some("2:3") => (768, 1152),
        Some("3:2") => (1152, 768),
        _ => (1024, 1024),
    };
    if model.starts_with("stability.") {
        let mut body = Map::new();
        if !prompt.is_empty() && prompt != "0" {
            body.insert("prompt".into(), json!(prompt));
        }
        if let Some(size) = size.filter(|size| ["1:1", "2:3", "3:2"].contains(size)) {
            body.insert("aspect_ratio".into(), json!(size));
        }
        body.insert("output_format".into(), json!("png"));
        return Value::Object(body);
    }
    if model.starts_with("amazon.titan-image") {
        return json!({
            "taskType": "TEXT_IMAGE",
            "textToImageParams": { "text": prompt },
            "imageGenerationConfig": {
                "numberOfImages": 1,
                "quality": quality,
                "height": height,
                "width": width,
                "cfgScale": 7.0,
            },
        });
    }
    if model.starts_with("amazon.nova-canvas") {
        return json!({
            "taskType": "TEXT_IMAGE",
            "textToImageParams": { "text": prompt },
            "imageGenerationConfig": {
                "numberOfImages": 1,
                "quality": quality,
                "width": width,
                "height": height,
            },
        });
    }
    json!({ "prompt": prompt })
}

/// `BedrockProvider::defaultImageOptions()`'s quality.
fn image_quality(quality: Option<&str>) -> String {
    match quality {
        Some("high" | "premium") => "premium".to_owned(),
        Some("low" | "medium" | "standard") | None => "standard".to_owned(),
        Some(other) => other.to_owned(),
    }
}

/// `BedrockImageGateway::generateImage()`.
pub(crate) async fn generate_image(
    provider: &Provider,
    prompt: &crate::media::ImagePrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::ImageResponse> {
    use crate::media::{GeneratedImage, ImageResponse, ImageUsage};

    let model = &prompt.model;
    let quality = image_quality(prompt.quality.as_deref());
    let body = replace_recursive(
        Value::Object(prompt.provider_options.clone()),
        image_request_body(model, &prompt.prompt, prompt.size.as_deref(), &quality),
    );
    let response = call(provider, model, &INVOKE_MODEL, &body, prompt.timeout, &headers).await?;
    let data: Value = serde_json::from_slice(response.bytes()).unwrap_or(Value::Null);
    let images = if model.starts_with("stability.")
        || model.starts_with("amazon.titan-image")
        || model.starts_with("amazon.nova-canvas")
    {
        data["images"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .map(|image| GeneratedImage::new(image.as_str().unwrap_or_default(), Some("image/png")))
            .collect()
    } else {
        Vec::new()
    };
    Ok(ImageResponse {
        images,
        usage: ImageUsage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

// ---------------------------------------------------------------------------------------------
// Reranking
// ---------------------------------------------------------------------------------------------

/// `BedrockRerankingGateway::rerank()`.
pub(crate) async fn rerank(
    provider: &Provider,
    prompt: &crate::reranking::RerankingPrompt,
    headers: &[(String, String)],
) -> laravel::Result<crate::reranking::RerankingResponse> {
    use crate::reranking::{RankedDocument, RerankingResponse, RerankingUsage};

    let model = &prompt.model;
    let mut body = prompt.provider_options.clone();
    // `array_filter()` drops the empty ones.
    if truthy(&prompt.query) {
        body.insert("query".into(), json!(prompt.query));
    }
    if !prompt.documents.is_empty() {
        body.insert("documents".into(), json!(prompt.documents));
    }
    if let Some(limit) = prompt.limit.filter(|limit| *limit > 0) {
        body.insert("top_n".into(), json!(limit));
    }
    if model.starts_with("cohere.") {
        body.insert("api_version".into(), json!(2));
    }
    let response = call(
        provider,
        model,
        &INVOKE_MODEL,
        &Value::Object(body),
        Some(prompt.timeout),
        headers,
    )
    .await?;
    let data: Value = serde_json::from_slice(response.bytes()).unwrap_or(Value::Null);
    let results = data["results"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|result| {
            let index = usize::try_from(result["index"].as_u64()?).ok()?;
            Some(RankedDocument {
                index,
                document: prompt.documents.get(index)?.clone(),
                score: result["relevance_score"].as_f64().unwrap_or(0.0),
            })
        })
        .collect();
    Ok(RerankingResponse {
        results,
        usage: RerankingUsage::default(),
        meta: Meta::new(provider.name(), model),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn document_names_follow_php() {
        assert_eq!(document_name(Some("My Report (final).v2.pdf")), "My Report (final)-v2");
        assert_eq!(document_name(Some("dir/naïve  name.txt")), "na-ve name");
        assert_eq!(document_name(Some(".env")), "-env");
        assert_eq!(document_name(None), "document");
        assert_eq!(document_name(Some("___")), "-");
    }

    #[test]
    fn php_json_escapes_like_json_encode() {
        assert_eq!(
            php_json(&json!({ "a": "x/y", "b": "é", "c": {} })),
            r#"{"a":"x\/y","b":"\u00e9","c":[]}"#
        );
    }

    #[test]
    fn image_qualities_follow_the_provider() {
        assert_eq!(image_quality(Some("high")), "premium");
        assert_eq!(image_quality(None), "standard");
        assert_eq!(image_quality(Some("ultra")), "ultra");
    }
}
