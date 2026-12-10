//! The agent loop: tool choice per provider, continuation tokens between steps and step events.

use futures_util::StreamExt;
use laravel::event;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{StartingStep, StepCompleted, StepFailed};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Request, Tool, ToolChoice, Tools};
use serde_json::json;

fn create() -> Application {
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
        .create()
}

struct Weather;

impl Tool for Weather {
    fn description(&self) -> String {
        "Gets the weather in a city.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Ok("Sunny".into())
    }

    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("city".into(), schema.string().required())]
    }
}

struct Forecaster {
    choice: Option<ToolChoice>,
    thinking: bool,
}

impl Forecaster {
    fn choosing(choice: ToolChoice) -> Self {
        Self {
            choice: Some(choice),
            thinking: false,
        }
    }
}

impl Agent for Forecaster {
    fn instructions(&self) -> String {
        "Forecast.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }

    fn tool_choice(&self) -> Option<ToolChoice> {
        self.choice.clone()
    }

    fn provider_options(&self, driver: &str) -> serde_json::Map<String, serde_json::Value> {
        let mut options = serde_json::Map::new();
        if self.thinking && driver == "anthropic" {
            options.insert("thinking".into(), json!({ "type": "enabled", "budget_tokens": 1024 }));
        }
        options
    }
}

fn openai_call(id: &str) -> serde_json::Value {
    json!({
        "id": id,
        "status": "completed",
        "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Weather", "arguments": "{\"city\":\"Baku\"}" }],
        "usage": { "input_tokens": 5, "output_tokens": 3 },
    })
}

fn openai_text(id: &str, text: &str) -> serde_json::Value {
    json!({
        "id": id,
        "status": "completed",
        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
        "usage": { "input_tokens": 5, "output_tokens": 3 },
    })
}

#[test]
fn tool_choices_are_validated() {
    assert!(ToolChoice::new("tool", None).is_err());
    assert!(ToolChoice::new("auto", Some("Weather")).is_err());
    assert!(ToolChoice::new("sometimes", None).is_err());
    assert_eq!(
        ToolChoice::new("tool", Some("Weather")).unwrap(),
        ToolChoice::tool("Weather")
    );
    assert_eq!("required".parse::<ToolChoice>().unwrap(), ToolChoice::required());
    assert!(ToolChoice::tool("Weather").forces_a_call());
    assert!(!ToolChoice::auto().forces_a_call());
}

#[laravel::test(app = create)]
async fn openai_forces_the_tool_on_the_first_step_only(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_call("resp_1"))
            .push(openai_text("resp_2", "Sunny in Baku.")),
    );

    let response = Forecaster::choosing(ToolChoice::tool("Weather"))
        .prompt("Weather?")
        .await?;

    assert_eq!(response.text, "Sunny in Baku.");
    let sent = http.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        sent[0].data()["tool_choice"],
        json!({ "type": "function", "name": "Weather" })
    );
    assert_eq!(sent[1].data()["tool_choice"], "auto");
    Ok(())
}

#[laravel::test(app = create)]
async fn openai_continues_from_the_previous_response(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_call("resp_1"))
            .push(openai_text("resp_2", "Sunny in Baku.")),
    );

    Forecaster {
        choice: None,
        thinking: false,
    }
    .prompt("Weather?")
    .await?;

    let sent = http.sent();
    assert!(sent[0].data().get("previous_response_id").is_none());
    assert_eq!(sent[1].data()["previous_response_id"], "resp_1");
    assert_eq!(
        sent[1].data()["input"],
        json!([{ "type": "function_call_output", "call_id": "call_1", "output": "Sunny" }])
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn anthropic_maps_tool_choices(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.anthropic.com/v1/messages",
        json!({ "content": [{ "type": "text", "text": "Ok." }], "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 } }),
    );

    Forecaster::choosing(ToolChoice::required())
        .prompt("Weather?")
        .provider("anthropic")
        .await?;
    Forecaster::choosing(ToolChoice::tool("Weather"))
        .prompt("Weather?")
        .provider("anthropic")
        .await?;
    Forecaster::choosing(ToolChoice::none())
        .prompt("Weather?")
        .provider("anthropic")
        .await?;

    let sent = http.sent();
    assert_eq!(sent[0].data()["tool_choice"], json!({ "type": "any" }));
    assert_eq!(
        sent[1].data()["tool_choice"],
        json!({ "type": "tool", "name": "Weather" })
    );
    assert_eq!(sent[2].data()["tool_choice"], json!({ "type": "none" }));
    Ok(())
}

#[laravel::test(app = create)]
async fn anthropic_refuses_to_force_a_tool_while_thinking(_app: Application) {
    let http = client::fake().with("api.anthropic.com/v1/messages", json!({}));

    let error = Forecaster {
        choice: Some(ToolChoice::required()),
        thinking: true,
    }
    .prompt("Weather?")
    .provider("anthropic")
    .await
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("cannot force tool use while extended thinking"),
        "{error}"
    );
    assert!(http.sent().is_empty());
}

#[laravel::test(app = create)]
async fn gemini_maps_tool_choices(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "generativelanguage.googleapis.com/v1beta/interactions",
        json!({ "id": "int_1", "status": "completed", "outputs": [{ "type": "text", "text": "Ok." }], "usage": {} }),
    );

    Forecaster::choosing(ToolChoice::tool("Weather"))
        .prompt("Weather?")
        .provider("gemini")
        .await?;

    http.assert_sent(|request| {
        request.data()["generation_config"]["tool_choice"]
            == json!({ "allowed_tools": { "mode": "any", "tools": ["Weather"] } })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn each_step_dispatches_its_events(_app: Application) -> laravel::Result<()> {
    let events = event::fake();
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_call("resp_1"))
            .push(openai_text("resp_2", "Sunny in Baku.")),
    );

    Forecaster {
        choice: None,
        thinking: false,
    }
    .prompt("Weather?")
    .await?;

    events.assert_dispatched_times::<StartingStep>(2);
    events.assert_dispatched_where::<StartingStep>(|event| event.step_number == 0 && event.provider == "openai");
    events.assert_dispatched_where::<StepCompleted>(|event| {
        event.step_number == 1 && event.response.text == "Sunny in Baku."
    });
    events.assert_not_dispatched::<StepFailed>();
    Ok(())
}

#[laravel::test(app = create)]
async fn a_failing_step_dispatches_step_failed(_app: Application) {
    let events = event::fake();
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::response()
            .status(500)
            .json(json!({ "error": { "message": "Boom" } })),
    );

    let _ = Forecaster {
        choice: None,
        thinking: false,
    }
    .prompt("Weather?")
    .await
    .unwrap_err();

    events.assert_dispatched_where::<StepFailed>(|event| event.step_number == 0 && event.usage.is_none());
}

