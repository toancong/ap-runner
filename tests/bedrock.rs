//! Amazon Bedrock: Converse steps and streams, embeddings, images and reranking, with bearer
//! tokens and Signature Version 4.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Embeddings, Image, Lab, Request, Reranking, StreamEventKind, Tool, Tools};
use serde_json::json;
use sha2::{Digest, Sha256};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("AWS_BEARER_TOKEN_BEDROCK", "bt-key"),
            ("AWS_BEDROCK_REGION", "eu-central-1"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn create_signed() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("AWS_BEARER_TOKEN_BEDROCK", "null"),
            ("AWS_BEDROCK_REGION", "us-west-2"),
            ("AWS_ACCESS_KEY_ID", "AKIDEXAMPLE"),
            ("AWS_SECRET_ACCESS_KEY", "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY"),
            ("AWS_SESSION_TOKEN", "session-token"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

const HOST: &str = "bedrock-runtime.eu-central-1.amazonaws.com";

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

struct Forecaster;

impl Agent for Forecaster {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("bedrock".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

struct Chat;

impl Agent for Chat {
    fn instructions(&self) -> String {
        String::new()
    }

    fn provider(&self) -> Option<String> {
        Some("bedrock".into())
    }
}

#[laravel::test(app = create)]
async fn bedrock_converses_with_tools(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        &format!("{HOST}/*"),
        client::sequence()
            .push(client::response().json(json!({
                "output": { "message": { "role": "assistant", "content": [
                    { "text": "Checking." },
                    { "toolUse": { "toolUseId": "t1", "name": "Weather", "input": { "city": "Baku" } } },
                ] } },
                "stopReason": "tool_use",
                "usage": { "inputTokens": 5, "outputTokens": 2, "cacheReadInputTokens": 3 },
            })))
            .push(client::response().json(json!({
                "output": { "message": { "role": "assistant", "content": [
                    { "reasoningContent": { "reasoningText": { "text": "Easy.", "signature": "sig" } } },
                    { "text": "Sunny." },
                ] } },
                "stopReason": "end_turn",
                "usage": { "inputTokens": 8, "outputTokens": 1 },
            }))),
    );

    let response = Forecaster.prompt("Weather?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.usage.input_tokens, 16);
    http.assert_sent(|request| {
        request.url() == format!("https://{HOST}/model/global.anthropic.claude-sonnet-5-5/converse")
            && request.header("authorization") == Some("Bearer bt-key")
            && request.data()
                == json!({
                    "messages": [{ "role": "user", "content": [{ "text": "Weather?" }] }],
                    "system": [{ "text": "Be brief." }],
                    "toolConfig": { "tools": [{ "toolSpec": {
                        "name": "Weather",
                        "description": "Weather.",
                        "inputSchema": { "json": {
                            "type": "object",
                            "properties": { "city": { "type": "string" } },
                            "required": ["city"],
                            "additionalProperties": false,
                        } },
                    } }] },
                })
    });
    http.assert_sent(|request| {
        let data = request.data();
        data["messages"][1]
            == json!({ "role": "assistant", "content": [
                { "text": "Checking." },
                { "toolUse": { "toolUseId": "t1", "name": "Weather", "input": { "city": "Baku" } } },
            ] })
            && data["messages"][2]
                == json!({ "role": "user", "content": [
                    { "toolResult": { "toolUseId": "t1", "content": [{ "text": "Sunny" }] } },
                ] })
    });
    Ok(())
}

/// An `application/vnd.amazon.eventstream` message.
fn frame(event_type: &str, payload: serde_json::Value) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for byte in bytes {
            crc ^= u32::from(*byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }
    let mut headers = Vec::new();
    for (name, value) in [
        (":event-type", event_type),
        (":content-type", "application/json"),
        (":message-type", "event"),
    ] {
        headers.push(u8::try_from(name.len()).unwrap());
        headers.extend_from_slice(name.as_bytes());
        headers.push(7);
        headers.extend_from_slice(&u16::try_from(value.len()).unwrap().to_be_bytes());
        headers.extend_from_slice(value.as_bytes());
    }
    let payload = payload.to_string().into_bytes();
    let total = u32::try_from(12 + headers.len() + payload.len() + 4).unwrap();
    let mut out = Vec::new();
    out.extend_from_slice(&total.to_be_bytes());
    out.extend_from_slice(&u32::try_from(headers.len()).unwrap().to_be_bytes());
    out.extend_from_slice(&crc32(&out).to_be_bytes());
    out.extend_from_slice(&headers);
    out.extend_from_slice(&payload);
    out.extend_from_slice(&crc32(&out).to_be_bytes());
    out
}

#[laravel::test(app = create)]
async fn bedrock_streams_event_stream_frames(_app: Application) -> laravel::Result<()> {
    let body: Vec<u8> = [
        frame("messageStart", json!({ "role": "assistant" })),
        frame(
            "contentBlockDelta",
            json!({ "contentBlockIndex": 0, "delta": { "reasoningContent": { "text": "Hmm." } } }),
        ),
        frame(
            "contentBlockDelta",
            json!({ "contentBlockIndex": 0, "delta": { "reasoningContent": { "signature": "sig" } } }),
        ),
        frame("contentBlockStop", json!({ "contentBlockIndex": 0 })),
        frame(
            "contentBlockDelta",
            json!({ "contentBlockIndex": 1, "delta": { "text": "Hel" } }),
        ),
        frame(
            "contentBlockDelta",
            json!({ "contentBlockIndex": 1, "delta": { "text": "lo" } }),
        ),
        frame("contentBlockStop", json!({ "contentBlockIndex": 1 })),
        frame("messageStop", json!({ "stopReason": "end_turn" })),
        frame(
            "metadata",
            json!({ "usage": { "inputTokens": 3, "outputTokens": 2 }, "metrics": { "latencyMs": 10 } }),
        ),
    ]
    .concat();
    let http = client::fake().with(
        &format!("{HOST}/*"),
        client::response()
            .body(body)
            .header("Content-Type", "application/vnd.amazon.eventstream"),
    );

    let mut stream = Chat.stream("Hi")?;
    let mut text = String::new();
    let mut reasoning = String::new();
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        let event = event?;
        kinds.push(event.event_type());
        match event.kind {
            StreamEventKind::TextDelta { delta, .. } => text.push_str(&delta),
            StreamEventKind::ReasoningDelta { delta, .. } => reasoning.push_str(&delta),
            _ => {}
        }
    }

    assert_eq!(text, "Hello");
    assert_eq!(reasoning, "Hmm.");
    for kind in [
        "stream_start",
        "reasoning_start",
        "reasoning_end",
        "text_start",
        "text_end",
    ] {
        assert!(kinds.iter().any(|seen| seen == kind), "{kind} in {kinds:?}");
    }
    http.assert_sent(|request| {
        request.url() == format!("https://{HOST}/model/global.anthropic.claude-sonnet-5-5/converse-stream")
            && request.data() == json!({ "messages": [{ "role": "user", "content": [{ "text": "Hi" }] }] })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn bedrock_generates_titan_embeddings(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        &format!("{HOST}/*"),
        client::sequence()
            .push(client::response().json(json!({ "embedding": [0.1, 0.2], "inputTextTokenCount": 3 })))
            .push(client::response().json(json!({ "embedding": [0.3, 0.4], "inputTextTokenCount": 4 }))),
    );

    let response = Embeddings::for_inputs(["alpha", "beta"]).provider(Lab::Bedrock).await?;

    assert_eq!(response.embeddings, vec![vec![0.1, 0.2], vec![0.3, 0.4]]);
    assert_eq!(response.usage.input_tokens, 7);
    assert_eq!(response.meta.model.as_deref(), Some("amazon.titan-embed-text-v2:0"));
    http.assert_sent(|request| {
        request.url() == format!("https://{HOST}/model/amazon.titan-embed-text-v2%3A0/invoke")
            && request.header("accept") == Some("application/json")
            && request.data() == json!({ "inputText": "beta", "dimensions": 1024 })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn bedrock_generates_nova_canvas_images(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(&format!("{HOST}/*"), json!({ "images": ["cG5n"] }));

    let response = Image::of("A lighthouse")?
        .portrait()
        .quality("high")
        .provider(Lab::Bedrock)
        .await?;

    assert_eq!(response.first_image()?.content(), b"png");
    assert_eq!(response.first_image()?.mime(), "image/png");
    http.assert_sent(|request| {
        request.url() == format!("https://{HOST}/model/amazon.nova-canvas-v1%3A0/invoke")
            && request.data()
                == json!({
                    "taskType": "TEXT_IMAGE",
                    "textToImageParams": { "text": "A lighthouse" },
                    "imageGenerationConfig": { "numberOfImages": 1, "quality": "premium", "width": 768, "height": 1152 },
                })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn bedrock_reranks_with_cohere(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        &format!("{HOST}/*"),
        json!({ "results": [{ "index": 1, "relevance_score": 0.9 }, { "index": 0, "relevance_score": 0.2 }] }),
    );

    let response = Reranking::of(["Cats purr.", "Rust is fast."])?
        .provider(Lab::Bedrock)
        .limit(Some(2))
        .rerank("programming")
        .await?;

    assert_eq!(response.documents(), ["Rust is fast.", "Cats purr."]);
    http.assert_sent(|request| {
        request.url() == format!("https://{HOST}/model/cohere.rerank-v3-5%3A0/invoke")
            && request.data()
                == json!({ "query": "programming", "documents": ["Cats purr.", "Rust is fast."], "top_n": 2, "api_version": 2 })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn bedrock_throttling_is_a_rate_limit(_app: Application) -> laravel::Result<()> {
    let _http = client::fake().with(
        &format!("{HOST}/*"),
        client::response()
            .status(429)
            .header(
                "x-amzn-ErrorType",
                "ThrottlingException:http://internal.amazon.com/coral/com.amazon.bedrock/",
            )
            .json(json!({ "message": "Too many requests, please wait before trying again." })),
    );

    let error = Embeddings::for_inputs(["alpha"])
        .provider(Lab::Bedrock)
        .await
        .unwrap_err();

    assert_eq!(error.to_string(), "Application rate limited by AI provider [bedrock].");
    Ok(())
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut block = [0u8; 64];
    block[..key.len()].copy_from_slice(key);
    let inner = Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x36))
        .chain_update(data)
        .finalize();
    Sha256::new()
        .chain_update(block.map(|byte| byte ^ 0x5c))
        .chain_update(inner)
        .finalize()
        .to_vec()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The request's `Authorization` header recomputed by Signature Version 4's published steps.
fn expected_authorization(request: &laravel::http::client::Request) -> String {
    let date = request.header("x-amz-date").unwrap_or_default().to_owned();
    let canonical_request = format!(
        "POST\n/model/amazon.titan-embed-text-v2%253A0/invoke\n\nhost:bedrock-runtime.us-west-2.amazonaws.com\nx-amz-date:{date}\nx-amz-security-token:session-token\n\nhost;x-amz-date;x-amz-security-token\n{}",
        hex(&Sha256::digest(request.body()))
    );
    let scope = format!("{}/us-west-2/bedrock/aws4_request", &date[..8]);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{date}\n{scope}\n{}",
        hex(&Sha256::digest(canonical_request.as_bytes()))
    );
    let mut key = hmac(b"AWS4wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY", &date.as_bytes()[..8]);
    for part in ["us-west-2", "bedrock", "aws4_request"] {
        key = hmac(&key, part.as_bytes());
    }
    format!(
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/{scope}, SignedHeaders=host;x-amz-date;x-amz-security-token, Signature={}",
        hex(&hmac(&key, string_to_sign.as_bytes()))
    )
}

#[laravel::test(app = create_signed)]
async fn bedrock_signs_requests_with_access_keys(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "bedrock-runtime.us-west-2.amazonaws.com/*",
        json!({ "embedding": [0.1], "inputTextTokenCount": 1 }),
    );

    Embeddings::for_inputs(["alpha"]).provider(Lab::Bedrock).await?;

    http.assert_sent(|request| {
        let date = request.header("x-amz-date").unwrap_or_default();
        date.len() == 16
            && date.ends_with('Z')
            && request.header("x-amz-security-token") == Some("session-token")
            && request.header("authorization") == Some(expected_authorization(request).as_str())
    });
    Ok(())
}
