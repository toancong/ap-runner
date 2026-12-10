//! Mistral: Chat Completions with content chunks and documents, embeddings, speech and
//! transcriptions.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::files::{Audio as AudioFile, Document, Image};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Audio, Embeddings, Request, StreamEventKind, Tool, Tools, Transcription};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("MISTRAL_API_KEY", "ms-key")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

struct Weather;

impl Tool for Weather {
    fn description(&self) -> String {
        "Weather.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Ok("Sunny".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("city".into(), schema.string().required())]
    }

    fn strict(&self) -> bool {
        true
    }
}

struct Forecaster;

impl Agent for Forecaster {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("mistral".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

fn path(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[laravel::test(app = create)]
async fn a_tool_call_step_with_strict_tools_and_thinking_chunks(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.mistral.ai/v1/chat/completions",
        client::sequence()
            .push(client::response().json(json!({
                "model": "mistral-large-4-0",
                "choices": [{ "finish_reason": "tool_calls", "message": {
                    "content": "",
                    "tool_calls": [{ "id": "call_1", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }],
                } }],
                "usage": { "prompt_tokens": 9, "completion_tokens": 3 },
            })))
            .push(client::response().json(json!({
                "model": "mistral-large-4-0",
                "choices": [{ "finish_reason": "model_length", "message": { "content": [
                    { "type": "thinking", "thinking": [{ "type": "text", "text": "First." }] },
                    { "type": "thinking", "thinking": [{ "type": "text", "text": "Second." }] },
                    { "type": "text", "text": "Sun" },
                    { "type": "text", "text": "ny." },
                ] } }],
                "usage": { "prompt_tokens": 12, "completion_tokens": 2, "completion_tokens_details": { "reasoning_tokens": 5 } },
            }))),
    );

    let response = Forecaster.prompt("Weather in Baku?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.steps[1].reasoning, "First.\n\nSecond.");
    assert_eq!(response.steps[1].finish_reason, laravel_ai::data::FinishReason::Length);
    assert_eq!(response.steps[1].usage.reasoning_tokens, None);
    http.assert_sent(|request| {
        let data = request.data();
        request.header("authorization") == Some("Bearer ms-key")
            && data["model"] == "mistral-large-4-0"
            && data["messages"][0] == json!({ "role": "system", "content": "Be brief." })
            && data["tool_choice"] == "auto"
            && data["tools"][0]["function"]["strict"] == true
    });
    http.assert_sent(|request| {
        request.data()["messages"][3] == json!({ "role": "tool", "tool_call_id": "call_1", "content": "Sunny" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn images_and_documents_are_sent_and_audio_fails(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.mistral.ai/v1/chat/completions",
        json!({ "model": "m", "choices": [{ "finish_reason": "stop", "message": { "content": "Ok." } }] }),
    );

    Forecaster
        .prompt("Read these")
        .attachments([
            Image::from_url("https://example.com/cat.jpg"),
            Document::from_url("https://example.com/report.pdf").named("report.pdf"),
            Document::from_base64("aGk=", Some("text/plain")),
            Document::from_path(path("report.pdf")),
        ])
        .await?;
    let error = Forecaster
        .prompt("Hear it")
        .attachments([AudioFile::from_path(path("speech.mp3"))])
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Mistral only supports image and document attachments. Unsupported attachment type [Laravel\\Ai\\Files\\LocalAudio]."
    );
    http.assert_sent(|request| {
        let content = &request.data()["messages"][1]["content"];
        content[1] == json!({ "type": "image_url", "image_url": { "url": "https://example.com/cat.jpg" } })
            && content[2] == json!({ "type": "document_url", "document_url": "https://example.com/report.pdf", "document_name": "report.pdf" })
            && content[3] == json!({ "type": "document_url", "document_url": "data:text/plain;base64,aGk=", "document_name": "document.txt" })
            && content[4]["document_url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:application/pdf;base64,"))
            && content[4]["document_name"] == "document.pdf"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn object_errors_fail(_app: Application) {
    let _http = client::fake().with(
        "api.mistral.ai/v1/chat/completions",
        json!({ "object": "error", "message": "Invalid model.", "type": "invalid_model" }),
    );

    let error = Forecaster.prompt("Hi").await.unwrap_err();

    assert_eq!(error.to_string(), "Mistral Error: [unknown] Unknown Mistral error.");
}

#[laravel::test(app = create)]
async fn a_stream_with_thinking_chunks_and_a_tool_call(_app: Application) -> laravel::Result<()> {
    let sse = [
        r#"{"model":"mistral-large-4-0","choices":[{"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"Hm."}]}]}}]}"#,
        r#"{"choices":[{"delta":{"content":[{"type":"text","text":"On it."}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"Weather","arguments":"{\"city\":\"Baku\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#,
        "[DONE]",
    ]
    .iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>();
    let http = client::fake().with(
        "api.mistral.ai/v1/chat/completions",
        client::sequence()
            .push(client::response().body(sse).header("Content-Type", "text/event-stream"))
            .push(
                client::response()
                    .body("data: {\"choices\":[{\"delta\":{\"content\":\"Sunny.\"},\"finish_reason\":\"stop\"}]}\n\n")
                    .header("Content-Type", "text/event-stream"),
            ),
    );

    let mut stream = Forecaster.stream("Weather?")?;
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        kinds.push(event?.kind);
    }

    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, StreamEventKind::ReasoningDelta { delta, .. } if delta == "Hm."))
    );
    let text: String = kinds
        .iter()
        .filter_map(|kind| match kind {
            StreamEventKind::TextDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "On it.Sunny.");
    assert!(
        kinds
            .iter()
            .any(|kind| matches!(kind, StreamEventKind::ToolCall { tool_call } if tool_call.id == "call_1"))
    );
    http.assert_sent(|request| request.data()["stream_options"] == json!({ "include_usage": true }));
    Ok(())
}

#[laravel::test(app = create)]
async fn embeddings_speech_and_transcriptions(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "api.mistral.ai/v1/embeddings",
            json!({ "data": [{ "embedding": [0.5, 0.25] }], "usage": { "prompt_tokens": 3 } }),
        )
        .with("api.mistral.ai/v1/audio/speech", json!({ "audio_data": "bXAz" }))
        .with(
            "api.mistral.ai/v1/audio/transcriptions",
            json!({
                "text": "Hi there",
                "segments": [{ "text": "Hi there", "speaker_id": "speaker_1", "start": 0.0, "end": 1.5 }],
                "usage": { "prompt_tokens": 7, "completion_tokens": 3, "prompt_audio_seconds": 1.5 },
            }),
        );

    let mut options = Map::new();
    options.insert("output_dtype".into(), json!("float"));
    let embeddings = Embeddings::for_inputs(["hi"])
        .provider_options(options)
        .provider("mistral")
        .await?;
    let audio = Audio::of("Hello")?.female().provider("mistral").await?;
    let transcription = Transcription::from_base64("SUQz", Some("audio/mpeg"))
        .language("en")
        .diarize(true)
        .provider("mistral")
        .await?;

    assert_eq!(embeddings.embeddings, vec![vec![0.5, 0.25]]);
    assert_eq!(embeddings.usage.input_tokens, 3);
    assert_eq!(audio.content(), b"mp3");
    assert_eq!(audio.mime_type(), Some("audio/mpeg"));
    assert_eq!(transcription.segments[0].speaker, "speaker_1");
    assert_eq!(transcription.usage.text.input_tokens, 7);
    assert_eq!(transcription.usage.audio_seconds, Some(1.5));
    http.assert_sent(|request| {
        request.url().ends_with("/embeddings")
            && request.data() == json!({ "output_dtype": "float", "model": "mistral-embed-2312", "input": ["hi"] })
    });
    http.assert_sent(|request| {
        request.url().ends_with("/audio/speech")
            && request.data()
                == json!({ "model": "voxtral-mini-tts-3-0", "input": "Hello", "voice_id": "gb_jane_neutral", "response_format": "mp3" })
    });
    http.assert_sent(|request| {
        request.url().ends_with("/audio/transcriptions")
            && request.data()
                == json!({ "model": "voxtral-mini-transcribe-3-0", "diarize": "1", "timestamp_granularities": "segment" })
            && request.has_file("file", "audio.mp3")
    });
    Ok(())
}
