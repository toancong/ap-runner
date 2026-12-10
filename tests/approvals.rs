//! Tool approvals: pausing for the user's decisions and resuming.

use laravel::db::{self, col};
use laravel::http::client;
use laravel::model::{create, model};
use laravel::testing::prelude::*;
use laravel::time::Timestamp;
use laravel_ai::approvals::{Decision, Decisions, ToolApprovals};
use laravel_ai::conversations::ConversationTitleAgent;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, ConversationState, RemembersConversations, Request, Tool, Tools};
use serde_json::json;

laravel::db::migrations!(fn migrations = "tests/database/migrations");

#[model]
pub struct User {
    pub id: i64,
    pub name: String,
    pub created_at: Option<Timestamp>,
    pub updated_at: Option<Timestamp>,
}

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("DATABASE_URL", "sqlite::memory:"), ("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .with_migrations(migrations())
        .refresh_database()
        .create()
}

struct Refund;

impl Tool for Refund {
    fn description(&self) -> String {
        "Refunds an order.".into()
    }

    async fn handle(&self, request: Request) -> laravel::Result<String> {
        Ok(format!(
            "Refunded {}",
            request.get("amount").cloned().unwrap_or_default()
        ))
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("amount".into(), schema.integer().required())]
    }
}

#[derive(Default)]
struct Support {
    conversation: ConversationState,
}

impl Agent for Support {
    fn instructions(&self) -> String {
        "You handle refunds.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Refund.require_approval(Some("Refunds cost money")));
    }

    fn conversation(&self) -> Option<&ConversationState> {
        Some(&self.conversation)
    }
}

fn refund_call(amount: i64) -> serde_json::Value {
    json!({
        "status": "completed",
        "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Refund", "arguments": format!("{{\"amount\":{amount}}}") }],
        "usage": { "input_tokens": 5, "output_tokens": 3 },
    })
}

fn text(text: &str) -> serde_json::Value {
    json!({
        "status": "completed",
        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
        "usage": { "input_tokens": 4, "output_tokens": 2 },
    })
}

async fn user() -> laravel::Result<User> {
    create!(User { name: "Taylor" }).await
}