#[laravel::test(app = create)]
async fn streamed_steps_dispatch_their_events(_app: Application) -> laravel::Result<()> {
    let events = event::fake();
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::response().header("content-type", "text/event-stream").body(concat!(
            "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_9\"}}\n\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_9\",\"status\":\"completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        )),
    );

    let mut stream = Forecaster {
        choice: None,
        thinking: false,
    }
    .stream("Hi")?;
    while let Some(event) = stream.next().await {
        event?;
    }

    events.assert_dispatched_times::<StartingStep>(1);
    events.assert_dispatched_times::<StepCompleted>(1);
    Ok(())
}

struct Broken;

impl Tool for Broken {
    fn description(&self) -> String {
        "Always fails.".into()
    }

    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        Err(laravel::Error::msg("Disk full"))
    }
}

struct Careful {
    repair: bool,
    max_steps: Option<u32>,
}

impl Agent for Careful {
    fn instructions(&self) -> String {
        "Careful.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
        tools.add(Broken);
    }

    fn repair_tool_calls(&self) -> bool {
        self.repair
    }

    fn max_steps(&self) -> Option<u32> {
        self.max_steps
    }
}

fn openai_calls(name: &str) -> serde_json::Value {
    json!({
        "status": "completed",
        "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": name, "arguments": "{}" }],
        "usage": {},
    })
}

#[laravel::test(app = create)]
async fn an_unknown_tool_ends_the_run(_app: Application) {
    let _http = client::fake().with("api.openai.com/v1/responses", openai_calls("Nope"));

    let error = Careful {
        repair: false,
        max_steps: None,
    }
    .prompt("Go")
    .await
    .unwrap_err();

    assert_eq!(error.to_string(), "Model tried to call unavailable tool 'Nope'.");
}

#[laravel::test(app = create)]
async fn repaired_tool_calls_tell_the_model_what_exists(_app: Application) -> laravel::Result<()> {
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_calls("Nope"))
            .push(openai_text("resp_2", "Done.")),
    );

    let response = Careful {
        repair: true,
        max_steps: None,
    }
    .prompt("Go")
    .await?;

    let result = &response.steps[0].tool_results[0];
    assert!(result.failed);
    assert_eq!(
        result.result,
        "Tool 'Nope' does not exist. Available tools: Weather, Broken."
    );
    assert_eq!(response.text, "Done.");
    Ok(())
}

#[laravel::test(app = create)]
async fn calls_on_the_last_step_are_not_run(_app: Application) -> laravel::Result<()> {
    let events = event::fake();
    let _http = client::fake().with("api.openai.com/v1/responses", openai_calls("Weather"));

    let response = Careful {
        repair: false,
        max_steps: Some(1),
    }
    .prompt("Go")
    .await?;

    assert_eq!(response.steps.len(), 1);
    let result = &response.steps[0].tool_results[0];
    assert!(result.failed);
    assert_eq!(
        result.result,
        "The agent reached its maximum number of steps without running this tool call."
    );
    events.assert_not_dispatched::<laravel_ai::events::InvokingTool>();
    Ok(())
}

