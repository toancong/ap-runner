//! OpenRouter: Chat Completions with server tools, reasoning details and citations, embeddings,
//! images, speech, transcriptions, files and decisions.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::classification::{Answer, Question};
use laravel_ai::files::{Audio as AudioFile, Document, Image as ImageFile};
use laravel_ai::provider_tools::{WebFetch, WebSearch};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{
    Agent, AiServiceProvider, Audio, Classification, Embeddings, Files, Image, ProviderConfig, Request,
    StreamEventKind, Tool, Tools, Transcription,
};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            let ai = config.section_mut::<laravel_ai::AiConfig>();
            ai.providers.insert(
                "openrouter".into(),
                ProviderConfig::new("openrouter")
                    .key("or-key")
                    .option("http_referer", "https://example.com")
                    .option("x_title", "Example"),
            );
        })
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
}

struct Researcher;

impl Agent for Researcher {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("openrouter".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
        tools.provider(WebSearch::new().max(3).location(Some("Baku"), None, Some("AZ")));
        let mut options = Map::new();
        options.insert("engine".into(), json!("native"));
        tools.provider(WebFetch::new().allow(["example.com"]).with_provider_options(options));
    }
}

struct Chatty;

impl Agent for Chatty {
    fn instructions(&self) -> String {
        String::new()
    }

