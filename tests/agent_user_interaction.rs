//! The Agent User Interaction protocol: AG-UI messages in, resumes, and the run's events out.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::agent_user_interaction::AgentUserInteraction;
use laravel_ai::approvals::Decision;
use laravel_ai::messages::Message;
use laravel_ai::{Agent, AgentInput, AiServiceProvider};
use serde_json::{Value, json};

struct SalesCoach;

impl Agent for SalesCoach {
    fn instructions(&self) -> String {
        "You are a sales coach.".into()
    }
}

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .with_routing(|routing, _| {
            routing.routes(|route| {
                route.get("/ag-ui", async || {
                    let chat = AgentUserInteraction::chat(&json!({
                        "threadId": "thread-1",
                        "runId": "run-1",
                        "messages": [{ "id": "m1", "role": "user", "content": "Hello" }],
                    }));
                    let protocol = chat.protocol();
                    SalesCoach
                        .prompt_input(&chat)?
                        .with_messages(chat.history())
                        .stream()
                        .map(|response| response.using(protocol))
                });
            });
        })
        .create()
}

fn sse(events: &[Value]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}

#[test]
fn messages_become_history_with_tool_results_together() {
    let history = AgentUserInteraction::from_messages(&[
        json!({ "id": "s", "role": "system", "content": "Ignored." }),
        json!({ "id": "u1", "role": "user", "content": [
            { "type": "text", "text": "Compare these" },
            { "type": "image", "source": { "type": "data", "value": "iVBORw0KGgo=", "mimeType": "IMAGE/PNG" }, "metadata": { "filename": "a.png" } },
        ] }),
        json!({ "id": "a1", "role": "assistant", "content": "Checking.", "toolCalls": [
            { "id": "call_1", "type": "function", "function": { "name": "Weather", "arguments": "{\"city\":\"Baku\"}" } },
            { "id": "call_2", "type": "function", "function": { "name": "Weather", "arguments": { "city": "Paris" } } },
        ] }),
        json!({ "id": "fc_1", "role": "tool", "toolCallId": "call_1", "content": "Sunny" }),
        json!({ "id": "fc_2", "role": "tool", "toolCallId": "call_2", "content": "", "error": "Timed out" }),
    ]);

    assert_eq!(history.len(), 3);
    let Message::User { content, attachments } = &history[0] else {
        panic!("the user's message")
    };
    assert_eq!(content, "Compare these");
    assert_eq!(attachments[0].mime.as_deref(), Some("image/png"));
    assert_eq!(attachments[0].name.as_deref(), Some("a.png"));
    let Message::Assistant { tool_calls, .. } = &history[1] else {
        panic!("the assistant's message")
    };
    assert_eq!(tool_calls[0].arguments["city"], "Baku");
    assert_eq!(tool_calls[1].arguments["city"], "Paris");
    let Message::ToolResult { tool_results } = &history[2] else {
        panic!("one tool result message")
    };
    assert_eq!(tool_results.len(), 2);
    assert_eq!(tool_results[0].name, "Weather");
    assert_eq!(tool_results[0].result_id.as_deref(), Some("fc_1"));
    assert_eq!(tool_results[1].result, "Timed out");
}

#[test]
fn a_resume_is_decisions() {
    let chat = AgentUserInteraction::chat(&json!({
        "messages": [{ "role": "user", "content": "Refund me" }],
        "resume": [
            { "interruptId": "call_1", "status": "resolved", "payload": { "approved": true } },
            { "interruptId": "call_2", "status": "cancelled" },
            { "interruptId": "call_3", "status": "resolved", "payload": {} },
            { "status": "resolved" },
        ],
    }));

    assert!(chat.message().is_none(), "a resume carries no new message");
    let decisions = chat.decisions().expect("decisions");
    assert!(matches!(decisions.get("call_1"), Some(Decision::Approve)));
    assert!(matches!(decisions.get("call_2"), Some(Decision::Reject(None))));
    assert!(decisions.get("call_3").is_none());
    assert_eq!(chat.history().len(), 1);
}

#[test]
fn interrupts_describe_the_approval() {
    let mut arguments = serde_json::Map::new();
    arguments.insert("amount".into(), json!(20));

    let interrupt = AgentUserInteraction::interrupt("call_1", Some("Refunds cost money"), Some("Refund"), arguments);

    assert_eq!(
        interrupt,
        json!({
            "id": "call_1",
            "reason": "approval_required",
            "message": "Refunds cost money",
            "toolCallId": "call_1",
            "metadata": { "kind": "approval", "toolName": "Refund", "input": { "amount": 20 } },
            "responseSchema": { "type": "object", "properties": { "approved": { "type": "boolean" } }, "required": ["approved"] },
        })
    );
}

#[test]
fn messages_become_client_state() {
    let state = AgentUserInteraction::to_client_state(vec![Message::user("Hi"), Message::assistant("Hello!")]);

    assert_eq!(state["messages"][0]["role"], "user");
    assert_eq!(state["messages"][0]["content"], "Hi");
    assert_eq!(state["messages"][1]["content"], "Hello!");
    assert_eq!(state["interrupts"], json!([]));
}

#[laravel::test(app = create)]
async fn the_run_streams_as_ag_ui_events(app: Application) {
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::response()
            .header("content-type", "text/event-stream")
            .body(sse(&[
                json!({ "type": "response.created", "response": { "id": "r1", "model": "gpt-6.2-sol" } }),
                json!({ "type": "response.output_text.delta", "delta": "Hi" }),
                json!({ "type": "response.output_text.done" }),
                json!({ "type": "response.completed", "response": {
                "id": "r1", "model": "gpt-6.2-sol", "status": "completed",
                "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Hi" }] }],
                "usage": { "input_tokens": 3, "output_tokens": 1 },
            } }),
            ])),
    );

    let response = app.get("/ag-ui").await;

    response.assert_ok();
    let events: Vec<Value> = response
        .text()
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let types: Vec<&str> = events.iter().map(|event| event["type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        [
            "RUN_STARTED",
            "STEP_STARTED",
            "TEXT_MESSAGE_START",
            "TEXT_MESSAGE_CONTENT",
            "TEXT_MESSAGE_END",
            "STEP_FINISHED",
            "RUN_FINISHED"
        ]
    );
    assert_eq!(
        events[0],
        json!({ "type": "RUN_STARTED", "threadId": "thread-1", "runId": "run-1" })
    );
    assert_eq!(events[3]["delta"], "Hi");
    assert_eq!(events[6]["usage"][0]["totalTokens"], 4);
    assert_eq!(events[6]["usage"][0]["provider"], "openai");
    assert_eq!(events[6]["metadata"]["finishReason"], "stop");
    assert!(
        !response.text().contains("</stream>"),
        "AG-UI ends without a terminator"
    );
}
