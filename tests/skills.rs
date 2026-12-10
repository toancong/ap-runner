//! Skills: discovery, the LoadSkill tool, bundled files and agents' skills.

use laravel::http::client;
use laravel::testing::prelude::*;
use laravel_ai::skills::{LoadSkill, Skill, SkillSource};
use laravel_ai::{Agent, AiServiceProvider, Request, Tool};
use serde_json::{Map, json};

fn create() -> Application {
    Application::configure()
        .for_testing(env!("CARGO_MANIFEST_DIR"))
        .with_envs([("OPENAI_API_KEY", "sk-openai")])
        .with_providers(|providers| {
            providers.add(AiServiceProvider);
        })
        .create()
}

fn skills_dir() -> String {
    format!("{}/tests/fixtures/skills", env!("CARGO_MANIFEST_DIR"))
}

fn request(arguments: serde_json::Value) -> Request {
    Request::new(arguments.as_object().cloned().unwrap_or_else(Map::new))
}

#[laravel::test(app = create)]
async fn skills_are_discovered_and_loaded(_app: Application) -> laravel::Result<()> {
    let tool = LoadSkill::new([skills_dir().as_str()]);

    assert_eq!(tool.skills().keys().collect::<Vec<_>>(), ["refunds"]);
    assert!(
        tool.description()
            .ends_with("- refunds: How to handle refund requests.")
    );

    let instructions = tool.handle(request(json!({ "name": "refunds" }))).await?;
    assert!(instructions.starts_with("<skill_content name=\"refunds\">\nCheck the order first."));
    assert!(instructions.contains("<skill_resources>\ndocs/policy.md\n</skill_resources>"));

    assert_eq!(
        tool.handle(request(json!({ "name": "refunds", "path": "docs/policy.md" })))
            .await?,
        "Refunds within 30 days.\n"
    );
    assert_eq!(
        tool.handle(request(json!({ "name": "refunds", "path": "../nodesc/SKILL.md" })))
            .await?,
        "File [../nodesc/SKILL.md] is not bundled with skill [refunds]."
    );
    assert_eq!(
        tool.handle(request(json!({ "name": "missing" }))).await?,
        "Skill [missing] does not exist."
    );
    Ok(())
}

#[laravel::test(app = create)]
async fn inline_skills_with_files_replace_earlier_ones(_app: Application) -> laravel::Result<()> {
    let tool = LoadSkill::new([
        SkillSource::from(skills_dir().as_str()),
        SkillSource::from(Skill::new("refunds", "Newer", "Newer instructions.").with_files([("a.txt", "A")])),
    ]);

    assert_eq!(tool.skills()["refunds"].description, "Newer");
    assert_eq!(
        tool.handle(request(json!({ "name": "refunds", "path": "a.txt" })))
            .await?,
        "A"
    );
    Ok(())
}

struct Clerk;

impl Agent for Clerk {
    fn instructions(&self) -> String {
        "Help.".into()
    }

    fn skills(&self) -> Vec<SkillSource> {
        vec![Skill::new("greeting", "How to greet.", "Say hello.").into()]
    }
}

#[laravel::test(app = create)]
async fn agents_get_a_load_skill_tool(_app: Application) -> laravel::Result<()> {
    let http = client::fake().with(
        "api.openai.com/v1/responses",
        json!({ "status": "completed", "output": [{ "type": "message", "content": [{ "type": "output_text", "text": "Hi" }] }], "usage": {} }),
    );

    Clerk.prompt("Hello").await?;

    http.assert_sent(|request| {
        request.data()["tools"][0]["name"] == "LoadSkill"
            && request.data()["tools"][0]["parameters"]["properties"]["name"]["enum"] == json!(["greeting"])
    });
    Ok(())
}
