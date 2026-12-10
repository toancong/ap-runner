//! OpenRouter: `OpenRouterGateway`, Chat Completions with server tools, reasoning details and
//! citations, embeddings, images, speech and transcriptions.

use serde_json::{Map, Value, json};

use super::completions::{self, Dialect, Replay, StreamRules};
use super::{DEFAULT_ERROR_HANDLING, StepRequest, StepResponse, StepStream, json_body, send};
use crate::data::{Meta, TextUsage, Usage};
use crate::error::AiError;
use crate::files::{File, FileKind, FileSource};
use crate::lab::Provider;

pub(crate) const OPENROUTER: Dialect = Dialect {
    label: "OpenRouter",
    default_url: "https://openrouter.ai/api/v1",
    errors: &DEFAULT_ERROR_HANDLING,
    usage,
    finish_reason: completions::finish_reason,
    stream: StreamRules {
        reasoning: reasoning_delta,
        content: completions::plain_content,
        end_reasoning_first: false,
        executed_tools: false,
        openrouter: true,
        replay: Replay::ReasoningDetails,
    },
};

/// A delta's `reasoning`, or the text of its `reasoning_details`.
fn reasoning_delta(delta: &Value) -> String {
    let reasoning = completions::php_string(&delta["reasoning"]);
    if reasoning.is_empty() {
        return completions::reasoning_text_in(&delta["reasoning_details"]);
    }
    reasoning
}

/// `OpenRouterGateway::audioFormat()`.
pub(crate) fn audio_format(mime: &str) -> laravel::Result<&'static str> {
    Ok(match mime {
        "audio/webm" => "webm",
        "audio/ogg" | "audio/ogg; codecs=opus" => "ogg",
        "audio/wav" | "audio/x-wav" => "wav",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/flac" | "audio/x-flac" => "flac",
        "audio/aac" => "aac",
        "audio/aiff" | "audio/x-aiff" => "aiff",
        "audio/mpeg" | "audio/mp3" => "mp3",
        _ => {
            return Err(AiError::InvalidArgument(format!(
                "Unsupported audio MIME type [{mime}] for OpenRouter. Supported types: audio/wav, audio/mp3, audio/mpeg, audio/flac, audio/m4a, audio/mp4, audio/ogg, audio/webm, audio/aac, audio/aiff."
            ))
            .into());
        }
    })
}

/// `MapsAttachments::mapAttachments()`: images, documents and audio.
async fn attachment(file: File) -> laravel::Result<Value> {
    use base64::Engine;

    if let Some(part) = completions::image_part(&file).await? {
        return Ok(part);
    }
    match (&file.kind, &file.source) {
        (FileKind::Document, FileSource::Base64 { data }) => {
            let mime = file.mime.as_deref().unwrap_or_default();
            Ok(json!({ "type": "file", "file": {
                "filename": file.name.clone().unwrap_or_else(|| crate::files::fallback_filename(file.mime.as_deref())),
                "file_data": format!("data:{mime};base64,{data}"),
            } }))
        }
        (FileKind::Document, FileSource::Local { .. } | FileSource::Stored { .. }) => {
            let (data, mime) = completions::content_and_mime(&file).await?;
            Ok(json!({ "type": "file", "file": {
                "filename": file.name,
                "file_data": format!("data:{};base64,{data}", mime.as_deref().unwrap_or("application/octet-stream")),
            } }))
        }
        (FileKind::Document, FileSource::Remote { url }) => {
            let mut part = Map::new();
            if let Some(name) = file.name.as_deref().filter(|name| !name.is_empty() && *name != "0") {
                part.insert("filename".into(), json!(name));
            }
            if !url.is_empty() && url != "0" {
                part.insert("file_data".into(), json!(url));
            }
            Ok(json!({ "type": "file", "file": part }))
        }
        (FileKind::Audio, FileSource::Base64 { data }) => Ok(json!({ "type": "input_audio", "input_audio": {
            "format": audio_format(file.mime.as_deref().unwrap_or("audio/mp3"))?,
            "data": data,
        } })),
        (FileKind::Audio, FileSource::Local { .. } | FileSource::Stored { .. } | FileSource::Remote { .. }) => {
            let (content, mime) = if matches!(file.source, FileSource::Remote { .. }) {
                let inlined = file.inlined(true).await?;
                (inlined.content().await?, inlined.mime)
            } else {
                let content = file.content().await?;
                let mime = file.mime_type(Some(&content));
                (content, mime)
            };
            Ok(json!({ "type": "input_audio", "input_audio": {
                "format": audio_format(mime.as_deref().unwrap_or("audio/mp3"))?,
                "data": base64::engine::general_purpose::STANDARD.encode(content),
            } }))
        }
        (FileKind::Document | FileKind::Image, FileSource::Provider { .. }) => Err(AiError::InvalidArgument(
            "Provider-stored attachments are not supported by OpenRouter; uploaded files may only be loaded into a sandbox container by the shell tool."
                .into(),
        )
        .into()),
        _ => Err(AiError::InvalidArgument(format!(
            "Unsupported attachment type [{}]",
            completions::class_name(&file)
        ))
        .into()),
    }
}

