//! Images, audio and transcriptions: requests to OpenAI and Gemini, failover, events, fakes and
//! the queue.

use base64::Engine;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{GeneratingImage, ImageFailed, ImageGenerated, ProviderFailedOver, TranscriptionGenerated};
use laravel_ai::files;
use laravel_ai::media::{FakeImageResponse, FakeMediaResponse, ImageResponse, TranscriptionResponse};
use laravel_ai::queued::{QueuedCatch, QueuedThen};
use laravel_ai::{AiServiceProvider, Audio, Image, Lab, Transcription};
use serde::{Deserialize, Serialize};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai"), ("GEMINI_API_KEY", "gemini-key")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn path(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

#[laravel::test(app = create)]
async fn openai_generates_images(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/images/generations",
        json!({
            "data": [{ "b64_json": base64(b"png") }],
            "usage": { "input_tokens": 10, "output_tokens": 20, "output_tokens_details": { "image_tokens": 20 } },
        }),
    );

    let response = Image::of("A donut on a table")?
        .landscape()
        .quality("high")
        .provider(Lab::OpenAI)
        .await?;

    assert_eq!(response.first_image()?.content(), b"png");
    assert_eq!(response.first_image()?.mime(), "image/png");
    assert_eq!(response.usage.image_output_tokens, Some(20));
    assert_eq!(response.meta.model.as_deref(), Some("gpt-image-2.5-flare"));
    assert!(
        response
            .to_html("A donut")?
            .starts_with("<img src=\"data:image/png;base64,")
    );
    http.assert_sent(|request| {
        request.data()
            == json!({
                "model": "gpt-image-2.5-flare",
                "prompt": "A donut on a table",
                "size": "1536x1024",
                "quality": "high",
                "moderation": "low",
            })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn openai_edits_attached_images(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/images/edits",
        json!({ "data": [{ "b64_json": base64(b"edited") }] }),
    );

    Image::of("Make it blue")?
        .attachments([files::Image::from_path(path("photo.png"))])
        .provider(Lab::OpenAI)
        .model("dall-e-2")
        .await?;

    http.assert_sent(|request| {
        request.has_file("image", "image.png")
            && request.data()["response_format"] == "b64_json"
            && request.data()["model"] == "dall-e-2"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn a_mask_needs_an_attachment(_app: Application) {
    let mut options = serde_json::Map::new();
    options.insert("mask".into(), json!("mask"));
    let error = Image::of("Make it blue")
        .unwrap()
        .with_provider_options(options)
        .provider(Lab::OpenAI)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "An image mask can only be used when editing an attached image."
    );
}

#[laravel::test(app = create)]
async fn gemini_generates_images_over_interactions(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "generativelanguage.googleapis.com/v1beta/interactions",
        json!({
            "steps": [{ "type": "model_output", "content": [{ "type": "image", "mime_type": "image/jpeg", "data": base64(b"jpg") }] }],
            "usage": { "total_input_tokens": 5, "total_output_tokens": 7, "output_tokens_by_modality": [{ "modality": "IMAGE", "tokens": 7 }] },
        }),
    );

    let response = Image::of("A lighthouse")?.square().quality("medium").await?;

    assert_eq!(response.first_image()?.mime(), "image/jpeg");
    assert_eq!(response.usage.image_output_tokens, Some(7));
    assert_eq!(response.meta.provider.as_deref(), Some("gemini"));
    http.assert_sent(|request| {
        request.data()
            == json!({
                "store": false,
                "model": "gemini-3.1-flash-image",
                "input": [{ "type": "text", "text": "A lighthouse" }],
                "response_format": { "type": "image", "image_size": "2K", "aspect_ratio": "1:1" },
            })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn images_fail_over_to_the_next_provider(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let _http = client::fake()
        .with(
            "generativelanguage.googleapis.com/*",
            client::response().status(503).body("overloaded"),
        )
        .with("api.openai.com/*", json!({ "data": [{ "b64_json": base64(b"png") }] }));

    let response = Image::of("A cat")?.provider([Lab::Gemini, Lab::OpenAI]).await?;

    assert_eq!(response.meta.provider.as_deref(), Some("openai"));
    events.assert_dispatched_where::<ProviderFailedOver>(|event| {
        event.provider == "gemini" && event.model == "gemini-3.1-flash-image"
    });
    events.assert_dispatched_where::<ImageFailed>(|event| event.provider == "gemini");
    events.assert_dispatched_where::<GeneratingImage>(|event| event.provider == "openai");
    events.assert_dispatched_where::<ImageGenerated>(|event| event.prompt.contains("cat"));
    Ok(())
}

#[laravel::test(app = create)]
async fn a_blank_prompt_is_refused(_app: Application) {
    let error = Image::of("  ").unwrap_err();
    assert_eq!(error.to_string(), "A prompt is required to generate an image.");
    let error = Audio::of("").unwrap_err();
    assert_eq!(error.to_string(), "Text content is required to generate audio.");
}

#[laravel::test(app = create)]
async fn images_are_faked(_app: Application) -> laravel::Result<()> {
    let _fake = Image::fake([base64(b"first")]);

    let first = Image::of("A cat")?.portrait().await?;
    let second = Image::of("A dog")?.await?;

    assert_eq!(first.first_image()?.content(), b"first");
    assert_eq!(second.first_image()?.content(), b"fake-image-content");
    Image::assert_generated(|prompt| prompt.contains("cat") && prompt.is_portrait());
    Image::assert_not_generated(|prompt| prompt.contains("bird"));
    Image::assert_nothing_queued();

    let _strict = Image::fake(Vec::<String>::new()).prevent_stray_images(true);
    let error = Image::of("A fox")?.await.unwrap_err();
    assert_eq!(error.to_string(), "Attempted image generation without a fake response.");
    Ok(())
}

#[laravel::test(app = create)]
async fn images_are_queued(_app: Application) -> laravel::Result<()> {
    let _fake = Image::fake_using(|prompt| Some(FakeMediaResponse::Content(base64(prompt.prompt.as_bytes()))));

    Image::of("A queued cat")?.square().queue().await?;

    Image::assert_queued(|prompt| prompt.contains("queued") && prompt.is_square());
    // The test queue runs jobs right away.
    Image::assert_generated(|prompt| prompt.contains("queued"));

    let error = Image::of("A cat")?
        .attachments([files::Image::from_url("https://example.com/cat.png")])
        .queue()
        .await
        .unwrap_err();
    assert!(error.to_string().starts_with("Only local images or images stored"));
    Ok(())
}

#[laravel::test(app = create)]
async fn openai_generates_speech(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/audio/speech",
        client::response().body(b"mp3-bytes".to_vec()),
    );

    let response = Audio::of("Hello there")?.male().instructions("Cheerfully").await?;

    assert_eq!(response.content(), b"mp3-bytes");
    assert_eq!(response.mime_type(), Some("audio/mpeg"));
    http.assert_sent(|request| {
        request.data()
            == json!({
                "speed": 1.0,
                "model": "gpt-4o-mini-tts",
                "input": "Hello there",
                "voice": "ash",
                "response_format": "mp3",
                "instructions": "Cheerfully",
            })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn gemini_generates_speech_as_wav(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "generativelanguage.googleapis.com/*",
        json!({ "steps": [{ "type": "model_output", "content": [{ "type": "audio", "data": base64(&[0, 1, 2, 3]) }] }] }),
    );

    let response = Audio::of("Hi")?.provider(Lab::Gemini).await?;

    let wav = response.content();
    assert_eq!(&wav[..4], b"RIFF");
    assert_eq!(&wav[8..16], b"WAVEfmt ");
    assert_eq!(&wav[44..], &[0, 1, 2, 3]);
    assert_eq!(response.mime_type(), Some("audio/wav"));
    http.assert_sent(|request| {
        request.data()["generation_config"] == json!({ "speech_config": [{ "voice": "Kore" }] })
            && request.data()["response_format"] == json!({ "type": "audio" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn audio_is_faked(_app: Application) -> laravel::Result<()> {
    let _fake = Audio::fake(Vec::<String>::new());

    let response = Audio::of("Read this")?.female().await?;

    assert_eq!(response.content(), b"fake-audio-content");
    Audio::assert_generated(|prompt| prompt.contains("Read") && prompt.is_female());
    Ok(())
}

#[laravel::test(app = create)]
async fn openai_transcribes_audio(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/audio/transcriptions",
        json!({
            "text": "Hello world",
            "segments": [{ "text": "Hello world", "speaker": "A", "start": 0.0, "end": 1.5 }],
            "usage": { "input_tokens": 3, "output_tokens": 2, "seconds": 1.5 },
        }),
    );

    let response = Transcription::from_base64(base64(b"ID3audio"), Some("audio/mpeg"))
        .language("en")
        .model("whisper-1")
        .await?;

    assert_eq!(response.to_string(), "Hello world");
    assert_eq!(response.segments[0].speaker, "A");
    assert_eq!(response.usage.audio_seconds, Some(1.5));
    http.assert_sent(|request| {
        request.has_file("file", "audio.mp3")
            && request.data() == json!({ "model": "whisper-1", "language": "en", "response_format": "json" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn gpt_transcribe_models_take_languages_and_refuse_diarization(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.openai.com/*", json!({ "text": "Salam" }));

    Transcription::from_base64(base64(b"audio"), Some("audio/wav"))
        .language("az")
        .await?;

    http.assert_sent(|request| request.data()["languages[]"] == "az" && request.has_file("file", "audio.wav"));

    let error = Transcription::from_base64(base64(b"audio"), None)
        .diarize(true)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "OpenAI model [gpt-transcribe] does not support diarization."
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn gemini_transcribe_models_get_a_transcription_config(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "generativelanguage.googleapis.com/*",
        json!({
            "steps": [{
                "type": "model_output",
                "content": [{
                    "type": "text",
                    "text": " Hi there. Bye. ",
                    "annotations": [
                        { "type": "word_info", "text": "Hi", "speaker": "1", "start_offset": "0s", "end_offset": "0.5s" },
                        { "type": "word_info", "text": "there.", "speaker": "1", "start_offset": "0.5s", "end_offset": "1s" },
                        { "type": "word_info", "text": "Bye.", "speaker": "2", "start_offset": "1.5s", "end_offset": "2s" },
                    ],
                }],
            }],
            "usage": { "total_input_tokens": 4, "total_output_tokens": 3 },
        }),
    );

    let response = Transcription::from_path(path("speech.mp3"), None)
        .diarize(true)
        .language("en")
        .provider(Lab::Gemini)
        .await?;

    assert_eq!(response.text, "Hi there. Bye.");
    assert_eq!(response.segments.len(), 2);
    assert_eq!(response.segments[0].text, "Hi there.");
    assert!((response.segments[0].end_seconds - 1.0).abs() < f64::EPSILON);
    assert_eq!(response.segments[1].speaker, "2");
    http.assert_sent(|request| {
        request.data()["generation_config"]
            == json!({ "transcription_config": {
                "language_codes": ["en"],
                "mode": { "type": "verbatim", "diarization_mode": "speaker", "timestamp_granularities": ["word"] },
            } })
            && request.data()["model"] == "gemini-3.5-transcribe"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn transcriptions_are_faked_and_dispatch_events(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let _fake = Transcription::fake(["Faked words."]);

    let first = Transcription::from_storage("calls/one.mp3", None).diarize(true).await?;
    let second = Transcription::from_storage("calls/two.mp3", None).await?;

    assert_eq!(first.text, "Faked words.");
    assert_eq!(first.segments[0].speaker, "Speaker 1");
    assert_eq!(second.text, "Fake transcription text.");
    Transcription::assert_generated(|prompt| prompt.is_diarized());
    events.assert_dispatched_where::<TranscriptionGenerated>(|event| event.response.text == "Faked words.");

    let _fake = Transcription::fake([TranscriptionResponse {
        text: "Whole response.".into(),
        segments: Vec::new(),
        usage: Default::default(),
        meta: laravel_ai::data::Meta::new("openai", "whisper-1"),
    }]);
    assert_eq!(
        Transcription::from_storage("calls/three.mp3", None).await?.text,
        "Whole response."
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn stored_images_get_a_random_name(_app: Application) -> laravel::Result<()> {
    laravel::storage::fake("local")?;
    let _fake = Image::fake([base64(b"stored")]);

    let response = Image::of("A cat")?.await?;
    let path = response.store("images", Some("local")).await?;
    let named = response.store_as("images", Some("cat.png"), Some("local")).await?;

    assert!(path.starts_with("images/") && path.ends_with(".png") && path.len() == "images/".len() + 44);
    assert_eq!(named, "images/cat.png");
    assert_eq!(
        laravel::storage::disk("local")?.get("images/cat.png").await?.to_vec(),
        b"stored"
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn fake_lists_mix_responses_and_functions(_app: Application) -> laravel::Result<()> {
    let _fake = Image::fake([
        FakeImageResponse::from(base64(b"first")),
        FakeImageResponse::using(|prompt| Some(FakeMediaResponse::Content(base64(prompt.prompt.as_bytes())))),
        FakeImageResponse::using(|_| None),
    ]);

    assert_eq!(Image::of("A")?.await?.first_image()?.content(), b"first");
    assert_eq!(Image::of("Echo me")?.await?.first_image()?.content(), b"Echo me");
    assert_eq!(Image::of("C")?.await?.first_image()?.content(), b"fake-image-content");
    Ok(())
}

static STORED: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

#[derive(Serialize, Deserialize)]
struct RememberImage {
    label: String,
}

impl QueuedThen<ImageResponse> for RememberImage {
    async fn call(self, response: &ImageResponse) -> laravel::Result<()> {
        let content = String::from_utf8(response.first_image()?.content())?;
        STORED.lock().unwrap().push(format!("{}: {content}", self.label));
        Ok(())
    }
}

laravel_ai::queued_then!(RememberImage => ImageResponse);

#[derive(Serialize, Deserialize)]
struct RememberError;

impl QueuedCatch for RememberError {
    async fn call(self, error: &laravel::Error) -> laravel::Result<()> {
        STORED.lock().unwrap().push(format!("failed: {error}"));
        Ok(())
    }
}

laravel_ai::queued_catch!(RememberError);

#[laravel::test(app = create)]
async fn queued_generations_run_their_callbacks(_app: Application) -> laravel::Result<()> {
    let _fake = Image::fake([base64(b"queued")]);

    Image::of("A cat")?
        .queue()
        .then(RememberImage { label: "cat".into() })
        .catch(RememberError)
        .await?;

    assert!(STORED.lock().unwrap().contains(&"cat: queued".to_owned()));
    Ok(())
}

#[laravel::test(app = create)]
async fn failed_queued_generations_run_their_catch_callbacks(_app: Application) -> laravel::Result<()> {
    let _strict = Image::fake(Vec::<String>::new()).prevent_stray_images(true);

    let _ = Image::of("A dog")?.queue().catch(RememberError).await;

    assert!(
        STORED
            .lock()
            .unwrap()
            .contains(&"failed: Attempted image generation without a fake response.".to_owned()),
        "{:?}",
        STORED.lock().unwrap()
    );
    Ok(())
}