#[laravel::test(app = create)]
async fn a_call_needing_approval_pauses_the_run_and_resumes_when_approved(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let _titles = ConversationTitleAgent::fake(["Refund"]);
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(refund_call(20))
            .push(text("Your refund is on its way.")),
    );
    let user = user().await?;

    let paused = Support::default().for_user(&user).prompt("Refund my order").await?;
    assert!(paused.has_pending_approvals());
    assert_eq!(paused.pending_approvals[0].tool, "Refund");
    assert_eq!(
        paused.pending_approvals[0].reason.as_deref(),
        Some("Refunds cost money")
    );
    assert!(paused.tool_results().is_empty(), "the tool didn't run");
    let conversation_id = paused.conversation_id.clone().expect("a conversation");
    let status: Option<String> = db::table("agent_conversation_messages")
        .filter(col("role").eq("assistant"))
        .value("status")
        .await?;
    assert_eq!(status.as_deref(), Some("paused"));

    let resumed = Support::default()
        .continue_conversation(&conversation_id, &user)
        .resume(Decisions::approve_all())
        .await?;
    assert_eq!(resumed.text, "Your refund is on its way.");
    assert_eq!(resumed.approval_results[0].result, json!("Refunded 20"));
    http.assert_sent(|request| {
        let input = request.data()["input"].as_array().cloned().unwrap_or_default();
        input
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["output"] == "Refunded 20")
    });
    // The paused row was continued, not a new one added.
    let rows: Vec<(String, String)> = db::table("agent_conversation_messages")
        .filter(col("role").eq("assistant"))
        .select([col("status"), col("content")])
        .get()
        .await?;
    assert_eq!(
        rows,
        [("completed".to_owned(), "Your refund is on its way.".to_owned())]
    );
    events.assert_dispatched_where::<laravel_ai::events::ToolApprovalRequested>(|event| {
        event.pending_approvals[0].tool == "Refund"
            && event.conversation_id.as_deref() == Some(conversation_id.as_str())
    });
    events.assert_dispatched_where::<laravel_ai::events::ToolApprovalResolved>(|event| {
        event.tool_results[0].result == json!("Refunded 20") && event.conversation_user.is_some()
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn a_bare_rejection_ends_the_run_with_the_denial(_app: Application) -> laravel::Result<()> {
    let _titles = ConversationTitleAgent::fake(["Refund"]);
    let http = client::fake().with("api.openai.com/v1/responses", client::sequence().push(refund_call(5)));
    let user = user().await?;
    let paused = Support::default().for_user(&user).prompt("Refund").await?;
    let id = paused.conversation_id.clone().expect("a conversation");

    let resumed = Support::default()
        .continue_conversation(&id, &user)
        .resume(Decisions::from([(
            paused.pending_approvals[0].id.clone(),
            Decision::reject(None),
        )])?)
        .await?;
    assert!(resumed.approval_results[0].denied);
    assert_eq!(
        resumed.approval_results[0].result,
        json!("The user rejected this tool call.")
    );
    http.assert_sent_count(1);
    Ok(())
}

#[laravel::test(app = create)]
async fn decisions_must_match_the_pending_calls(_app: Application) -> laravel::Result<()> {
    let _titles = ConversationTitleAgent::fake(["Refund"]);
    let _http = client::fake().with("api.openai.com/v1/responses", client::sequence().push(refund_call(5)));
    let user = user().await?;
    let paused = Support::default().for_user(&user).prompt("Refund").await?;
    let id = paused.conversation_id.clone().expect("a conversation");

    let error = Support::default()
        .continue_conversation(&id, &user)
        .resume(Decisions::from([("unknown".to_owned(), true)])?)
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Approval decisions do not match the pending tool calls."
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn streams_pause_with_an_approval_request_and_resume(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake();
    let _titles = ConversationTitleAgent::fake(["Refund"]);
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(client::response().body(sse(&[
                json!({ "type": "response.created", "response": { "id": "r1", "model": "gpt-6.2-sol" } }),
                json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Refund" } }),
                json!({ "type": "response.function_call_arguments.done", "item_id": "fc_1", "arguments": "{\"amount\":7}" }),
                json!({ "type": "response.completed", "response": refund_call(7) }),
            ])))
            .push(client::response().body(sse(&[
                json!({ "type": "response.created", "response": { "id": "r2", "model": "gpt-6.2-sol" } }),
                json!({ "type": "response.output_text.delta", "delta": "Done." }),
                json!({ "type": "response.completed", "response": text("Done.") }),
            ]))),
    );
    let user = user().await?;

    let paused = Support::default().for_user(&user).stream("Refund")?;
    let conversation_id = paused.conversation_id().map(str::to_owned).expect("a conversation");
    let paused = paused.collect().await?;
    let request = paused
        .events
        .iter()
        .find(|event| event.event_type() == "tool_approval_request")
        .expect("an approval request");
    assert_eq!(request.to_json()["approvals"][0]["reason"], "Refunds cost money");
    assert!(paused.has_pending_approvals());

    let resumed = Support::default()
        .continue_conversation(&conversation_id, &user)
        .resume(Decisions::approve_all())
        .stream()?
        .collect()
        .await?;
    let types: Vec<String> = resumed.events.iter().map(|event| event.event_type()).collect();
    assert_eq!(types.first().map(String::as_str), Some("tool_result"));
    assert_eq!(resumed.text, "Done.");
    let status: Option<String> = db::table("agent_conversation_messages")
        .filter(col("role").eq("assistant"))
        .value("status")
        .await?;
    assert_eq!(status.as_deref(), Some("completed"));
    events.assert_dispatched_times::<laravel_ai::events::ToolApprovalRequested>(1);
    events.assert_dispatched_where::<laravel_ai::events::ToolApprovalResolved>(|event| event.tool_results.len() == 1);
    Ok(())
}

fn sse(events: &[serde_json::Value]) -> String {
    events.iter().map(|event| format!("data: {event}\n\n")).collect()
}