/// `BuildsTextRequests::buildTextRequestBody()`.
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
            true,
        )),
    );
    let mut tools = completions::functions(request, true);
    tools.extend(crate::provider_tools::definitions(&request.provider, &request.tools)?);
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
    apply_prompt_cache_breakpoints(&mut body, request);
    Ok(body)
}

/// `applyPromptCacheBreakpoints()`: `cache_control` on the system message's last part.
fn apply_prompt_cache_breakpoints(body: &mut Map<String, Value>, request: &StepRequest) {
    let Some(cache) = &request.options.cache_instructions else {
        return;
    };
    let Some(system) = body
        .get_mut("messages")
        .and_then(|messages| messages.get_mut(0))
        .filter(|message| message["role"] == "system")
    else {
        return;
    };
    if let Value::String(text) = &system["content"] {
        system["content"] = json!([{ "type": "text", "text": text }]);
    }
    if let Some(last) = system["content"].as_array_mut().and_then(|parts| parts.last_mut()) {
        last["cache_control"] = match &cache.ttl {
            Some(ttl) if !ttl.is_empty() => json!({ "type": "ephemeral", "ttl": ttl }),
            _ => json!({ "type": "ephemeral" }),
        };
    }
}

/// `extractUsage()`: with prompt cache writes.
fn usage(data: &Value) -> TextUsage {
    TextUsage {
        cache_write_input_tokens: data["usage"]["prompt_tokens_details"]["cache_write_tokens"].as_u64(),
        ..completions::usage(data)
    }
}

/// `validateTextResponse()`: errors in the body, rate limits and overloads failing over.
fn validate(data: &Value, _provider: &str) -> laravel::Result<()> {
    if !completions::is_empty(data) && data["error"].is_null() {
        return Ok(());
    }
    let error = &data["error"];
    let kind = if !error["type"].is_null() {
        completions::php_string(&error["type"])
    } else if !error["code"].is_null() {
        completions::php_string(&error["code"])
    } else {
        "unknown".to_owned()
    };
    let message = format!(
        "OpenRouter Error: [{kind}] {}",
        error["message"].as_str().unwrap_or("Unknown OpenRouter error.")
    );
    let code = error["code"].as_u64().filter(|_| error["code"].is_u64());
    if code == Some(429) {
        return Err(AiError::RateLimited(message).into());
    }
    if code.is_some_and(|code| {
        DEFAULT_ERROR_HANDLING
            .overloaded_status_codes
            .iter()
            .any(|status| u64::from(*status) == code)
    }) {
        return Err(AiError::ProviderOverloaded(message).into());
    }
    Err(AiError::Provider(message).into())
}

