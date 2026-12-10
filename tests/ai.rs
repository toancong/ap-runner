//! Agents, tools, structured output, embeddings and fakes, against the providers' APIs faked
//! with the framework's HTTP client fake. No real API calls are made.

use laravel::event;
use laravel::foundation::ApplicationBuilder;
use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::events::{AgentPrompted, InvokingTool, PromptingAgent, ToolInvoked};
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, AiServiceProvider, Embeddings, Request, Tool, Tools, agent};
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
        let city = request
            .get("city")
            .and_then(|city| city.as_str())
            .unwrap_or_default()
            .to_owned();
        Ok(format!("Sunny in {city}"))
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
        "Score the transcript.".into()
    }

    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("score".into(), schema.integer().required())])
    }
}

fn openai_text(text: &str) -> serde_json::Value {
    json!({
        "model": "gpt-6.2-sol",
        "status": "completed",
        "output": [{ "type": "message", "content": [{ "type": "output_text", "text": text }] }],
        "usage": { "input_tokens": 10, "output_tokens": 5, "input_tokens_details": { "cached_tokens": 2 } },
    })
}

#[laravel::test(app = create)]
async fn an_agent_is_prompted_through_openai(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.openai.com/v1/responses", openai_text("Close the deal."));

    let response = SalesCoach.prompt("Analyze this transcript").await?;

    assert_eq!(response.text, "Close the deal.");
    assert_eq!(response.to_string(), "Close the deal.");
    assert_eq!(response.usage.input_tokens, 10);
    assert_eq!(response.usage.cache_read_input_tokens, Some(2));
    assert_eq!(response.meta.provider.as_deref(), Some("openai"));
    http.assert_sent(|request| {
        let data = request.data();
        request.has_header("authorization", "Bearer sk-openai")
            && data["model"] == "gpt-6.2-sol"
            && data["input"][0] == json!({ "role": "system", "content": "You are a sales coach." })
            && data["input"][1]["content"][0]["text"] == "Analyze this transcript"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn tools_are_called_until_the_model_answers(_app: Application) -> laravel::Result<()> {
    let events = event::fake();
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        client::sequence()
            .push(json!({
                "status": "completed",
                "output": [{ "type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "Weather", "arguments": "{\"city\":\"Baku\"}" }],
                "usage": { "input_tokens": 5, "output_tokens": 3 },
            }))
            .push(openai_text("It is sunny in Baku.")),
    );

    let response = Assistant.prompt("Weather in Baku?").await?;

    assert_eq!(response.text, "It is sunny in Baku.");
    assert_eq!(response.steps.len(), 2);
    assert_eq!(response.usage.input_tokens, 15);
    let results = response.tool_results();
    assert_eq!(results[0].result, json!("Sunny in Baku"));
    http.assert_sent(|request| {
        let data = request.data();
        data["tools"][0]["name"] == "Weather" && data["tools"][0]["parameters"]["required"] == json!(["city"])
    });
    http.assert_sent(|request| {
        request.data()["input"].as_array().is_some_and(|input| {
            input.iter().any(|item| {
                item["type"] == "function_call_output"
                    && item["call_id"] == "call_1"
                    && item["output"] == "Sunny in Baku"
            })
        })
    });
    events.assert_dispatched::<PromptingAgent>();
    events.assert_dispatched::<AgentPrompted>();
    events.assert_dispatched_where::<InvokingTool>(|event| event.tool == "Weather");
    events.assert_dispatched_where::<ToolInvoked>(|event| event.result == json!("Sunny in Baku"));
    Ok(())
}

#[laravel::test(app = create)]
async fn structured_agents_return_their_schema(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.openai.com/v1/responses", openai_text("{\"score\": 8}"));

    let response = Scorer.prompt("Transcript...").await?;

    assert_eq!(response["score"], json!(8));
    http.assert_sent(|request| {
        let format = &request.data()["text"]["format"];
        format["type"] == "json_schema" && format["schema"]["properties"]["score"]["type"] == "integer"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn anthropic_uses_the_messages_api(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.anthropic.com/v1/messages",
        json!({
            "model": "claude-sonnet-5-5",
            "stop_reason": "end_turn",
            "content": [{ "type": "text", "text": "Hello from Claude." }],
            "usage": { "input_tokens": 3, "output_tokens": 4, "cache_read_input_tokens": 2 },
        }),
    );

    let response = SalesCoach.prompt("Hi").provider("anthropic").await?;

    assert_eq!(response.text, "Hello from Claude.");
    assert_eq!(response.usage.input_tokens, 5);
    http.assert_sent(|request| {
        let data = request.data();
        request.has_header("x-api-key", "sk-anthropic")
            && request.has_header("anthropic-version", "2023-06-01")
            && data["system"] == "You are a sales coach."
            && data["max_tokens"] == 64_000
            && data["messages"][0] == json!({ "role": "user", "content": [{ "type": "text", "text": "Hi" }] })
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn gemini_uses_the_interactions_api(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "generativelanguage.googleapis.com/v1beta/interactions",
        json!({
            "status": "completed",
            "steps": [{ "type": "model_output", "content": [{ "type": "text", "text": "Hello from Gemini." }] }],
            "usage": { "total_input_tokens": 3, "total_output_tokens": 4, "total_thought_tokens": 1 },
        }),
    );

    let response = SalesCoach.prompt("Hi").provider("gemini").await?;

    assert_eq!(response.text, "Hello from Gemini.");
    assert_eq!(response.usage.output_tokens, 5);
    http.assert_sent(|request| {
        let data = request.data();
        request.has_header("x-goog-api-key", "gemini-key")
            && data["system_instruction"] == "You are a sales coach."
            && data["store"] == false
            && data["input"][0]["type"] == "user_input"
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn provider_errors_are_reported_like_php(_app: Application) {
    let _http = client::fake().with("api.openai.com/*", 401);
    let error = SalesCoach.prompt("Hi").await.unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("Missing or invalid API key for AI provider [openai]."),
        "{error}"
    );
}

#[laravel::test(app = create)]
async fn rate_limits_are_reported_like_php(_app: Application) {
    let _http = client::fake().with("api.openai.com/*", 429);
    let error = SalesCoach.prompt("Hi").await.unwrap_err();
    assert_eq!(error.to_string(), "Application rate limited by AI provider [openai].");
}

#[laravel::test(app = create)]
async fn anonymous_agents_work(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with("api.openai.com/v1/responses", openai_text("Laravel is great."));

    let response = agent("You are an expert at software development.")
        .prompt("Tell me about Laravel")
        .await?;

    assert_eq!(response.text, "Laravel is great.");
    http.assert_sent_count(1);
    Ok(())
}

#[laravel::test(app = create)]
async fn embeddings_are_generated_with_openai(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/embeddings",
        json!({
            "data": [{ "index": 1, "embedding": [0.3, 0.4] }, { "index": 0, "embedding": [0.1, 0.2] }],
            "usage": { "prompt_tokens": 7 },
        }),
    );

    let response = Embeddings::for_inputs(["first", "second"]).dimensions(2).await?;

    assert_eq!(response.embeddings, vec![vec![0.1, 0.2], vec![0.3, 0.4]]);
    assert_eq!(response.usage.input_tokens, 7);
    http.assert_sent(|request| {
        request.data()["model"] == "text-embedding-3-small" && request.data()["dimensions"] == 2
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn embeddings_are_generated_with_gemini(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "batchEmbedContents",
        json!({ "embeddings": [{ "values": [0.5, 0.6] }], "usageMetadata": { "promptTokenCount": 3 } }),
    );

    let response = Embeddings::for_inputs(["hello"])
        .provider("gemini")
        .dimensions(2)
        .await?;

    assert_eq!(response.first(), Some(&vec![0.5, 0.6]));
    http.assert_sent(|request| {
        request.url().ends_with("models/gemini-embedding-2:batchEmbedContents")
            && request.data()["requests"][0]["outputDimensionality"] == 2
    });
    Ok(())
}

#[laravel::test(app = create)]
async fn agents_can_be_faked(_app: Application) -> laravel::Result<()> {
    let http = client::fake();
    let fake = SalesCoach::fake(["First answer"]);

    assert_eq!(SalesCoach.prompt("Hello there").await?.text, "First answer");
    assert_eq!(
        SalesCoach.prompt("Second one").await?.text,
        "Fake response for prompt: Second one"
    );

    fake.assert_prompted(|prompt| prompt.prompt == "Hello there");
    fake.assert_prompted_with("Second");
    fake.assert_prompted_times(2);
    fake.assert_not_prompted(|prompt| prompt.contains("missing"));
    http.assert_nothing_sent();
    Ok(())
}

#[laravel::test(app = create)]
async fn structured_fakes_generate_data_for_the_schema(_app: Application) -> laravel::Result<()> {
    let _fake = Scorer::fake(Vec::<&str>::new());

    let response = Scorer.prompt("Transcript").await?;

    assert!(response["score"].is_i64(), "{:?}", response.structured);
    Ok(())
}

#[laravel::test(app = create)]
async fn fakes_can_answer_with_a_closure(_app: Application) -> laravel::Result<()> {
    let fake = Scorer::fake_using(|prompt| json!({ "score": prompt.prompt.len() }));

    let response = Scorer.prompt("abc").await?;

    assert_eq!(response["score"], json!(3));
    fake.assert_prompted_times(1);
    Ok(())
}

#[laravel::test(app = create)]
#[should_panic(expected = "Received 0 prompts instead of 1 prompt.")]
async fn prompted_times_fails_with_phps_message(_app: Application) {
    let fake = SalesCoach::fake(Vec::<&str>::new());
    fake.assert_prompted_times(1);
}

#[laravel::test(app = create)]
async fn embeddings_can_be_faked(_app: Application) -> laravel::Result<()> {
    let http = client::fake();
    let fake = Embeddings::fake();

    let response = Embeddings::for_inputs(["Napa Valley"]).dimensions(8).await?;

    assert_eq!(response.first().map(Vec::len), Some(8));
    fake.assert_generated(|prompt| prompt.contains("Napa") && prompt.dimensions == 8);
    fake.assert_not_generated(|prompt| prompt.contains("Paris"));
    http.assert_nothing_sent();
    Ok(())
}
