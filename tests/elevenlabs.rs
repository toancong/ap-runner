//! ElevenLabs: speech and transcriptions.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::{AiServiceProvider, Audio, Transcription};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("ELEVENLABS_API_KEY", "el-key")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
async fn elevenlabs_speaks_and_transcribes(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "api.elevenlabs.io/v1/text-to-speech/*",
            client::response()
                .body(b"mp3".to_vec())
                .header("Content-Type", "audio/mpeg"),
        )
        .with(
            "api.elevenlabs.io/v1/speech-to-text*",
            json!({
                "text": "Hi there",
                "audio_duration_secs": 1.5,
                "words": [
                    { "type": "word", "text": "Hi", "speaker_id": "speaker_0", "start": 0.0, "end": 0.4 },
                    { "type": "spacing", "text": " ", "start": 0.4, "end": 0.5 },
                    { "type": "word", "text": "there", "speaker_id": "speaker_1", "start": 0.5, "end": 1.0 },
                ],
            }),
        );

    let mut options = Map::new();
    options.insert("output_format".into(), json!("mp3_44100_128"));
    options.insert("voice_settings".into(), json!({ "stability": 0.5 }));
    let audio = Audio::of("Hello")?
        .male()
        .with_provider_options(options)
        .provider("eleven")
        .await?;
    let transcription = Transcription::from_base64("SUQz", Some("audio/mpeg"))
        .diarize(true)
        .provider("eleven")
        .await?;

    assert_eq!(audio.content(), b"mp3");
    assert_eq!(transcription.segments.len(), 2);
    assert_eq!(transcription.segments[1].speaker, "speaker_1");
    assert_eq!(transcription.usage.audio_seconds, Some(1.5));
    http.assert_sent(|request| {
        request.url().contains("/text-to-speech/onwK4e9ZLuTAKqWW03F9?output_format=mp3_44100_128")
            && request.header("xi-api-key") == Some("el-key")
            && request.data() == json!({ "voice_settings": { "stability": 0.5 }, "model_id": "eleven_multilingual_v2", "text": "Hello" })
    });
    http.assert_sent(|request| {
        request.url().ends_with("/speech-to-text")
            && request.data() == json!({ "model_id": "scribe_v2", "diarize": "true" })
            && request.has_file("file", "file")
    });
    Ok(())
}