#[laravel::test(app = create)]
async fn a_failing_tool_is_reported_to_the_model(_app: Application) -> laravel::Result<()> {
    let events = event::fake();
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_calls("Broken"))
            .push(openai_text("resp_2", "Sorry.")),
    );

    let response = Careful {
        repair: false,
        max_steps: None,
    }
    .prompt("Go")
    .await?;

    let result = &response.steps[0].tool_results[0];
    assert!(result.failed);
    assert_eq!(result.result, "The tool call failed: Disk full");
    events.assert_dispatched_where::<laravel_ai::events::ToolFailed>(|event| {
        event.tool == "Broken" && event.error == "Disk full"
    });
    events.assert_not_dispatched::<laravel_ai::events::ToolInvoked>();
    Ok(())
}

struct Cached {
    instructions: Option<laravel_ai::CacheInstructions>,
    tools: Option<laravel_ai::CacheToolDefinitions>,
}

impl Agent for Cached {
    fn instructions(&self) -> String {
        "Long instructions.".into()
    }

    fn tools(&self, tools: &mut Tools) {
        tools.add(Weather);
    }

    fn cache_instructions(&self) -> Option<laravel_ai::CacheInstructions> {
        self.instructions.clone()
    }

    fn cache_tool_definitions(&self) -> Option<laravel_ai::CacheToolDefinitions> {
        self.tools.clone()
    }
}

#[laravel::test(app = create)]
async fn anthropic_marks_cache_breakpoints(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.anthropic.com/v1/messages",
        json!({ "content": [{ "type": "text", "text": "Ok." }], "stop_reason": "end_turn", "usage": { "input_tokens": 1, "output_tokens": 1 } }),
    );

    Cached {
        instructions: Some(laravel_ai::CacheInstructions::ttl("1h")),
        tools: Some(laravel_ai::CacheToolDefinitions::ttl("1h")),
    }
    .prompt("Hi")
    .provider("anthropic")
    .await?;

    let data = http.sent()[0].data();
    assert_eq!(
        data["system"],
        json!([{ "type": "text", "text": "Long instructions.", "cache_control": { "type": "ephemeral", "ttl": "1h" } }])
    );
    assert_eq!(
        data["tools"][0]["cache_control"],
        json!({ "type": "ephemeral", "ttl": "1h" })
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn a_one_hour_instructions_cache_needs_a_one_hour_tools_cache(_app: Application) {
    let http = client::fake().with("api.anthropic.com/v1/messages", json!({}));

    let error = Cached {
        instructions: Some(laravel_ai::CacheInstructions::ttl("1h")),
        tools: Some(laravel_ai::CacheToolDefinitions::new()),
    }
    .prompt("Hi")
    .provider("anthropic")
    .await
    .unwrap_err();

    assert_eq!(
        error.to_string(),
        "A one-hour instructions cache requires the tool definitions cache to also use a one-hour TTL."
    );
    assert!(http.sent().is_empty());
}

#[laravel::test(app = create)]
async fn anonymous_agents_return_structured_output(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "{\"score\":7}" }] }], "usage": {} }),
    );

    let response = laravel_ai::agent("Score it.")
        .schema(|schema| vec![("score".into(), schema.integer().required())])
        .prompt("Go")
        .await?;

    assert_eq!(response.structured.unwrap()["score"], 7);
    http.assert_sent(|request| request.data()["text"]["format"]["type"] == "json_schema");
    Ok(())
}

#[laravel::test(app = create)]
async fn agents_prompted_inside_a_tool_know_their_parent(_app: Application) -> laravel::Result<()> {
    struct Delegate;

    impl Tool for Delegate {
        fn description(&self) -> String {
            "Asks another agent.".into()
        }

        async fn handle(&self, _request: Request) -> laravel::Result<String> {
            Ok(laravel_ai::agent("Inner.").prompt("Inner?").await?.text)
        }
    }

    struct Outer;

    impl Agent for Outer {
        fn instructions(&self) -> String {
            "Outer.".into()
        }

        fn tools(&self, tools: &mut Tools) {
            tools.add(Delegate);
        }
    }

    let events = event::fake();
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(openai_calls("Delegate"))
            .push(openai_text("resp_2", "Inner answer."))
            .push(openai_text("resp_3", "Done.")),
    );

    Outer.prompt("Go").await?;

    events.assert_dispatched_where::<laravel_ai::events::PromptingAgent>(|event| {
        event.prompt.parent_invocation_id.is_none() && event.prompt.agent.ends_with("Outer")
    });
    events.assert_dispatched_where::<laravel_ai::events::PromptingAgent>(|event| {
        event.prompt.parent_invocation_id.is_some() && event.prompt.parent_tool_invocation_id.is_some()
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn a_failed_prompt_dispatches_agent_failed(_app: Application) {
    let events = event::fake();
    let _http = client::fake().with(
        "api.openai.com/v1/responses",
        client::response()
            .status(400)
            .json(json!({ "error": { "message": "Bad." } })),
    );

    let _ = Forecaster {
        choice: None,
        thinking: false,
    }
    .prompt("Go")
    .await
    .unwrap_err();

    events.assert_dispatched::<laravel_ai::events::AgentFailed>();
}
