//! The gateways that talk to each provider's HTTP API.

pub(crate) mod anthropic;
pub(crate) mod bedrock;
pub(crate) mod bedrock_auth;
pub(crate) mod bedrock_eventstream;
pub(crate) mod chat;
pub(crate) mod cohere;
pub(crate) mod completions;
pub(crate) mod deepseek;
pub(crate) mod elevenlabs;
pub(crate) mod embedding_providers;
pub(crate) mod gemini;
pub(crate) mod groq;
pub(crate) mod mistral;
pub(crate) mod ollama;
pub(crate) mod openai;
pub(crate) mod openrouter;

use std::time::Duration;

use laravel::http::client::{self, Error as ClientError, PendingRequest, Response};
use serde_json::{Map, Value};

use crate::data::{FinishReason, Meta, TextUsage, ToolCall};
use crate::error::AiError;
use crate::lab::Provider;
use crate::messages::Message;
use crate::schema::{JsonSchema, ObjectSchema, Properties};
use crate::tools::Tools;

/// The options a step is generated with: `TextGenerationOptions`.
#[derive(Debug, Clone, Default)]
pub(crate) struct TextGenerationOptions {
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub provider_options: Option<Map<String, Value>>,
    pub strict: bool,
    pub tool_choice: Option<crate::tool_choice::ToolChoice>,
    pub cache_instructions: Option<crate::prompt_cache::CacheInstructions>,
    pub cache_tool_definitions: Option<crate::prompt_cache::CacheToolDefinitions>,
}

/// What a gateway sends for one step.
#[derive(Clone)]
pub(crate) struct StepRequest {
    pub provider: Provider,
    pub model: String,
    pub instructions: String,
    pub messages: Vec<Message>,
    pub tools: Tools,
    pub schema: Option<Properties>,
    pub options: TextGenerationOptions,
    pub timeout: u64,
    /// The previous response to continue from: `StepContext::continuationToken`.
    pub continuation_token: Option<String>,
    /// Whether it's the last step the agent may take: `StepContext::$isFinalStep`.
    pub is_final_step: bool,
}

/// Inlines the attachments' content as the provider's gateway reads it.
pub(crate) async fn inline_attachments(messages: &mut [Message], driver: &str) -> laravel::Result<()> {
    // Bedrock's gateway reads each file's content as it maps it, as PHP's does.
    if driver == "bedrock" {
        return Ok(());
    }
    // These gateways read each file's content as they map it, as PHP's do.
    if matches!(driver, "deepseek" | "groq" | "mistral" | "ollama" | "openrouter") {
        return Ok(());
    }
    {
        for message in messages.iter_mut() {
            if let Message::User { attachments, .. } = message {
                for file in attachments.iter_mut() {
                    let remote = match driver {
                        "gemini" => true,
                        "anthropic" => {
                            file.kind == crate::files::FileKind::Document
                                && file.mime_type(None).is_some_and(|mime| mime != "application/pdf")
                        }
                        _ => false,
                    };
                    *file = file.inlined(remote).await?;
                }
            }
        }
        Ok(())
    }
}

impl StepRequest {
    /// The JSON schema of a tool's arguments, or `None` when it takes none.
    pub(crate) fn tool_schema(properties: Properties, strict: bool) -> Option<Value> {
        (!properties.is_empty()).then(|| ObjectSchema::new(properties).strict(strict).to_schema())
    }
}

/// What a provider answered for one step: `StepResponse`. Step middleware may return one of its
/// own instead of calling the provider.
#[derive(Debug, Clone, Default)]
pub struct StepResponse {
    /// The text.
    pub text: String,
    /// The tool calls.
    pub tool_calls: Vec<ToolCall>,
    /// Why the model stopped.
    pub finish_reason: FinishReason,
    /// The usage.
    pub usage: TextUsage,
    /// The provider and model.
    pub meta: Meta,
    /// The structured output, for an agent with a schema.
    pub structured: Option<Map<String, Value>>,
    /// Provider blocks replayed in the next request, such as reasoning signatures.
    pub replay_blocks: Vec<Value>,
    /// The reasoning text.
    pub reasoning: String,
    /// The ID the next step may continue from: `continuationToken`.
    pub continuation_token: Option<String>,
}

/// What a streamed step produces: its events, then its response, or `None` when the provider
/// ended the stream with an error event.
pub(crate) enum StepItem {
    Event(crate::stream::StreamEvent),
    Done(Option<StepResponse>),
}

