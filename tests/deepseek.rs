//! DeepSeek: Chat Completions with JSON-object structured output and replayed reasoning.

use futures_util::StreamExt;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::files::{Document, Image};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Lab, Request, StreamEventKind, Tool, ToolChoice, Tools};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("DEEPSEEK_API_KEY", "ds-key")])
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

struct Forecaster;

impl Agent for Forecaster {
    fn instructions(&self) -> String {
        "Be brief.".into()
    }

    fn provider(&self) -> Option<String> {
        Some(Lab::DeepSeek.to_string())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

struct Picky;

impl Agent for Picky {
    fn instructions(&self) -> String {
        String::new()
    }

    fn provider(&self) -> Option<String> {
        Some("deepseek".into())
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }

    fn tool_choice(&self) -> Option<ToolChoice> {
        Some(ToolChoice::tool("Weather"))
    }

    fn max_tokens(&self) -> Option<u32> {
        Some(64)
    }
}

struct Structured;

impl Agent for Structured {
    fn instructions(&self) -> String {
        "Rate it.".into()
    }

    fn provider(&self) -> Option<String> {
        Some("deepseek".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("score".into(), schema.integer().required())])
    }
}

fn reply(text: &str) -> serde_json::Value {
    json!({
        "model": "deepseek-flash",
        "choices": [{ "finish_reason": "stop", "message": { "content": text } }],
        "usage": { "prompt_tokens": 3, "completion_tokens": 1 },
    })
}

#[laravel::test(app = create)]
async fn a_tool_call_step_replays_its_reasoning(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.deepseek.com/v1/chat/completions",
        client::sequence()
            .push(client::response().json(json!({
                "model": "deepseek-flash",
                "choices": [{ "finish_reason": "tool_calls", "message": {
                    "content": null,
                    "reasoning_content": "Need the weather.",
                    "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }],
                } }],
                "usage": { "prompt_tokens": 9, "completion_tokens": 3, "prompt_cache_hit_tokens": 4 },
            })))
            .push(client::response().json(reply("Sunny."))),
    );

