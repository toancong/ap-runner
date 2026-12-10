//! Groq: `GroqGateway`, Chat Completions with its built-in tools, and Whisper transcriptions.

use serde_json::{Map, Value, json};

use super::completions::{self, Dialect, Replay, StreamRules};
use super::{ErrorHandling, StepRequest, StepResponse, StepStream, json_body, send};
use crate::data::{Meta, TextUsage};
use crate::error::AiError;
use crate::files::File;
use crate::lab::Provider;

/// `overloadedStatusCodes()`: 498 is "flex tier capacity exceeded", alongside 502 and 503.
const GROQ_ERRORS: ErrorHandling = ErrorHandling {
    overloaded_status_codes: &[498, 502, 503],
    insufficient_credit_patterns: &[],
};

const GROQ: Dialect = Dialect {
    label: "Groq",
    default_url: "https://api.groq.com/openai/v1",
    errors: &GROQ_ERRORS,
    usage: completions::usage,
    finish_reason: completions::finish_reason,
    stream: StreamRules {
        reasoning: reasoning_delta,
        content: completions::plain_content,
        end_reasoning_first: false,
        executed_tools: true,
        openrouter: false,
        replay: Replay::None,
    },
};

fn reasoning_delta(delta: &Value) -> String {
    delta["reasoning"].as_str().unwrap_or_default().to_owned()
}

/// `MapsAttachments::mapAttachments()`: images only.
async fn attachment(file: File) -> laravel::Result<Value> {
    completions::image_part(&file).await?.ok_or_else(|| {
        AiError::InvalidArgument(
            "Groq does not support document attachments. Only image attachments are supported.".into(),
        )
        .into()
    })
}

/// `BuildsTextRequests::buildTextRequestBody()`: with tools, the schema goes into the
/// instructions rather than `response_format`.
async fn body(request: &StepRequest) -> laravel::Result<Map<String, Value>> {
    let schema = completions::schema_of(request);
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    let mut tools = completions::functions(request, false);
    tools.extend(crate::provider_tools::definitions(&request.provider, &request.tools)?);
    let has_tools = !tools.is_empty();
    if has_tools {
        body.insert("tool_choice".into(), completions::tool_choice(&request.options));
        body.insert("tools".into(), Value::Array(tools));
    }
    let inline_schema = has_tools && schema.is_some();
    let instructions = if inline_schema {
        super::cohere::compose_instructions(&request.instructions, schema)
    } else {
        request.instructions.clone()
    };
    let parts = completions::attachment_parts(request, |file| attachment(file.clone())).await?;
    body.insert(
        "messages".into(),
        Value::Array(completions::chat_messages(
            request,
            &instructions,
            parts,
            completions::reasoning_replay,
            false,
        )),
    );
    if let Some(properties) = schema
        && !inline_schema
    {
        body.insert(
            "response_format".into(),
            completions::json_schema_format(properties, request.options.strict),
        );
    }
    completions::apply_options(&mut body, &request.options, "max_completion_tokens");
    Ok(body)
}

fn validate(data: &Value, _provider: &str) -> laravel::Result<()> {
    completions::validate(data, "Groq", "Unknown Groq error.")
}

/// `ParsesTextResponses::parseTextResponse()`.
fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let choice = &data["choices"][0];
    let message = &choice["message"];
    let text = message["content"].as_str().unwrap_or_default().to_owned();
    StepResponse {
        tool_calls: completions::tool_calls_of(message),
        finish_reason: completions::finish_reason(choice["finish_reason"].as_str().unwrap_or_default()),
        usage: completions::usage(data),
        meta: Meta::new(request.provider.name(), data["model"].as_str().unwrap_or_default()),
        structured: completions::structured(request, &text),
        reasoning: completions::php_string(&message["reasoning"]),
        text,
        ..StepResponse::default()
    }
}

/// `PerformsChatCompletionSteps::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = body(request).await?;
    completions::generate_step(request, &GROQ, body, validate, parse).await
}

/// `PerformsChatCompletionSteps::generateStreamStep()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> StepStream {
    let copy = request.clone();
    completions::stream(
        request,
        invocation_id,
        &GROQ,
        Box::pin(async move { body(&copy).await }),
    )
}

/// A multipart field's value.
pub(crate) fn field_value(value: &Value) -> String {
    value.as_str().map_or_else(|| value.to_string(), str::to_owned)
}

/// `array_merge()` of multipart fields: a later key replaces an earlier one in place.
pub(crate) fn merge_field(fields: &mut Vec<(String, String)>, key: &str, value: String) {
    match fields.iter_mut().find(|(existing, _)| existing == key) {
        Some(field) => field.1 = value,
        None => fields.push((key.to_owned(), value)),
    }
}

/// `GroqGateway::generateTranscription()`.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    prompt: &crate::media::TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::TranscriptionResponse> {
    use crate::media::{TranscriptionResponse, TranscriptionSegment, TranscriptionUsage};

    if prompt.diarize {
        return Err(AiError::Unsupported(
            "Groq does not support diarized transcription. Use the ElevenLabs, Mistral, or Gemini provider for diarization."
                .into(),
        )
        .into());
    }
    let mut fields: Vec<(String, String)> = prompt
        .provider_options
        .iter()
        .map(|(key, value)| (key.clone(), field_value(value)))
        .collect();
    merge_field(&mut fields, "model", prompt.model.clone());
    if let Some(language) = prompt.language.as_deref().filter(|language| !language.is_empty()) {
        merge_field(&mut fields, "language", language.to_owned());
    }
    let format = prompt
        .provider_options
        .get("response_format")
        .filter(|format| !format.is_null())
        .map_or_else(|| "verbose_json".to_owned(), field_value);
    if !format.is_empty() {
        merge_field(&mut fields, "response_format", format);
    }
    let content = prompt.audio.content().await?;
    let mime = prompt.audio.mime_type(Some(&content));
    let file_name = crate::media::audio_filename(&prompt.audio, mime.as_deref());
    let response = send(provider.name(), &GROQ_ERRORS, || {
        let mut attachment = laravel::http::client::Attachment::from_data(content.clone(), file_name.clone());
        if let Some(mime) = &mime {
            attachment = attachment.mime(mime.clone());
        }
        completions::with_headers(
            completions::request(provider, &GROQ, prompt.timeout.unwrap_or(30)),
            &headers,
        )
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
            text: TextUsage::default(),
            audio_seconds: data["duration"].as_f64(),
        },
        meta: Meta::new(provider.name(), &prompt.model),
    })
}
