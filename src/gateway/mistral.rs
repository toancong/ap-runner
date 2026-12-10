//! Mistral: `MistralGateway`, Chat Completions with content chunks and documents, embeddings,
//! speech and transcriptions.

use serde_json::{Map, Value, json};

use super::completions::{self, Dialect, Replay, StreamRules};
use super::{DEFAULT_ERROR_HANDLING, StepRequest, StepResponse, StepStream, json_body, send};
use crate::data::{FinishReason, Meta, TextUsage, Usage};
use crate::error::AiError;
use crate::files::{File, FileKind, FileSource};
use crate::lab::Provider;

const MISTRAL: Dialect = Dialect {
    label: "Mistral",
    default_url: "https://api.mistral.ai/v1",
    errors: &DEFAULT_ERROR_HANDLING,
    usage,
    finish_reason,
    stream: StreamRules {
        reasoning: streamed_thinking,
        content: content_delta,
        end_reasoning_first: false,
        executed_tools: false,
        openrouter: false,
        replay: Replay::None,
    },
};

/// `extractContentText()`: a string, or the text of a list of content chunks.
fn content_text(content: &Value) -> String {
    let chunk_text = |chunk: &Value| match chunk {
        Value::Array(_) | Value::Object(_) => completions::php_string(&chunk["text"]),
        scalar => completions::php_string(scalar),
    };
    match content {
        Value::Array(chunks) => chunks.iter().map(chunk_text).collect(),
        Value::Object(chunks) => chunks.values().map(chunk_text).collect(),
        scalar => completions::php_string(scalar),
    }
}

/// The text of each `thinking` chunk.
fn thinking_chunks(content: &Value) -> Vec<String> {
    let chunks: Vec<&Value> = match content {
        Value::Array(chunks) => chunks.iter().collect(),
        Value::Object(chunks) => chunks.values().collect(),
        _ => return Vec::new(),
    };
    chunks
        .into_iter()
        .filter(|chunk| (chunk.is_object() || chunk.is_array()) && chunk["type"] == "thinking")
        .map(|chunk| {
            if chunk["thinking"].is_null() {
                String::new()
            } else {
                content_text(&chunk["thinking"])
            }
        })
        .collect()
}

/// `extractReasoning()`: the thinking chunks, joined by blank lines.
fn reasoning_of(content: &Value) -> String {
    thinking_chunks(content)
        .into_iter()
        .filter(|block| !block.trim().is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// `extractStreamedThinking()`.
fn streamed_thinking(delta: &Value) -> String {
    thinking_chunks(&delta["content"]).concat()
}

fn content_delta(delta: &Value) -> String {
    content_text(&delta["content"])
}

/// `MapsAttachments::mapAttachments()`: images and documents.
async fn attachment(file: File) -> laravel::Result<Value> {
    if let Some(part) = completions::image_part(&file).await? {
        return Ok(part);
    }
    match (&file.kind, &file.source) {
        (FileKind::Document, FileSource::Remote { url }) => Ok(json!({
            "type": "document_url",
            "document_url": url,
            "document_name": file.name,
        })),
        (FileKind::Document, FileSource::Base64 { .. } | FileSource::Local { .. } | FileSource::Stored { .. }) => {
            let (data, mime) = completions::content_and_mime(&file).await?;
            let mime = if matches!(file.source, FileSource::Base64 { .. }) {
                file.mime.clone()
            } else {
                mime
            };
            Ok(json!({
                "type": "document_url",
                "document_url": format!("data:{};base64,{data}", mime.as_deref().unwrap_or("application/pdf")),
                "document_name": file.name.clone().unwrap_or_else(|| crate::files::fallback_filename(mime.as_deref())),
            }))
        }
        _ => Err(AiError::InvalidArgument(format!(
            "Mistral only supports image and document attachments. Unsupported attachment type [{}].",
            completions::class_name(&file)
        ))
        .into()),
    }
}

/// `BuildsTextRequests::buildTextRequestBody()` and `applyTextOptions()`.
async fn body(request: &StepRequest) -> laravel::Result<Map<String, Value>> {
    let parts = completions::attachment_parts(request, |file| attachment(file.clone())).await?;
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert(
        "messages".into(),
        Value::Array(completions::chat_messages(
            request,
            &request.instructions,
            parts,
            completions::reasoning_replay,
            false,
        )),
    );
    completions::reject_provider_tools(request, "Mistral")?;
    let tools = completions::functions(request, true);
    if !tools.is_empty() {
        body.insert("tool_choice".into(), completions::tool_choice(&request.options));
        body.insert("tools".into(), Value::Array(tools));
    }
    if let Some(properties) = completions::schema_of(request) {
        body.insert(
            "response_format".into(),
            completions::json_schema_format(properties, request.options.strict),
        );
    }
    completions::apply_options(&mut body, &request.options, "max_tokens");
    Ok(body)
}

/// `extractUsage()`: no reasoning tokens.
fn usage(data: &Value) -> TextUsage {
    TextUsage {
        reasoning_tokens: None,
        ..completions::usage(data)
    }
}

/// `extractFinishReason()`.
fn finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" | "model_length" => FinishReason::Length,
        "content_filter" => FinishReason::ContentFilter,
        "error" => FinishReason::Error,
        _ => FinishReason::Unknown,
    }
}