    let response = Forecaster.prompt("Weather in Baku?").await?;

    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.steps.len(), 2);
    assert_eq!(response.steps[0].usage.cache_read_input_tokens, Some(4));
    http.assert_sent(|request| {
        request.header("authorization") == Some("Bearer ds-key")
            && request.data()
                == json!({
                    "model": "deepseek-flash",
                    "messages": [
                        { "role": "system", "content": "Be brief." },
                        { "role": "user", "content": "Weather in Baku?" },
                    ],
                    "tool_choice": "auto",
                    "tools": [{ "type": "function", "function": {
                        "name": "Weather",
                        "description": "Weather.",
                        "parameters": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"], "additionalProperties": false },
                    } }],
                })
    });
    http.assert_sent(|request| {
        let messages = &request.data()["messages"];
        messages[2]
            == json!({
                "role": "assistant",
                "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }],
                "reasoning_content": "Need the weather.",
            })
            && messages[3] == json!({ "role": "tool", "tool_call_id": "call_1", "content": "Sunny" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn a_tool_call_without_reasoning_replays_empty_reasoning(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.deepseek.com/v1/chat/completions",
        client::sequence()
            .push(client::response().json(json!({
                "model": "deepseek-flash",
                "choices": [{ "finish_reason": "tool_calls", "message": {
                    "tool_calls": [{ "id": "call_1", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } }],
                } }],
            })))
            .push(client::response().json(reply("Done."))),
    );

    Picky.prompt("Weather?").await?;

    http.assert_sent(|request| {
        let data = request.data();
        data["tool_choice"] == json!({ "type": "function", "function": { "name": "Weather" } })
            && data["max_completion_tokens"] == 64
            && data["messages"][0] == json!({ "role": "user", "content": "Weather?" })
    });
    http.assert_sent(|request| request.data()["messages"][1]["reasoning_content"] == "");
    Ok(())
}

#[laravel::test(app = create)]
async fn structured_output_is_a_json_object_with_the_schema_in_the_instructions(
    _app: Application,
) -> laravel::Result<()> {
    let http = client::fake().with("api.deepseek.com/v1/chat/completions", reply("{\"score\":7}"));

    let response = Structured.prompt("Rate Baku").await?;

    assert_eq!(
        response.structured.as_ref().map(|data| data["score"].clone()),
        Some(json!(7))
    );
    http.assert_sent(|request| {
        let data = request.data();
        data["response_format"] == json!({ "type": "json_object" })
            && data["messages"][0]["content"].as_str().is_some_and(|content| {
                content.starts_with("Rate it.\n\nYou MUST respond EXCLUSIVELY with a JSON object")
                    && content.contains("\n    \"type\": \"object\",")
            })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn images_are_sent_and_documents_fail(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.deepseek.com/v1/chat/completions", reply("A cat."));

    Forecaster
        .prompt("What is it?")
        .attachments([
            Image::from_base64("aGk=", Some("image/png")),
            Image::from_url("https://example.com/cat.jpg"),
        ])
        .await?;
    let error = Forecaster
        .prompt("Read it")
        .attachments([Document::from_base64("aGk=", Some("application/pdf"))])
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "DeepSeek does not support document attachments. Only image attachments are supported."
    );
    http.assert_sent(|request| {
        request.data()["messages"][1]["content"]
            == json!([
                { "type": "text", "text": "What is it?" },
                { "type": "image_url", "image_url": { "url": "data:image/png;base64,aGk=" } },
                { "type": "image_url", "image_url": { "url": "https://example.com/cat.jpg" } },
            ])
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn errors_in_the_body_fail(_app: Application) {
    let _http = client::fake().with(
        "api.deepseek.com/v1/chat/completions",
        json!({ "error": { "type": "invalid_request_error", "message": "Bad model." } }),
    );

    let error = Forecaster.prompt("Hi").await.unwrap_err();

    assert_eq!(error.to_string(), "DeepSeek Error: [invalid_request_error] Bad model.");
}

#[laravel::test(app = create)]
async fn a_stream_ends_reasoning_and_collects_tool_calls(_app: Application) -> laravel::Result<()> {
    let sse = [
        r#"{"model":"deepseek-flash","choices":[{"delta":{"reasoning_content":"Hm"}}]}"#,
        r#"{"choices":[{"delta":{"reasoning_content":"m."}}]}"#,
        r#"{"choices":[{"delta":{"content":"Che"}}]}"#,
        r#"{"choices":[{"delta":{"content":"cking."}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"Weather","arguments":"{\"city\""}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":":\"Baku\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":4,"completion_tokens":2,"prompt_cache_hit_tokens":1}}"#,
        "[DONE]",
    ]
    .iter()
    .map(|data| format!("data: {data}\n\n"))
    .collect::<String>();
    let http = client::fake().with(
        "api.deepseek.com/v1/chat/completions",
        client::sequence()
            .push(client::response().body(sse).header("Content-Type", "text/event-stream"))
            .push(
                client::response()
                    .body("data: {\"choices\":[{\"delta\":{\"content\":\"Sunny.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
                    .header("Content-Type", "text/event-stream"),
            ),
    );

    let mut stream = Forecaster.stream("Weather?")?;
    let mut kinds = Vec::new();
    while let Some(event) = stream.next().await {
        kinds.push(event?.kind);
    }

    let names: Vec<&str> = kinds
        .iter()
        .map(|kind| match kind {
            StreamEventKind::StreamStart { .. } => "start",
            StreamEventKind::ReasoningStart { .. } => "reasoning_start",
            StreamEventKind::ReasoningDelta { .. } => "reasoning_delta",
            StreamEventKind::ReasoningEnd { .. } => "reasoning_end",
            StreamEventKind::TextStart { .. } => "text_start",
            StreamEventKind::TextDelta { .. } => "text_delta",
            StreamEventKind::TextEnd { .. } => "text_end",
            StreamEventKind::ToolInputStart { .. } => "input_start",
            StreamEventKind::ToolInputDelta { .. } => "input_delta",
            StreamEventKind::ToolCall { .. } => "tool_call",
            StreamEventKind::ToolResult { .. } => "tool_result",
            _ => "other",
        })
        .collect();
    assert_eq!(
        &names[..12],
        [
            "start",
            "reasoning_start",
            "reasoning_delta",
            "reasoning_delta",
            "reasoning_end",
            "text_start",
            "text_delta",
            "text_delta",
            "input_start",
            "input_delta",
            "input_delta",
            "text_end",
        ]
    );
    assert!(
        kinds.iter().any(
            |kind| matches!(kind, StreamEventKind::ToolCall { tool_call } if tool_call.arguments["city"] == "Baku")
        )
    );
    http.assert_sent(|request| {
        let data = request.data();
        data["stream"] == true && data["stream_options"] == json!({ "include_usage": true })
    });
    http.assert_sent(|request| {
        request.data()["messages"][2]["reasoning_content"] == "Hmm."
            && request.data()["messages"][2]["content"] == "Checking."
    });
    Ok(())
}
