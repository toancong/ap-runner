//! Middleware around each step of an agent: changing the step, answering it, and stopping.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::middleware::{Next, PendingStep, StepMiddleware, StepResponse, StepResult, Stop};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Request, Tool, Tools};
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

fn openai_text(text: &str) -> serde_json::Value {
    json!({
        "status": "completed",
        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
        "usage": { "input_tokens": 5, "output_tokens": 2 },
    })
}

fn openai_call() -> serde_json::Value {
    json!({
        "status": "completed",
        "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Weather", "arguments": "{\"city\":\"Baku\"}" }],
        "usage": { "input_tokens": 5, "output_tokens": 3 },
    })
}

struct Weather;

impl Tool for Weather {
    fn description(&self) -> String {
        "Gets the weather.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Ok("Sunny".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("city".into(), schema.string().required())]
    }
}

/// Switches the model and drops the tools after the first step.
struct Cheaper;

impl StepMiddleware for Cheaper {
    fn handle<'a>(&'a self, step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>> {
        let step = if step.is_first_step() {
            step
        } else {
            step.with_model("gpt-6-luna").without_tools(&["Weather"])
        };
        next.run(step)
    }
}

/// Answers the first step itself.
struct Canned;

impl StepMiddleware for Canned {
    fn handle<'a>(&'a self, step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>> {
        if step.is_first_step() {
            return Box::pin(async {
                Ok(StepResponse {
                    text: "From the middleware.".into(),
                    ..StepResponse::default()
                }
                .into())
            });
        }
        next.run(step)
    }
}

struct Assistant(Vec<Arc<dyn StepMiddleware>>);

impl Agent for Assistant {
    fn instructions(&self) -> String {
        "Help.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }

    fn middleware(&self) -> Vec<Arc<dyn StepMiddleware>> {
        self.0.clone()
    }
}

#[laravel::test(app = create)]
async fn middleware_changes_later_steps(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_call())
            .push(openai_text("Sunny in Baku.")),
    );

    let response = Assistant(vec![Arc::new(Cheaper)]).prompt("Weather?").await?;

    assert_eq!(response.text, "Sunny in Baku.");
    http.assert_sent(|request| {
        request.data()["model"] == "gpt-6-luna"
            && request
                .data()
                .get("tools")
                .is_none_or(|tools| tools.as_array().is_some_and(Vec::is_empty))
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn middleware_can_answer_a_step(_app: Application) -> laravel::Result<()> {
    let http = client::fake();

    let response = Assistant(vec![Arc::new(Canned)]).prompt("Hi").await?;

    assert_eq!(response.text, "From the middleware.");
    http.assert_nothing_sent();
    Ok(())
}

#[laravel::test(app = create)]
async fn stop_ends_the_run_before_a_step(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence().push(openai_call()).push(openai_text("never")),
    );

    let response = Assistant(vec![Arc::new(Stop::when(|step: &PendingStep| step.number >= 1))])
        .prompt("Weather?")
        .await?;

    assert_eq!(response.steps.len(), 1);
    http.assert_sent_count(1);

    let stopped = Assistant(vec![Arc::new(Stop::unless(false))]).prompt("Hi").await?;
    assert!(stopped.steps.is_empty());
    Ok(())
}