/// `extractReasoning()`: the message's reasoning, or its details' text joined by blank lines.
fn reasoning_of(message: &Value) -> String {
    if completions::filled(&completions::php_string(&message["reasoning"])) {
        return completions::php_string(&message["reasoning"]);
    }
    message["reasoning_details"]
        .as_array()
        .map(|details| {
            details
                .iter()
                .map(|detail| {
                    let text = if detail["text"].is_null() {
                        &detail["summary"]
                    } else {
                        &detail["text"]
                    };
                    completions::php_string(text)
                })
                .filter(|block| !block.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n")
        })
        .unwrap_or_default()
}

/// `parseTextResponse()`.
fn parse(data: &Value, request: &StepRequest) -> StepResponse {
    let choice = &data["choices"][0];
    let message = &choice["message"];
    let text = message["content"].as_str().unwrap_or_default().to_owned();
    let mut meta = Meta::new(request.provider.name(), data["model"].as_str().unwrap_or_default());
    meta.citations = message["annotations"]
        .as_array()
        .map(|annotations| {
            annotations
                .iter()
                .filter(|annotation| annotation["type"] == "url_citation")
                .map(completions::url_citation)
                .collect()
        })
        .unwrap_or_default();
    StepResponse {
        tool_calls: completions::tool_calls_of(message),
        finish_reason: completions::finish_reason(choice["finish_reason"].as_str().unwrap_or_default()),
        usage: usage(data),
        meta,
        structured: completions::structured(request, &text),
        replay_blocks: message["reasoning_details"]
            .as_array()
            .cloned()
            .or_else(|| {
                message["reasoning_details"]
                    .as_object()
                    .map(|details| details.values().cloned().collect())
            })
            .unwrap_or_default(),
        reasoning: reasoning_of(message),
        text,
        ..StepResponse::default()
    }
}

/// `PerformsChatCompletionSteps::generateTextStep()`.
pub(crate) async fn generate_text_step(request: &StepRequest) -> laravel::Result<StepResponse> {
    let body = body(request).await?;
    completions::generate_step(request, &OPENROUTER, body, validate, parse).await
}

/// `PerformsChatCompletionSteps::generateStreamStep()`.
pub(crate) fn stream_step(request: StepRequest, invocation_id: String) -> StepStream {
    let copy = request.clone();
    completions::stream(
        request,
        invocation_id,
        &OPENROUTER,
        Box::pin(async move { body(&copy).await }),
    )
}

/// PHP's truthiness, as `array_filter()` keeps values.
fn truthy(value: &Value) -> bool {
    !completions::is_empty(value)
}

/// Inserts a value when it is truthy: `array_filter()`.
fn insert_truthy(body: &mut Map<String, Value>, key: &str, value: Value) {
    if truthy(&value) {
        body.insert(key.into(), value);
    }
}

/// `OpenRouterGateway::generateEmbeddings()`.
pub(crate) async fn generate_embeddings(
    provider: &Provider,
    model: &str,
    inputs: &[crate::embeddings::EmbeddingInput],
    dimensions: u32,
    timeout: u64,
    options: &Map<String, Value>,
    headers: &[(String, String)],
) -> laravel::Result<crate::embeddings::EmbeddingsResponse> {
    let mut body = options.clone();
    body.insert("model".into(), json!(model));
    body.insert("input".into(), completions::embedding_inputs(inputs));
    body.insert("dimensions".into(), json!(dimensions));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(completions::request(provider, &OPENROUTER, timeout), headers)
            .post("embeddings")
            .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    validate(&data, provider.name())?;
    Ok(crate::embeddings::EmbeddingsResponse {
        embeddings: completions::plucked_embeddings(&data),
        usage: Usage::new(data["usage"]["prompt_tokens"].as_u64().unwrap_or(0), 0),
        meta: Meta::new(provider.name(), model),
    })
}

/// `OpenRouterGateway::generateImage()`, with `OpenRouterProvider::defaultImageOptions()`.
pub(crate) async fn generate_image(
    provider: &Provider,
    prompt: &crate::media::ImagePrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::ImageResponse> {
    use crate::media::{GeneratedImage, ImageResponse, ImageUsage};

    let mut body = prompt.provider_options.clone();
    let image_config = body.remove("image_config").unwrap_or_else(|| json!([]));
    insert_truthy(&mut body, "aspect_ratio", image_config["aspect_ratio"].clone());
    insert_truthy(&mut body, "resolution", image_config["image_size"].clone());
    insert_truthy(&mut body, "model", json!(prompt.model));
    insert_truthy(&mut body, "prompt", json!(prompt.prompt));
    insert_truthy(&mut body, "aspect_ratio", json!(prompt.size));
    let resolution = match prompt.quality.as_deref() {
        Some("low") => json!("1K"),
        Some("medium") => json!("2K"),
        Some("high") => json!("4K"),
        _ => Value::Null,
    };
    insert_truthy(&mut body, "resolution", resolution);
    let mut references = Vec::new();
    for file in &prompt.attachments {
        references.push(attachment(file.clone()).await?);
    }
    insert_truthy(&mut body, "input_references", Value::Array(references));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(
            completions::request(provider, &OPENROUTER, prompt.timeout.unwrap_or(120)),
            &headers,
        )
        .post("images")
        .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    Ok(ImageResponse {
        images: data["data"]
            .as_array()
            .map(|images| {
                images
                    .iter()
                    .map(|image| {
                        GeneratedImage::new(
                            image["b64_json"].as_str().unwrap_or_default(),
                            Some(image["media_type"].as_str().unwrap_or("image/png")),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
        usage: ImageUsage {
            text: TextUsage::new(
                data["usage"]["prompt_tokens"].as_u64().unwrap_or(0),
                data["usage"]["completion_tokens"].as_u64().unwrap_or(0),
            ),
            image_input_tokens: None,
            image_output_tokens: None,
        },
        meta: Meta::new(provider.name(), &prompt.model),
    })
}

/// `isGeminiTtsModel()`.
fn is_gemini_tts(model: &str) -> bool {
    model.contains("gemini") && model.contains("tts")
}

/// `OpenRouterGateway::generateAudio()`.
pub(crate) async fn generate_audio(
    provider: &Provider,
    prompt: &crate::media::AudioPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::AudioResponse> {
    use base64::Engine;

    let gemini = is_gemini_tts(&prompt.model);
    let format = if gemini { "pcm" } else { "mp3" };
    let voice = match (gemini, prompt.voice.as_str()) {
        (true, "default-male") => "Puck",
        (true, "default-female") => "Kore",
        (false, "default-male") => "ash",
        (false, "default-female") => "alloy",
        (_, voice) => voice,
    };
    let mut body = Map::new();
    body.insert("speed".into(), json!(1.0));
    for (key, value) in &prompt.provider_options {
        body.insert(key.clone(), value.clone());
    }
    insert_truthy(&mut body, "model", json!(prompt.model));
    insert_truthy(&mut body, "input", json!(prompt.text));
    insert_truthy(&mut body, "voice", json!(voice));
    insert_truthy(&mut body, "response_format", json!(format));
    insert_truthy(&mut body, "instructions", json!(prompt.instructions));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(completions::request(provider, &OPENROUTER, prompt.timeout), &headers)
            .post("audio/speech")
            .json(&body)
    })
    .await?;
    let mime = match format {
        "pcm" => "audio/pcm",
        _ => "audio/mpeg",
    };
    Ok(crate::media::AudioResponse::new(
        base64::engine::general_purpose::STANDARD.encode(response.bytes()),
        Usage::default(),
        Meta::new(provider.name(), &prompt.model),
        Some(mime),
    ))
}

/// `OpenRouterGateway::generateTranscription()`: base64 `input_audio`, PCM wrapped as WAV.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    prompt: &crate::media::TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<crate::media::TranscriptionResponse> {
    use base64::Engine;

    use crate::media::{TranscriptionResponse, TranscriptionUsage};

    if prompt.diarize {
        return Err(AiError::Unsupported(
            "OpenRouter does not support diarized transcription. Use the ElevenLabs, Mistral, or Gemini provider for diarization."
                .into(),
        )
        .into());
    }
    let mut content = prompt.audio.content().await?;
    let mut mime = prompt.audio.mime_type(Some(&content));
    if mime.as_deref() == Some("audio/pcm") {
        content = crate::media::pcm_to_wav(&content, 24_000, 1);
        mime = Some("audio/wav".into());
    }
    let mut body = prompt.provider_options.clone();
    insert_truthy(&mut body, "model", json!(prompt.model));
    body.insert(
        "input_audio".into(),
        json!({
            "data": base64::engine::general_purpose::STANDARD.encode(&content),
            "format": audio_format(mime.as_deref().unwrap_or_default())?,
        }),
    );
    insert_truthy(&mut body, "language", json!(prompt.language));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        completions::with_headers(
            completions::request(provider, &OPENROUTER, prompt.timeout.unwrap_or(30)),
            &headers,
        )
        .post("audio/transcriptions")
        .json(&body)
    })
    .await?;
    let data = json_body(&response)?;
    Ok(TranscriptionResponse {
        text: data["text"].as_str().unwrap_or_default().to_owned(),
        segments: Vec::new(),
        usage: TranscriptionUsage {
            text: TextUsage::new(
                data["usage"]["input_tokens"].as_u64().unwrap_or(0),
                data["usage"]["output_tokens"].as_u64().unwrap_or(0),
            ),
            audio_seconds: data["usage"]["seconds"].as_f64(),
        },
        meta: Meta::new(provider.name(), &prompt.model),
    })
}
