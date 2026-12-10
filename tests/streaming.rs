//! Streaming: events, the generation loop over OpenAI's server-sent events, the browser
//! responses, and the fake.

use futures_util::StreamExt;
use laravel::foundation::ApplicationBuilder;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{AgentStreamed, StreamingAgent};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Request, StreamEventKind, Tool, Tools};
use serde_json::json;

fn configure() -> ApplicationBuilder {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([
            ("OPENAI_API_KEY", "sk-openai"),
            ("ANTHROPIC_API_KEY", "sk-anthropic"),
            ("GEMINI_API_KEY", "gemini-key"),
        ])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .with_routing(|routing, _| {
            routing.web(|route| {
                route.get("/chat", async || SalesCoach.stream("Hello"));
                route.get("/vercel", async || {
                    SalesCoach
                        .stream("Hello")
                        .map(|response| response.using_vercel_data_protocol(None))
                });
            });
        })
}

fn create() -> Application {
    configure().create()
}

struct SalesCoach;

impl Agent for SalesCoach {
    fn instructions(&self) -> String {
        "You are a sales coach.".into()
    }
}

struct Weather;

impl Tool for Weather {
    fn description(&self) -> String {
        "Gets the weather in a city.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        Ok(format!(
            "Sunny in {}",
            request.get("city").and_then(|city| city.as_str()).unwrap_or_default()
        ))
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("city".into(), schema.string().required())]
    }
}

struct Assistant;

impl Agent for Assistant {
    fn instructions(&self) -> String {
        "You help with the weather.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }
}

struct Scorer;

impl Agent for Scorer {
    fn instructions(&self) -> String {
        "Score it.".into()
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("score".into(), schema.integer().required())])
    }
}

fn sse(events: &[serde_json::Value]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

fn text_stream(text: &str) -> String {
    sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_1", "model": "gpt-6.2-sol" } }),
        json!({ "type": "response.output_text.delta", "delta": text }),
        json!({ "type": "response.output_text.done" }),
        json!({ "type": "response.completed", "response": {
            "id": "resp_1", "model": "gpt-6.2-sol", "status": "completed",
            "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
            "usage": { "input_tokens": 10, "output_tokens": 5 },
        } }),
    ])
}

#[laravel::test(app = create)]
async fn an_agent_streams_its_answer(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::response()
            .header("content-type", "text/event-stream")
            .body(text_stream("Close the deal.")),
    );

    let mut stream = SalesCoach.stream("Analyze this")?;
    let mut types = Vec::new();
    while let Some(event) = stream.next().await {
        types.push(event?.event_type());
    }
    assert_eq!(
        types,
        ["stream_start", "text_start", "text_delta", "text_end", "stream_end"]
    );

    http.assert_sent(|request| request.data()["stream"] == json!(true));
    events.assert_dispatched::<StreamingAgent>();
    events.assert_dispatched_where::<AgentStreamed>(|event| event.response.text == "Close the deal.");
    Ok(())
}

#[laravel::test(app = create)]
async fn streamed_tool_calls_run_and_the_loop_continues(_app: Application) -> laravel::Result<()> {
    let tool_step = sse(&[
        json!({ "type": "response.created", "response": { "id": "resp_1", "model": "gpt-6.2-sol" } }),
        json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Weather" } }),
        json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "{\"city\":" }),
        json!({ "type": "response.function_call_arguments.delta", "item_id": "fc_1", "delta": "\"Baku\"}" }),
        json!({ "type": "response.function_call_arguments.done", "item_id": "fc_1", "arguments": "{\"city\":\"Baku\"}" }),
        json!({ "type": "response.completed", "response": {
            "id": "resp_1", "model": "gpt-6.2-sol", "status": "completed",
            "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Weather", "arguments": "{\"city\":\"Baku\"}" }],
            "usage": { "input_tokens": 5, "output_tokens": 3 },
        } }),
    ]);
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(
                client::response()
                    .header("content-type", "text/event-stream")
                    .body(tool_step),
            )
            .push(
                client::response()
                    .header("content-type", "text/event-stream")
                    .body(text_stream("It is sunny.")),
            ),
    );

    let response = Assistant.stream("Weather in Baku?")?.collect().await?;
    let types: Vec<String> = response.events.iter().map(|event| event.event_type()).collect();
    assert_eq!(
        types,
        [
            "stream_start",
            "tool_input_start",
            "tool_input_delta",
            "tool_input_delta",
            "tool_call",
            "tool_result",
            "stream_start",
            "text_start",
            "text_delta",
            "text_end",
            "stream_end",
        ]
    );
    assert_eq!(response.text, "It is sunny.");
    assert_eq!(response.usage.input_tokens, 15);
    assert_eq!(response.steps.len(), 2);
    let result = response
        .events
        .iter()
        .find_map(|event| match &event.kind {
            StreamEventKind::ToolResult { tool_result, .. } => Some(tool_result.result.clone()),
            _ => None,
        })
        .expect("a tool result");
    assert_eq!(result, json!("Sunny in Baku"));
    Ok(())
}

