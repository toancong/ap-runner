//! Queued prompts and broadcast streams.

use laravel::broadcast::Channel;
use laravel::testing::prelude::*;
use laravel_ai::broadcasting::BroadcastStreamEvent;
use laravel_ai::{Agent, AiServiceProvider};
use serde::{Deserialize, Serialize};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[derive(Serialize, Deserialize)]
struct SalesCoach {
    tone: String,
}

impl Agent for SalesCoach {
    fn instructions(&self) -> String {
        format!("You are a {} sales coach.", self.tone)
    }

    fn without_broadcasting(&self) -> Vec<&'static str> {
        vec!["StreamEnd"]
    }

    laravel_ai::queue_payload!();
}

laravel_ai::queueable!(SalesCoach);

struct NotQueueable;

impl Agent for NotQueueable {
    fn instructions(&self) -> String {
        "Hi".into()
    }
}

#[laravel::test(app = create)]
async fn prompts_are_queued_and_run_on_the_worker(_app: Application) -> laravel::Result<()> {
    let fake = SalesCoach::fake(["Close it."]);
    let agent = SalesCoach {
        tone: "friendly".into(),
    };

    agent.prompt("Analyze this").queue().await?;

    fake.assert_queued_with("Analyze");
    // The test queue runs jobs right away: the worker prompted the deserialized agent.
    fake.assert_prompted_with("Analyze");
    Ok(())
}

#[laravel::test(app = create)]
async fn agents_must_be_declared_queueable(_app: Application) {
    let error = NotQueueable.prompt("Hi").queue().await.unwrap_err();
    assert!(error.to_string().contains("isn't queueable"), "{error}");
}

#[laravel::test(app = create)]
async fn streams_are_broadcast_event_by_event(_app: Application) -> laravel::Result<()> {
    let events = laravel::event::fake().only::<BroadcastStreamEvent>();
    let _fake = SalesCoach::fake(["Close the deal"]);

    let response = SalesCoach { tone: "calm".into() }
        .prompt("Hi")
        .broadcast(vec![Channel::private("coach.1")?])
        .await?;

    assert_eq!(response.text, "Close the deal");
    use laravel::broadcast::Broadcast;
    events.assert_dispatched_where::<BroadcastStreamEvent>(|event| event.broadcast_as() == "text_delta");
    events.assert_dispatched_where::<BroadcastStreamEvent>(|event| event.broadcast_as() == "stream_start");
    // `StreamEnd` is excluded by `without_broadcasting`.
    events.assert_not_dispatched_where::<BroadcastStreamEvent>(|event| event.broadcast_as() == "stream_end");
    Ok(())
}
