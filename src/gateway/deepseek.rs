//! DeepSeek: `DeepSeekGateway`, Chat Completions with JSON-object structured output and
//! `reasoning_content` replayed on tool call turns.

use serde_json::{Map, Value, json};

use super::completions::{self, Dialect, Replay, StreamRules};
use super::{DEFAULT_ERROR_HANDLING, StepRequest, StepResponse, StepStream};
use crate::data::{Meta, TextUsage};
use crate::error::AiError;
use crate::files::File;

const DEEPSEEK: Dialect = Dialect {
    label: "DeepSeek",
    default_url: "https://api.deepseek.com/v1",
    errors: &DEFAULT_ERROR_HANDLING,
    usage,
    finish_reason: completions::finish_reason,
    stream: StreamRules {
        reasoning: reasoning_delta,
        content: completions::plain_content,
        end_reasoning_first: true,
        executed_tools: false,
        openrouter: false,
        replay: Replay::ReasoningContent,
    },
};

fn reasoning_delta(delta: &Value) -> String {
    delta["reasoning_content"].as_str().unwrap_or_default().to_owned()
}

/// `MapsAttachments::mapAttachments()`: images only.
async fn attachment(file: File) -> laravel::Result<Value> {
    completions::image_part(&file).await?.ok_or_else(|| {
        AiError::InvalidArgument(
            "DeepSeek does not support document attachments. Only image attachments are supported.".into(),
        )
        .into()
    })
}

/// `MapsMessages::mapReasoningReplay()`: thinking mode requires the reasoning, even empty.
fn replay(blocks: &[Value]) -> Map<String, Value> {
    let replay = completions::reasoning_replay(blocks);
    if replay.is_empty() {
        let mut empty = Map::new();
        empty.insert("reasoning_content".into(), json!(""));
        return empty;
    }
    replay
}

/// `BuildsTextRequests::buildTextRequestBody()`.
async fn body(request: &StepRequest) -> laravel::Result<Map<String, Value>> {
    let schema = completions::schema_of(request);
    let instructions = super::cohere::compose_instructions(&request.instructions, schema);
    let parts = completions::attachment_parts(request, |file| attachment(file.clone())).await?;
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert(
        "messages".into(),
        Value::Array(completions::chat_messages(request, &instructions, parts, replay, false)),
    );
    completions::reject_provider_tools(request, "DeepSeek")?;
    let tools = completions::functions(request, false);
    if !tools.is_empty() {
        body.insert("tool_choice".into(), completions::tool_choice(&request.options));
        body.insert("tools".into(), Value::Array(tools));
    }
    if schema.is_some() {
        body.insert("response_format".into(), json!({ "type": "json_object" }));
    }
    completions::apply_options(&mut body, &request.options, "max_completion_tokens");
    Ok(body)
}

/// `ParsesTextResponses::extractUsage()`: DeepSeek's prompt cache hits.
fn usage(data: &Value) -> TextUsage {
    let usage = &data["usage"];
    TextUsage {
        input_tokens: usage["prompt_tokens"].as_u64().unwrap_or(0),
        output_tokens: usage["completion_tokens"].as_u64().unwrap_or(0),
        cache_read_input_tokens: usage["prompt_cache_hit_tokens"].as_u64(),
        cache_write_input_tokens: None,
        reasoning_tokens: usage["completion_tokens_details"]["reasoning_tokens"].as_u64(),
    }
}

fn validate(data: &Value, _provider: &str) -> laravel::Result<()> {
    completions::validate(data, "DeepSeek", "Unknown DeepSeek error.")
}

/// `ParsesTextResponses::parseTextResponse()`.
fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let choice = &data["choices"][0];
    let message = &choice["message"];
    let text = message["content"].as_str().unwrap_or_default().to_owned();
    let reasoning = completions::php_string(&message["reasoning_content"]);
    StepResponse {
        tool_calls: completions::tool_calls_of(message),
        finish_reason: completions::finish_reason(choice["finish_reason"].as_str().unwrap_or_default()),
        usage: usage(data),
        meta: Meta::new(request.provider.name(), data["model"].as_str().unwrap_or_default()),
        structured: completions::structured(request, &text),
        replay_blocks: if completions::filled(&reasoning) {
            vec![json!({ "type": "reasoning", "reasoning_content": message["reasoning_content"] })]
        } else {
            Vec::new()
        },
        reasoning,
        text,
        ..StepResponse::default()
    }
}

/// `PerformsChatCompletionSteps::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = body(request).await?;
    completions::generate_step(request, &DEEPSEEK, body, validate, parse).await
}

/// `PerformsChatCompletionSteps::generateStreamStep()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> StepStream {
    let copy = request.clone();
    completions::stream(
        request,
        invocation_id,
        &DEEPSEEK,
        Box::pin(async move { body(&copy).await }),
    )
}
