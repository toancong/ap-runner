//! Vercel AI SDK chats: UI messages to history and back, approvals answered in the UI, ad-hoc
//! history and runtime tools.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::messages::Message;
use laravel_ai::vercel::Vercel;
use laravel_ai::{Agent, AgentInput, AiServiceProvider, Request, Tool, Tools};
use serde_json::json;

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn ui_messages() -> serde_json::Value {
    json!({ "messages": [
        { "id": "u1", "role": "user", "parts": [{ "type": "text", "text": "Weather in Baku?" }, { "type": "file", "mediaType": "image/png", "url": "data:image/png;base64,iVBORw0KGgo=", "filename": "map.png" }] },
        { "id": "a1", "role": "assistant", "parts": [
            { "type": "text", "text": "Let me check." },
            { "type": "tool-Weather", "toolCallId": "call_1", "state": "output-available", "input": { "city": "Baku" }, "output": "Sunny" },
        ] },
        { "id": "s1", "role": "system", "parts": [] },
        { "id": "u2", "role": "user", "parts": [{ "type": "text", "text": "And tomorrow?" }] },
    ] })
}

#[test]
fn ui_messages_become_history_and_a_user_message() {
    let chat = Vercel::chat(&ui_messages());

    let Some(Message::User { content, .. }) = chat.message() else {
        panic!("a user message")
    };
    assert_eq!(content, "And tomorrow?");
    assert!(chat.decisions().is_none());
    let history = chat.history();
    assert_eq!(history.len(), 3);
    let Message::User { attachments, .. } = &history[0] else {
        panic!("the user's message")
    };
    assert_eq!(attachments[0].name.as_deref(), Some("map.png"));
    let Message::Assistant {
        content, tool_calls, ..
    } = &history[1]
    else {
        panic!("the assistant's message")
    };
    assert_eq!(content, "Let me check.");
    assert_eq!(tool_calls[0].name, "Weather");
    let Message::ToolResult { tool_results } = &history[2] else {
        panic!("the tool results")
    };
    assert_eq!(tool_results[0].result, "Sunny");
}

#[test]
fn approvals_answered_in_the_ui_are_decisions() {
    let chat = Vercel::chat(&json!({ "messages": [
        { "id": "u1", "role": "user", "parts": [{ "type": "text", "text": "Refund me" }] },
        { "id": "a1", "role": "assistant", "parts": [
            { "type": "tool-Refund", "toolCallId": "call_1", "state": "approval-responded", "input": {}, "approval": { "id": "call_1", "approved": true } },
            { "type": "tool-Refund", "toolCallId": "call_2", "state": "output-available", "input": {}, "approval": { "approved": false } },
        ] },
    ] }));

    assert!(chat.message().is_none());
    assert_eq!(chat.message_id().as_deref(), Some("a1"));
    let decisions = chat.decisions().expect("decisions");
    assert!(matches!(
        decisions.get("call_1"),
        Some(laravel_ai::approvals::Decision::Approve)
    ));
    assert!(decisions.get("call_2").is_none());
}

#[test]
fn messages_become_ui_messages_with_their_results() {
    let mut weather = laravel_ai::data::ToolCall::new("call_1", "Weather", serde_json::Map::new());
    weather.result_id = Some("call_1".into());
    let messages = vec![
        Message::user("Weather?"),
        Message::Assistant {
            content: String::new(),
            tool_calls: vec![weather],
            replay_blocks: Vec::new(),
            replay_blocks_provider: None,
        },
        Message::ToolResult {
            tool_results: vec![laravel_ai::data::ToolResult {
                id: "call_1".into(),
                name: "Weather".into(),
                arguments: serde_json::Map::new(),
                result: json!("Sunny"),
                result_id: None,
                denied: false,
                failed: false,
            }],
        },
    ];

    let ui = Vercel::to_ui_messages(messages);

    assert_eq!(ui.len(), 2);
    assert_eq!(ui[0]["parts"], json!([{ "type": "text", "text": "Weather?" }]));
    assert_eq!(ui[1]["parts"][0]["type"], "tool-Weather");
    assert_eq!(ui[1]["parts"][0]["state"], "output-available");
    assert_eq!(ui[1]["parts"][0]["output"], "Sunny");
}

struct Assistant;

impl Agent for Assistant {
    fn instructions(&self) -> String {
        "Help.".into()
    }
}

struct Clock;

impl Tool for Clock {
    fn description(&self) -> String {
        "Tells the time.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Ok("Noon".into())
    }
}

fn reply(text: &str) -> serde_json::Value {
    json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }], "usage": {} })
}

#[laravel::test(app = create)]
async fn a_chat_prompts_with_its_history_and_runtime_tools(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.openai.com/v1/responses", reply("Rainy."));
    let chat = Vercel::chat(&ui_messages());

    let response = Assistant
        .prompt_input(&chat)?
        .with_messages(chat.history())
        .with_tools(|mut tools: Tools| {
            tools.add(Clock);
            tools
        })
        .await?;

    assert_eq!(response.text, "Rainy.");
    http.assert_sent(|request| {
        let data = request.data();
        let input = data["input"].as_array().cloned().unwrap_or_default();
        input
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["output"] == "Sunny")
            && input
                .last()
                .is_some_and(|item| item.to_string().contains("And tomorrow?"))
            && data["tools"][0]["name"] == "Clock"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn input_without_a_message_or_decisions_is_refused(_app: Application) {
    let chat = Vercel::chat(&json!({ "messages": [] }));

    let error = Assistant.prompt_input(&chat).err().unwrap();

    assert_eq!(
        error.to_string(),
        "The agent input contains no user message or approval decisions."
    );
}

#[laravel::test(app = create)]
async fn a_conversational_agent_refuses_ad_hoc_history(_app: Application) {
    #[derive(Default)]
    struct Remembering {
        conversation: laravel_ai::ConversationState,
    }

    impl Agent for Remembering {
        fn instructions(&self) -> String {
            "Remember.".into()
        }

        fn conversation(&self) -> Option<&laravel_ai::ConversationState> {
            Some(&self.conversation)
        }
    }

    let error = Remembering::default()
        .prompt("Hi")
        .with_messages([Message::user("Earlier")])
        .await
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        "Ad-hoc message history may not be combined with a conversational agent."
    );
}
