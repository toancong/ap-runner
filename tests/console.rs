//! The `make:agent`, `make:tool` and `make:agent-middleware` commands.

use laravel::testing::prelude::*;
use laravel_ai::AiServiceProvider;

fn base() -> std::path::PathBuf {
    std::env::temp_dir().join(format!("laravel-ai-console-{}", std::process::id()))
}

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_config(|config, _| {
            config.app.base_path = base();
        })
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

#[laravel::test(app = create)]
async fn make_agent_writes_an_agent(app: Application) {
    app.command("make:agent SalesCoach").await.assert_successful();
    app.command("make:agent Reviewer --structured")
        .await
        .assert_successful();

    let agent = std::fs::read_to_string(base().join("src/ai/agents/sales_coach.rs")).unwrap();
    assert!(agent.contains("impl Agent for SalesCoach {"), "{agent}");
    assert!(!agent.contains("fn schema"));
    let structured = std::fs::read_to_string(base().join("src/ai/agents/reviewer.rs")).unwrap();
    assert!(
        structured.contains("fn schema(&self, schema: &JsonSchema) -> Option<Properties>"),
        "{structured}"
    );

    app.command("make:agent SalesCoach")
        .await
        .assert_error_output_contains("Agent already exists.");
}

#[laravel::test(app = create)]
async fn make_tool_and_middleware_write_their_files(app: Application) {
    app.command("make:tool Weather").await.assert_successful();
    app.command("make:agent-middleware LogSteps").await.assert_successful();

    let tool = std::fs::read_to_string(base().join("src/ai/tools/weather.rs")).unwrap();
    assert!(tool.contains("impl Tool for Weather {"), "{tool}");
    let middleware = std::fs::read_to_string(base().join("src/ai/middleware/log_steps.rs")).unwrap();
    assert!(
        middleware.contains("impl StepMiddleware for LogSteps {"),
        "{middleware}"
    );
}

#[laravel::test(app = create)]
async fn invalid_names_are_refused(app: Application) {
    app.command("make:agent Sales-Coach").await.assert_failed();
    app.command("make:tool 'Weather Tool'").await.assert_failed();
}