/// `validateTextResponse()`: an `error` key or an `error` object.
fn validate(data: &Value, _provider: &str) -> laravel::Result<()> {
    if data["object"] == "error" && !completions::is_empty(data) {
        return Err(AiError::Provider(format!(
            "Mistral Error: [{}] {}",
            data["error"]["type"].as_str().unwrap_or("unknown"),
            data["error"]["message"].as_str().unwrap_or("Unknown Mistral error.")
        ))
        .into());
    }
    completions::validate(data, "Mistral", "Unknown Mistral error.")
}

/// `parseTextResponse()`.
fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let choice = &data["choices"][0];
    let message = &choice["message"];
    let content = &message["content"];
    let text = content_text(content);
    StepResponse {
        tool_calls: completions::tool_calls_of(message),
        finish_reason: finish_reason(choice["finish_reason"].as_str().unwrap_or_default()),
        usage: usage(data),
        meta: Meta::new(request.provider.name(), data["model"].as_str().unwrap_or_default()),
        structured: completions::structured(request, &text),
        reasoning: reasoning_of(content),
        text,
        ..StepResponse::default()
    }
}

/// `PerformsChatCompletionSteps::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = body(request).await?;
    completions::generate_step(request, &MISTRAL, body, validate, parse).await
}

/// `PerformsChatCompletionSteps::generateStreamStep()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> StepStream {
    let copy = request.clone();
    completions::stream(
        request,
        invocation_id,
        &MISTRAL,
        Box::pin(async move { body(&copy).await }),
    )
}

/// `MistralGateway::generateEmbeddings()`.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<crate::embeddings::EmbeddingsResponse> {
    let mut body = options.clone();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), completions::embedding_inputs(inputs));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(completions::request(provider, &MISTRAL, timeout), headers)
            .post("embeddings")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    Ok(crate::embeddings::EmbeddingsResponse {
        embeddings: completions::plucked_embeddings(&data),
        usage: Usage::new(data["usage"]["prompt_tokens"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}

/// `MistralGateway::generateAudio()`.
pub(crate) async fn generate_audio(
    provider: &Provider,
    prompt: &crate::media::AudioPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::AudioResponse> {
    let voice = match prompt.voice.as_str() {
        "default-male" => "en_paul_neutral",
        "default-female" => "gb_jane_neutral",
        voice => voice,
    };
    let mut body = prompt.provider_options.clone();
    body.insert("model".into(), json!(prompt.model));
    body.insert("input".into(), json!(prompt.text));
    body.insert("voice_id".into(), json!(voice));
    body.insert("response_format".into(), json!("mp3"));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(completions::request(provider, &MISTRAL, prompt.timeout), &headers)
            .post("audio/speech")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    let audio = data["audio_data"]
        .as_str()
        .filter(|audio| !audio.is_empty())
        .ok_or_else(|| AiError::Unsupported("No audio data received from Mistral API.".into()))?;
    Ok(crate::media::AudioResponse::new(
        audio,
        Usage::default(),
        Meta::new(provider.name(), &prompt.model),
        Some("audio/mpeg"),
    ))
}

/// `MistralGateway::generateTranscription()`, its parameters expanded by `multipartParams()`.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    prompt: &crate::media::TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::TranscriptionResponse> {
    use crate::media::{TranscriptionResponse, TranscriptionSegment, TranscriptionUsage};

    let mut params = prompt.provider_options.clone();
    params.insert("model".into(), json!(prompt.model));
    if prompt.diarize {
        params.insert("diarize".into(), json!(true));
        params.insert("timestamp_granularities".into(), json!(["segment"]));
    } else if let Some(language) = prompt
        .language
        .as_deref()
        .filter(|language| !language.is_empty() && *language != "0")
    {
        params.insert("language".into(), json!(language));
    }
    let mut fields: Vec<(String, String)> = Vec::new();
    for (name, value) in &params {
        match value {
            Value::Array(items) => {
                fields.extend(items.iter().map(|item| (name.clone(), completions::php_string(item))));
            }
            Value::Object(items) => {
                fields.extend(items.values().map(|item| (name.clone(), completions::php_string(item))));
            }
            scalar => fields.push((name.clone(), completions::php_string(scalar))),
        }
    }
    let content = prompt.audio.content().await?;
    let mime = prompt.audio.mime_type(Some(&content));
    let file_name = crate::media::audio_filename(&prompt.audio, mime.as_deref());
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        let mut attachment = laravel::http::client::Attachment::from_data(content.clone(), file_name.clone());
        if let Some(mime) = &mime {
            attachment = attachment.mime(mime.clone());
        }
        completions::with_headers(
            completions::request(provider, &MISTRAL, prompt.timeout.unwrap_or(30)),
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
                speaker: completions::php_string(&segment["speaker_id"]),
                start_seconds: segment["start"].as_f64().unwrap_or(0.0),
                end_seconds: segment["end"].as_f64().unwrap_or(0.0),
            })
            .collect(),
        usage: TranscriptionUsage {
            text: TextUsage::new(
                data["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                data["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            ),
            audio_seconds: data["usage"]["prompt_audio_seconds"].as_f64(),
        },
        meta: Meta::new(provider.name(), &prompt.model),
    })
}