    fn provider(&self) -> Option<String> {
        Some("openrouter".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

fn path(name: &str) -> String {
    format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))
}

#[laravel::test(app = create)]
async fn a_tool_call_step_with_server_tools_reasoning_details_and_citations(_app: Application) -> laravel::Result<()> {
    let details = json!([{ "type": "reasoning.text", "text": "Look it up.", "signature": "sig", "index": 0 }]);
    let http = client::fake().with(
        "openrouter.ai/api/v1/chat/completions",
        client::sequence()
            .push(client::response().json(json!({
                "model": "anthropic/claude-sonnet-5.5",
                "choices": [{ "finish_reason": "tool_calls", "message": {
                    "content": null,
                    "reasoning_details": details,
                    "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }],
                } }],
                "usage": { "prompt_tokens": 9, "completion_tokens": 3, "prompt_tokens_details": { "cached_tokens": 2, "cache_write_tokens": 5 } },
            })))
            .push(client::response().json(json!({
                "model": "anthropic/claude-sonnet-5.5",
                "choices": [{ "finish_reason": "stop", "message": {
                    "content": "Sunny.",
                    "reasoning": "Done.",
                    "annotations": [{ "type": "url_citation", "url_citation": { "url": "https://weather.example", "title": "Weather", "start_index": 0, "end_index": 6 } }],
                } }],
            }))),
    );

    let response = Researcher.prompt("Weather in Baku?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.steps[0].reasoning, "Look it up.");
    assert_eq!(response.steps[0].usage.cache_write_input_tokens, Some(5));
    assert_eq!(response.steps[1].meta.citations[0].url, "https://weather.example");
    assert_eq!(response.steps[1].meta.citations[0].end_index, Some(6));
    http.assert_sent(|request| {
        let data = request.data();
        request.header("authorization") == Some("Bearer or-key")
            && request.header("http-referer") == Some("https://example.com")
            && request.header("x-openrouter-title") == Some("Example")
            && data["model"] == "anthropic/claude-sonnet-5.5"
            && data["messages"][0] == json!({ "role": "system", "content": "Be brief." })
            && data["tool_choice"] == "auto"
            && data["tools"][1]
                == json!({ "type": "openrouter:web_search", "parameters": { "max_uses": 3, "user_location": { "type": "approximate", "city": "Baku", "country": "AZ" } } })
            && data["tools"][2]
                == json!({ "type": "openrouter:web_fetch", "parameters": { "allowed_domains": ["example.com"], "engine": "native" } })
    });
    http.assert_sent(|request| {
        let messages = &request.data()["messages"];
        messages[2]["tool_calls"][0]["id"] == "call_1"
            && messages[2]["reasoning_details"] == details
            && messages[3] == json!({ "role": "tool", "tool_call_id": "call_1", "content": "Sunny" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn documents_and_audio_attachments(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "openrouter.ai/api/v1/chat/completions",
        json!({ "model": "m", "choices": [{ "finish_reason": "stop", "message": { "content": "Ok." } }] }),
    );

    Chatty
        .prompt("Read these")
        .attachments([
            Document::from_base64("aGk=", Some("application/pdf")),
            Document::from_path(path("report.pdf")),
            Document::from_url("https://example.com/report.pdf"),
            AudioFile::from_base64("SUQz", Some("audio/mpeg")),
        ])
        .await?;
    let provider_file = Chatty
        .prompt("Read it")
        .attachments([Document::from_id("file_1")])
        .await
        .unwrap_err();
    let video = Chatty
        .prompt("Watch it")
        .attachments([laravel_ai::files::Video::from_url("https://example.com/clip.mp4")])
        .await
        .unwrap_err();

    assert_eq!(
        provider_file.to_string(),
        "Provider-stored attachments are not supported by OpenRouter; uploaded files may only be loaded into a sandbox container by the shell tool."
    );
    assert_eq!(
        video.to_string(),
        "Unsupported attachment type [Laravel\\Ai\\Files\\RemoteVideo]"
    );
    http.assert_sent(|request| {
        let content = &request.data()["messages"][0]["content"];
        content[1] == json!({ "type": "file", "file": { "filename": "document.pdf", "file_data": "data:application/pdf;base64,aGk=" } })
            && content[2]["file"]["filename"].is_null()
            && content[2]["file"]["file_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("data:application/pdf;base64,"))
            && content[3] == json!({ "type": "file", "file": { "file_data": "https://example.com/report.pdf" } })
            && content[4] == json!({ "type": "input_audio", "input_audio": { "format": "mp3", "data": "SUQz" } })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn rate_limits_in_the_body_fail_over(_app: Application) {
    let _http = client::fake().with(
        "openrouter.ai/api/v1/chat/completions",
        json!({ "error": { "code": 429, "message": "Slow down." } }),
    );

    let error = Chatty.prompt("Hi").await.unwrap_err();

    assert_eq!(error.to_string(), "OpenRouter Error: [429] Slow down.");
}

#[laravel::test(app = create)]
async fn other_errors_in_the_body_fail(_app: Application) {
    let _http = client::fake().with(
        "openrouter.ai/api/v1/chat/completions",
        json!({ "error": { "code": 400, "message": "Bad request." } }),
    );

    let error = Chatty.prompt("Hi").await.unwrap_err();

    assert_eq!(error.to_string(), "OpenRouter Error: [400] Bad request.");
}

#[laravel::test(app = create)]
async fn a_stream_merges_reasoning_details_and_cites(_app: Application) -> laravel::Result<()> {
    let sse = [
        r#"{"model":"anthropic/claude-sonnet-5.5","choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"Hm","index":0}]}}]}"#,
        r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"m.","signature":"sig","index":0}]}}]}"#,
        r#"{"choices":[{"delta":{"content":"Checking.","annotations":[{"type":"url_citation","url_citation":{"url":"https://weather.example","title":"Weather"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"Weather","arguments":"{\"city\":\"Baku\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#,
        "[DONE]",
    ]
    .iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>();
    let http = client::fake().with(
        "openrouter.ai/api/v1/chat/completions",
        client::sequence()
            .push(client::response().body(sse).header("Content-Type", "text/event-stream"))
            .push(
                client::response()
                    .body("data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"error\",\"error\":{\"code\":502,\"message\":\"Upstream failed.\"}}]}\n\n")
                    .header("Content-Type", "text/event-stream"),
            ),
    );

    let mut stream = Chatty.stream("Weather?")?;
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => kinds.push(event.kind),
            Err(_) => break,
        }
    }

    let reasoning: String = kinds
        .iter()
        .filter_map(|kind| match kind {
            StreamEventKind::ReasoningDelta { delta, .. } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning, "Hmm.");
    assert!(kinds.iter().any(
        |kind| matches!(kind, StreamEventKind::Citation { citation, .. } if citation.url == "https://weather.example")
    ));
    assert!(kinds.iter().any(|kind| matches!(kind, StreamEventKind::Error { code, message, .. } if code == "502" && message == "Upstream failed.")));
    http.assert_sent(|request| {
        request.data()["messages"][1]["reasoning_details"]
            == json!([{ "type": "reasoning.text", "text": "Hmm.", "index": 0, "signature": "sig" }])
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn embeddings_images_speech_and_transcriptions(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "openrouter.ai/api/v1/embeddings",
            json!({ "data": [{ "embedding": [0.5, 0.25] }], "usage": { "prompt_tokens": 3 } }),
        )
        .with(
            "openrouter.ai/api/v1/images",
            json!({ "data": [{ "b64_json": "cG5n", "media_type": "image/webp" }], "usage": { "prompt_tokens": 5, "completion_tokens": 9 } }),
        )
        .with(
            "openrouter.ai/api/v1/audio/speech",
            client::response().body(b"pcm".to_vec()).header("Content-Type", "audio/pcm"),
        )
        .with(
            "openrouter.ai/api/v1/audio/transcriptions",
            json!({ "text": "Hello", "usage": { "input_tokens": 7, "output_tokens": 2, "seconds": 1.5 } }),
        );

    let embeddings = Embeddings::for_inputs(["hi"]).provider("openrouter").await?;
    let mut config = Map::new();
    config.insert("image_config".into(), json!({ "image_size": "2K" }));
    let image = Image::of("A cat")?
        .square()
        .quality("high")
        .attachments([ImageFile::from_base64("aGk=", Some("image/png"))])
        .with_provider_options(config)
        .provider("openrouter")
        .await?;
    let audio = Audio::of("Hello")?
        .male()
        .instructions("Calmly.")
        .provider("openrouter")
        .await?;
    let transcription = Transcription::from_base64("AAAA", Some("audio/pcm"))
        .language("en")
        .provider("openrouter")
        .await?;
    let diarized = Transcription::from_base64("SUQz", Some("audio/mpeg"))
        .diarize(true)
        .provider("openrouter")
        .await
        .unwrap_err();

    assert_eq!(embeddings.embeddings, vec![vec![0.5, 0.25]]);
    assert_eq!(image.images[0].mime.as_deref(), Some("image/webp"));
    assert_eq!(image.usage.text.output_tokens, 9);
    assert_eq!(audio.content(), b"pcm");
    assert_eq!(audio.mime_type(), Some("audio/pcm"));
    assert_eq!(transcription.text, "Hello");
    assert_eq!(transcription.usage.audio_seconds, Some(1.5));
    assert_eq!(
        diarized.to_string(),
        "OpenRouter does not support diarized transcription. Use the ElevenLabs, Mistral, or Gemini provider for diarization."
    );
    http.assert_sent(|request| {
        request.url().ends_with("/embeddings")
            && request.data() == json!({ "model": "google/gemini-embedding-001", "input": ["hi"], "dimensions": 1536 })
    });
    http.assert_sent(|request| {
        request.url().ends_with("/images")
            && request.data()
                == json!({
                    "resolution": "4K",
                    "model": "google/gemini-3.1-flash-image",
                    "prompt": "A cat",
                    "aspect_ratio": "1:1",
                    "input_references": [{ "type": "image_url", "image_url": { "url": "data:image/png;base64,aGk=" } }],
                })
    });
    http.assert_sent(|request| {
        request.url().ends_with("/audio/speech")
            && request.data()
                == json!({
                    "speed": 1.0,
                    "model": "google/gemini-3.8-flash-lite-tts",
                    "input": "Hello",
                    "voice": "Puck",
                    "response_format": "pcm",
                    "instructions": "Calmly.",
                })
    });
    http.assert_sent(|request| {
        let data = request.data();
        request.url().ends_with("/audio/transcriptions")
            && data["model"] == "openai/gpt-transcribe"
            && data["language"] == "en"
            && data["input_audio"]["format"] == "wav"
            && data["input_audio"]["data"]
                .as_str()
                .is_some_and(|wav| wav.starts_with("UklGR"))
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn files_use_the_global_endpoint(_app: Application) -> laravel::Result<()> {
    let http = client::fake()
        .with(
            "openrouter.ai/api/v1/files/file-1",
            json!({ "id": "file-1", "mime_type": "text/plain" }),
        )
        .with("openrouter.ai/api/v1/files", json!({ "id": "file-1" }));

    let stored = Files::put_content("Hello", Some("text/plain"), Some("hello.txt"), Some("openrouter")).await?;
    let fetched = Files::get("file-1", Some("openrouter")).await?;
    Files::delete("file-1", Some("openrouter")).await?;

    assert_eq!(stored.id, "file-1");
    assert_eq!(fetched.id, "file-1");
    assert_eq!(fetched.mime_type(), Some("text/plain"));
    http.assert_sent(|request| {
        request.method() == "POST"
            && request.url() == "https://openrouter.ai/api/v1/files"
            && request.header("authorization") == Some("Bearer or-key")
            && request.has_file("file", "hello.txt")
    });
    http.assert_sent(|request| {
        request.method() == "DELETE" && request.url() == "https://openrouter.ai/api/v1/files/file-1"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn decisions_with_images(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "openrouter.ai/api/alpha/decisions",
        json!({
            "model": "~typesafe/jev-1",
            "answers": { "spam": { "type": "noul", "noul": 0.1 } },
            "usage": { "input_tokens": 11, "output_tokens": 1 },
        }),
    );

    let response = Classification::of_with(
        "Is this spam?",
        vec![(Some("photo".into()), ImageFile::from_path(path("photo.png")))],
    )?
    .question("spam", Question::boolean("Is this spam?"))
    .provider("openrouter")
    .classify()
    .await?;

    assert!(
        matches!(response.answers[0].1, Answer::Boolean { probability } if (probability - 0.1).abs() < f64::EPSILON)
    );
    assert_eq!(response.meta.model.as_deref(), Some("~typesafe/jev-1"));
    assert_eq!(response.usage.input_tokens, 11);
    http.assert_sent(|request| {
        let data = request.data();
        request.url() == "https://openrouter.ai/api/alpha/decisions"
            && data["model"] == "~typesafe/jev-latest"
            && data["state"][0] == "Is this spam?"
            && data["state"][1] == "photo:"
            && data["state"][2]["type"] == "image_url"
            && data["state"][2]["image_url"]["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("data:image/png;base64,"))
            && data["questions"] == json!({ "spam": { "type": "noul", "instructions": "Is this spam?" } })
    });
    Ok(())
}