pub(crate) type StepStream = futures_util::stream::BoxStream<'static, laravel::Result<StepItem>>;

/// Streams one step with the provider's driver: `generateStreamStep()`. A driver without a
/// streaming implementation generates the step, then describes it with events: `eventsFor()`.
pub(crate) fn generate_stream_step(request: StepRequest, invocation_id: String) -> StepStream {
    use futures_util::StreamExt;

    match request.provider.driver() {
        "openai" | "azure" | "xai" => return openai::stream_step(request, invocation_id),
        "cohere" => return cohere::stream_step(request, invocation_id),
        "bedrock" => {
            let is_final_step = request.is_final_step;
            return bedrock::stream_step(request, invocation_id, is_final_step);
        }
        "anthropic" => return anthropic::stream_step(request, invocation_id),
        "gemini" => return gemini::stream_step(request, invocation_id),
        "deepseek" => return deepseek::stream_step(request, invocation_id),
        "groq" => return groq::stream_step(request, invocation_id),
        "mistral" => return mistral::stream_step(request, invocation_id),
        "ollama" => return ollama::stream_step(request, invocation_id),
        "openrouter" => return openrouter::stream_step(request, invocation_id),
        driver => {
            if let Some(flavor) = chat::flavor(driver) {
                return chat::stream_step(request, invocation_id, flavor);
            }
        }
    }
    async_stream::try_stream! {
        let response = generate_text_step(&request).await?;
        for event in events_for(&invocation_id, request.provider.name(), &request.model, &response) {
            yield StepItem::Event(event);
        }
        yield StepItem::Done(Some(response));
    }
    .boxed()
}

/// The events describing a step generated without streaming: `eventsFor()`.
pub(crate) fn events_for(
    invocation_id: &str,
    provider: &str,
    model: &str,
    response: &StepResponse,
) -> Vec<crate::stream::StreamEvent> {
    use crate::stream::{StreamEvent, StreamEventKind, event_id};

    let mut events = vec![StreamEvent::new(StreamEventKind::StreamStart {
        provider: provider.to_owned(),
        model: model.to_owned(),
        metadata: None,
    })];
    if !response.text.trim().is_empty() {
        let message_id = event_id();
        events.push(StreamEvent::new(StreamEventKind::TextStart {
            message_id: message_id.clone(),
        }));
        events.push(StreamEvent::new(StreamEventKind::TextDelta {
            message_id: message_id.clone(),
            delta: response.text.clone(),
        }));
        events.push(StreamEvent::new(StreamEventKind::TextEnd { message_id }));
    }
    for tool_call in &response.tool_calls {
        events.push(StreamEvent::new(StreamEventKind::ToolCall {
            tool_call: tool_call.clone(),
        }));
    }
    events
        .into_iter()
        .map(|event| event.with_invocation_id(invocation_id))
        .collect()
}

/// Sends a streaming request, retrying as [`send`] does, and turns failed responses into
/// [`AiError`]s.
pub(crate) async fn send_stream(
    provider: &str,
    handling: &ErrorHandling,
    request: impl Fn() -> PendingRequest,
) -> laravel::Result<client::StreamedResponse> {
    let mut attempt = 1;
    loop {
        let response = request()
            .stream()
            .await
            .map_err(|error| connection_error(provider, error))?;
        if response.successful() {
            return Ok(response);
        }
        let status = response.status().as_u16();
        let retry_after = response.header("retry-after").map(str::to_owned);
        let text = response
            .into_response()
            .await
            .map(|response| response.text().into_owned())
            .unwrap_or_default();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        match retry_after_seconds(handling, status, retry_after.as_deref(), &body) {
            Some(seconds) if attempt < 2 => {
                attempt += 1;
                if seconds > 0 {
                    laravel::task::sleep(Duration::from_secs(seconds)).await;
                }
            }
            _ => return Err(error_for(handling, provider, status, &text).into()),
        }
    }
}

/// Generates one step with the provider's driver.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    match request.provider.driver() {
        "openai" | "azure" | "xai" => openai::generate_text_step(request).await,
        "cohere" => cohere::generate_text_step(request).await,
        "bedrock" => bedrock::generate_text_step(request, request.is_final_step).await,
        "anthropic" => anthropic::generate_text_step(request).await,
        "gemini" => gemini::generate_text_step(request).await,
        "deepseek" => deepseek::generate_text_step(request).await,
        "groq" => groq::generate_text_step(request).await,
        "mistral" => mistral::generate_text_step(request).await,
        "ollama" => ollama::generate_text_step(request).await,
        "openrouter" => openrouter::generate_text_step(request).await,
        driver if chat::flavor(driver).is_some() => {
            chat::generate_text_step(request, chat::flavor(driver).unwrap_or(&chat::OPENAI_COMPATIBLE)).await
        }
        _ => Err(unsupported(&request.provider, "text generation").into()),
    }
}