#[laravel::test(app = create)]
async fn a_provider_error_event_fails_the_stream(_app: Application) -> laravel::Result<()> {
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::response().body(sse(&[
            json!({ "type": "error", "error": { "code": "server_error", "message": "Boom" } }),
        ])),
    );
    let mut stream = SalesCoach.stream("Hi")?;
    let first = stream.next().await.expect("an event")?;
    assert_eq!(first.to_json()["type"], "server_error");
    assert_eq!(first.to_json()["message"], "Boom");
    let error = stream.next().await.expect("the failure").unwrap_err();
    assert!(error.to_string().contains("Boom"), "{error}");
    Ok(())
}

#[laravel::test(app = create)]
async fn structured_agents_cannot_stream(_app: Application) {
    let error = Scorer.stream("Hi").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Streaming structured output is not currently supported.")
    );
}

#[laravel::test(app = create)]
async fn the_fake_streams_its_answer_word_by_word(_app: Application) -> laravel::Result<()> {
    let _fake = SalesCoach::fake(["Close the deal now"]);
    let response = SalesCoach.stream("Hi")?.collect().await?;
    let deltas: Vec<String> = response
        .events
        .iter()
        .filter_map(|event| match &event.kind {
            StreamEventKind::TextDelta { delta, .. } => Some(delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, ["Close", " the", " deal", " now"]);
    assert_eq!(response.text, "Close the deal now");
    Ok(())
}

#[laravel::test(app = create)]
async fn a_route_returns_server_sent_events(app: Application) {
    let _fake = SalesCoach::fake(["Hi there"]);
    let response = app.get("/chat").await;
    response.assert_ok().assert_header("content-type", "text/event-stream");
    let body = response.text();
    assert!(body.contains("\"type\":\"text_delta\""), "{body}");
    assert!(body.contains("data: [DONE]"), "{body}");
}

#[laravel::test(app = create)]
async fn the_vercel_protocol_maps_the_events(app: Application) {
    let _fake = SalesCoach::fake(["Hi there"]);
    let response = app.get("/vercel").await;
    response
        .assert_ok()
        .assert_header("x-vercel-ai-ui-message-stream", "v1");
    let body = response.text();
    for part in [
        "\"type\":\"start\"",
        "\"type\":\"start-step\"",
        "\"type\":\"text-delta\"",
        "\"type\":\"finish-step\"",
        "\"finishReason\":\"stop\"",
        "data: [DONE]",
    ] {
        assert!(body.contains(part), "{part} in {body}");
    }
}

#[laravel::test(app = create)]
async fn anthropic_streams_text_thinking_and_tool_calls(_app: Application) -> laravel::Result<()> {
    let tool_step = sse(&[
        json!({ "type": "message_start", "message": { "model": "claude-test", "usage": { "input_tokens": 7, "output_tokens": 1 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "thinking", "thinking": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "thinking_delta", "thinking": "Need weather." } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "signature_delta", "signature": "sig" } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "tool_use", "id": "toolu_1", "name": "Weather", "input": {} } }),
        json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "input_json_delta", "partial_json": "{\"city\":\"Baku\"}" } }),
        json!({ "type": "content_block_stop", "index": 1 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "tool_use" }, "usage": { "output_tokens": 9 } }),
        json!({ "type": "message_stop" }),
    ]);
    let text_step = sse(&[
        json!({ "type": "message_start", "message": { "model": "claude-test", "usage": { "input_tokens": 3, "output_tokens": 1 } } }),
        json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "Sunny." } }),
        json!({ "type": "content_block_stop", "index": 0 }),
        json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 2 } }),
    ]);
    let http = client::fake().with(
        "api.anthropic.com/v1/messages",
        client::sequence()
            .push(client::response().body(tool_step))
            .push(client::response().body(text_step)),
    );

    let response = Assistant
        .prompt("Weather?")
        .provider("anthropic")
        .stream()?
        .collect()
        .await?;
    let types: Vec<String> = response.events.iter().map(|event| event.event_type()).collect();
    assert_eq!(
        types,
        [
            "stream_start",
            "reasoning_start",
            "reasoning_delta",
            "reasoning_end",
            "tool_input_start",
            "tool_input_delta",
            "tool_call",
            "tool_result",
            "stream_start",
            "text_start",
            "text_delta",
            "text_end",
            "stream_end",
        ]
    );
    assert_eq!(response.text, "Sunny.");
    assert_eq!(response.reasoning, "Need weather.");
    assert_eq!(response.usage.input_tokens, 10);
    assert_eq!(response.usage.output_tokens, 11);
    // The thinking block and its signature are replayed to the next step.
    http.assert_sent(|request| {
        let data = request.data();
        data["stream"] == json!(true)
            && data["messages"][1]["content"][0]
                == json!({ "type": "thinking", "thinking": "Need weather.", "signature": "sig" })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn gemini_streams_through_the_interactions_api(_app: Application) -> laravel::Result<()> {
    let tool_step = sse(&[
        json!({ "event_type": "interaction.start", "interaction": { "model": "gemini-test" } }),
        json!({ "event_type": "step.start", "index": 0, "step": { "type": "function_call", "id": "call_1", "name": "Weather" } }),
        json!({ "event_type": "step.delta", "index": 0, "delta": { "type": "arguments_delta", "arguments": "{\"city\":\"Baku\"}" } }),
        json!({ "event_type": "step.stop", "index": 0 }),
        json!({ "event_type": "interaction.completed", "interaction": { "status": "completed", "usage": { "total_input_tokens": 4, "total_output_tokens": 2 } } }),
    ]);
    let text_step = sse(&[
        json!({ "event_type": "interaction.start", "interaction": { "model": "gemini-test" } }),
        json!({ "event_type": "step.delta", "index": 0, "delta": { "type": "thought_summary", "content": { "text": "Thinking" } } }),
        json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "text", "text": "Sunny" } }),
        json!({ "event_type": "step.delta", "index": 1, "delta": { "type": "text", "text": " today." } }),
        json!({ "event_type": "interaction.completed", "interaction": { "status": "completed", "usage": { "total_input_tokens": 3, "total_output_tokens": 2 } } }),
    ]);
    let http = client::fake().with(
        "generativelanguage.googleapis.com/v1beta/interactions*",
        client::sequence()
            .push(client::response().body(tool_step))
            .push(client::response().body(text_step)),
    );

    let response = Assistant
        .prompt("Weather?")
        .provider("gemini")
        .stream()?
        .collect()
        .await?;
    let types: Vec<String> = response.events.iter().map(|event| event.event_type()).collect();
    assert_eq!(
        types,
        [
            "stream_start",
            "tool_input_start",
            "tool_input_delta",
            "tool_call",
            "tool_result",
            "stream_start",
            "reasoning_start",
            "reasoning_delta",
            "reasoning_end",
            "text_start",
            "text_delta",
            "text_delta",
            "text_end",
            "stream_end",
        ]
    );
    assert_eq!(response.text, "Sunny today.");
    assert_eq!(response.reasoning, "Thinking");
    http.assert_sent(|request| {
        request.url().contains("interactions?alt=sse") && request.data()["stream"] == json!(true)
    });
    Ok(())
}
