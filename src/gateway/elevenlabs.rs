//! ElevenLabs: speech and transcriptions, `ElevenLabsGateway`.

use base64::Engine;
use serde_json::{Map, Value, json};

use super::{DEFAULT_ERROR_HANDLING, client, json_body, send};
use crate::data::{Meta, TextUsage, Usage};
use crate::lab::Provider;
use crate::media::{
    AudioPrompt, AudioResponse, TranscriptionPrompt, TranscriptionResponse, TranscriptionSegment, TranscriptionUsage,
};

fn request(provider: &Provider, timeout: u64, headers: &[(String, String)]) -> laravel::http::client::PendingRequest {
    let url = provider
        .config()
        .url
        .clone()
        .unwrap_or_else(|| "https://api.elevenlabs.io/v1".to_owned());
    let mut defaults = Vec::new();
    if let Some(key) = provider.config().key.clone().filter(|key| !key.is_empty()) {
        defaults.push(("xi-api-key".to_owned(), key));
    }
    let mut request = client(provider, url.trim_end_matches('/'), defaults, timeout);
    for (name, value) in headers {
        request = request.header(name, value);
    }
    request
}

/// `splitQueryOptions()`: the options that go in the query string, booleans as `true`/`false`.
fn split(options: &Map<String, Value>, query_keys: &[&str]) -> (Vec<(String, String)>, Map<String, Value>) {
    let mut query = Vec::new();
    let mut body = Map::new();
    for (key, value) in options {
        if query_keys.contains(&key.as_str()) {
            let text = match value {
                Value::Bool(flag) => flag.to_string(),
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            query.push((key.clone(), text));
        } else {
            body.insert(key.clone(), value.clone());
        }
    }
    (query, body)
}

/// `ElevenLabsGateway::generateAudio()`.
pub(crate) async fn generate_audio(
    provider: &Provider,
    prompt: &AudioPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<AudioResponse> {
    let voice = match prompt.voice.as_str() {
        "default-male" => "onwK4e9ZLuTAKqWW03F9",
        "default-female" => "XrExE9yKIg1WjnnlVkGX",
        voice => voice,
    };
    let (query, mut body) = split(
        &prompt.provider_options,
        &["output_format", "enable_logging", "optimize_streaming_latency"],
    );
    body.insert("model_id".into(), json!(prompt.model));
    body.insert("text".into(), json!(prompt.text));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        request(provider, prompt.timeout, &headers)
            .query(query.clone())
            .post(format!("text-to-speech/{voice}"))
            .json(&body)
    })
    .await?;
    let mime = response
        .header("content-type")
        .filter(|mime| !mime.is_empty())
        .unwrap_or("audio/mpeg")
        .to_owned();
    Ok(AudioResponse::new(
        base64::engine::general_purpose::STANDARD.encode(response.bytes()),
        Usage::default(),
        Meta::new(provider.name(), &prompt.model),
        Some(&mime),
    ))
}

/// `ElevenLabsGateway::generateTranscription()`.
pub(crate) async fn generate_transcription(
    provider: &Provider,
    prompt: &TranscriptionPrompt,
    headers: Vec<(String, String)>,
) -> laravel::Result<TranscriptionResponse> {
    let (query, options) = split(&prompt.provider_options, &["enable_logging"]);
    let mut fields: Vec<(String, String)> = options
        .iter()
        .map(|(key, value)| {
            (
                key.clone(),
                value.as_str().map_or_else(|| value.to_string(), str::to_owned),
            )
        })
        .collect();
    let mut set = |key: &str, value: Option<String>| {
        fields.retain(|(existing, _)| existing != key);
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            fields.push((key.to_owned(), value));
        }
    };
    set("model_id", Some(prompt.model.clone()));
    set("language_code", prompt.language.clone());
    set(
        "diarize",
        Some(if prompt.diarize { "true" } else { "false" }.to_owned()),
    );
    let content = prompt.audio.content().await?;
    let mime = prompt.audio.mime_type(Some(&content));
    let response = send(provider.name(), &DEFAULT_ERROR_HANDLING, || {
        let mut attachment = laravel::http::client::Attachment::from_data(content.clone(), "file");
        if let Some(mime) = &mime {
            attachment = attachment.mime(mime.clone());
        }
        request(provider, prompt.timeout.unwrap_or(30), &headers)
            .query(query.clone())
            .post("speech-to-text")
            .attach("file", attachment)
            .form(fields.clone())
    })
    .await?;
    let data = json_body(&response)?;
    let segments = if prompt.diarize {
        data["words"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .iter()
            .filter(|word| word["type"] == "word")
            .map(|word| TranscriptionSegment {
                text: word["text"].as_str().unwrap_or_default().to_owned(),
                speaker: word["speaker_id"].as_str().unwrap_or_default().to_owned(),
                start_seconds: word["start"].as_f64().unwrap_or(0.0),
                end_seconds: word["end"].as_f64().unwrap_or(0.0),
            })
            .collect()
    } else {
        Vec::new()
    };
    Ok(TranscriptionResponse {
        text: data["text"].as_str().unwrap_or_default().to_owned(),
        segments,
        usage: TranscriptionUsage::from(TextUsage::default(), data["audio_duration_secs"].as_f64()),
        meta: Meta::new(provider.name(), &prompt.model),
    })
}