/// Generates embeddings with the provider's driver.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    provider_options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<crate::embeddings::EmbeddingsResponse> {
    match provider.driver() {
        "openai" | "azure" => {
            openai::generate_embeddings(provider, model, inputs, dimensions, timeout, provider_options, headers).await
        }
        "gemini" => {
            gemini::generate_embeddings(provider, model, inputs, dimensions, timeout, provider_options, headers).await
        }
        "openai-compatible" => {
            chat::generate_embeddings(
                provider,
                &chat::OPENAI_COMPATIBLE,
                model,
                inputs,
                dimensions,
                timeout,
                provider_options,
                headers,
            )
            .await
        }
        "mistral" => mistral::generate_embeddings(provider, model, inputs, timeout, provider_options, headers).await,
        "ollama" => {
            ollama::generate_embeddings(provider, model, inputs, dimensions, timeout, provider_options, headers).await
        }
        "openrouter" => {
            openrouter::generate_embeddings(provider, model, inputs, dimensions, timeout, provider_options, headers)
                .await
        }
        "cohere" => embedding_providers::cohere(provider, model, inputs, timeout, provider_options, headers).await,
        "bedrock" => {
            bedrock::generate_embeddings(provider, model, inputs, dimensions, timeout, provider_options, headers).await
        }
        "jina" => {
            embedding_providers::jina(provider, model, inputs, dimensions, timeout, provider_options, headers).await
        }
        "voyageai" => {
            embedding_providers::voyage(provider, model, inputs, dimensions, timeout, provider_options, headers).await
        }
        _ => Err(unsupported(provider, "embedding generation").into()),
    }
}

fn unsupported(provider: &Provider, capability: &str) -> AiError {
    AiError::Unsupported(format!(
        "Provider [{}] (driver [{}]) does not support {capability} in this release of laravel-ai.",
        provider.name(),
        provider.driver()
    ))
}

/// A request to the provider's API with its headers and timeout: `CreatesClient::createClient`.
pub(crate) fn client(
    provider: &Provider,
    base_url: &str,
    headers: Vec<(String, String)>,
    timeout: u64,
) -> PendingRequest {
    let mut merged: Vec<(String, String)> = Vec::new();
    let configured = provider
        .config()
        .options
        .get("headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(name, value)| value.as_str().map(|value| (name.clone(), value.to_owned())))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    for (name, value) in headers.into_iter().chain(configured) {
        merged.retain(|(existing, _)| !existing.eq_ignore_ascii_case(&name));
        merged.push((name, value));
    }

    let mut request = client::base_url(base_url.trim_end_matches('/'));
    for (name, value) in &merged {
        request = request.header(name, value);
    }
    request.timeout(Duration::from_secs(timeout))
}

/// How a gateway classifies its provider's errors: `HandlesFailoverErrors`.
pub(crate) struct ErrorHandling {
    pub overloaded_status_codes: &'static [u16],
    pub insufficient_credit_patterns: &'static [&'static str],
}

pub(crate) const DEFAULT_ERROR_HANDLING: ErrorHandling = ErrorHandling {
    overloaded_status_codes: &[502, 503, 504, 520, 522, 524],
    insufficient_credit_patterns: &[],
};

const INSUFFICIENT_CREDIT_CODES: [&str; 5] = [
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

fn is_insufficient_credits(status: u16, body: &Value) -> bool {
    if status == 402 {
        return true;
    }
    if status != 429 {
        return false;
    }
    let matches = |value: &Value| {
        value
            .as_str()
            .is_some_and(|code| INSUFFICIENT_CREDIT_CODES.contains(&code))
    };
    matches(&body["error"]["code"]) || matches(&body["error"]["type"])
}

/// How long to wait before retrying a rate limited or overloaded response, when the provider
/// asks for at most ten seconds.
fn retry_after_seconds(handling: &ErrorHandling, status: u16, retry_after: Option<&str>, body: &Value) -> Option<u64> {
    if is_insufficient_credits(status, body) {
        return None;
    }
    if status != 429 && !handling.overloaded_status_codes.contains(&status) {
        return None;
    }
    let retry_after = retry_after?;
    if retry_after.is_empty() || !retry_after.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    retry_after.parse::<u64>().ok().filter(|seconds| *seconds <= 10)
}

/// The error for a failed response: `HandlesFailoverErrors::withErrorHandling`.
fn error_for(handling: &ErrorHandling, provider: &str, status: u16, text: &str) -> AiError {
    let body: Value = serde_json::from_str(text).unwrap_or(Value::Null);

    if status == 401 {
        return AiError::InvalidApiKey {
            provider: provider.to_owned(),
            message: format!("HTTP request returned status code {status}: {}", truncate(text)),
        };
    }
    if is_insufficient_credits(status, &body) {
        return AiError::insufficient_credits(provider);
    }
    if status == 429 {
        return AiError::rate_limited(provider);
    }
    if handling.overloaded_status_codes.contains(&status) {
        return AiError::provider_overloaded(provider);
    }
    if let Some(message) = body["error"]["message"].as_str() {
        let message = message.to_lowercase();
        if handling
            .insufficient_credit_patterns
            .iter()
            .any(|pattern| message.contains(pattern))
        {
            return AiError::insufficient_credits(provider);
        }
    }

    AiError::Provider(format!(
        "HTTP request returned status code {status}: {}",
        truncate(text)
    ))
}

fn truncate(text: &str) -> String {
    const LIMIT: usize = 100;
    if text.chars().count() <= LIMIT {
        return text.to_owned();
    }
    let mut truncated: String = text.chars().take(LIMIT).collect();
    truncated.push_str(" (truncated...)");
    truncated
}

fn connection_error(provider: &str, error: ClientError) -> laravel::Error {
    match error {
        ClientError::Connection(_) => AiError::provider_connection(provider).into(),
        other => other.into(),
    }
}

/// Sends the request, retrying once when a rate limited or overloaded provider asks to wait at
/// most ten seconds, and turns failed responses into [`AiError`]s.
pub(crate) async fn send(
    provider: &str,
    handling: &ErrorHandling,
    request: impl Fn() -> PendingRequest,
) -> laravel::Result<Response> {
    let mut attempt = 1;
    loop {
        let response = request().await.map_err(|error| connection_error(provider, error))?;
        if response.successful() {
            return Ok(response);
        }

        let status = response.status().as_u16();
        let text = response.text().into_owned();
        let body: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        match retry_after_seconds(handling, status, response.header("retry-after"), &body) {
            Some(seconds) if attempt < 2 => {
                attempt += 1;
                if seconds > 0 {
                    laravel::task::sleep(Duration::from_secs(seconds)).await;
                }
            }
            _ => return Err(error_for(handling, provider, status, &text).into()),
        }
    }
}

/// The JSON object of a response's body, or an error naming the provider.
pub(crate) fn json_body(response: &Response) -> laravel::Result<Value> {
    Ok(response.json::<Value>()?)
}

/// Decodes a model's structured output, from plain JSON or a fenced code block:
/// `DecodesStructuredOutput`.
pub(crate) fn decode_structured_output(text: &str) -> Map<String, Value> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Map::new();
    }
    if let Ok(Value::Object(map)) = serde_json::from_str(trimmed) {
        return map;
    }
    if let Some(fenced) = extract_json_code_fence(trimmed)
        && let Ok(Value::Object(map)) = serde_json::from_str(&fenced)
    {
        return map;
    }
    Map::new()
}

fn extract_json_code_fence(text: &str) -> Option<String> {
    let start = text.find("```")?;
    let rest = &text[start + 3..];
    let rest = rest.strip_prefix("json").unwrap_or(rest);
    let end = rest.find("```")?;
    Some(rest[..end].trim().to_owned())
}

/// The tools' definitions with their schemas, as each gateway maps them.
pub(crate) struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub schema: Option<Value>,
    pub strict: bool,
    pub defer: bool,
}

pub(crate) fn tool_definitions(tools: &Tools) -> Vec<ToolDefinition> {
    let definition = |tool: &std::sync::Arc<dyn crate::tools::DynTool>, defer: bool| {
        let strict = tool.strict();
        ToolDefinition {
            name: tool.name(),
            description: tool.description(),
            schema: StepRequest::tool_schema(tool.schema(&JsonSchema), strict),
            strict,
            defer,
        }
    };
    tools
        .tools
        .iter()
        .map(|tool| definition(tool, false))
        .chain(tools.deferred().map(|tool| definition(tool, true)))
        .collect()
}
