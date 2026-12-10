//! The `make:agent`, `make:tool`, `make:agent-middleware` and `agent:chat` commands:
//! `MakeAgentCommand`, `MakeToolCommand`, `MakeAgentMiddlewareCommand` and `ChatCommand`.
//!
//! The `make:*` commands write a file to `src/ai/agents`, `src/ai/tools` or `src/ai/middleware`
//! from the same stubs as Laravel AI's. Declare the new module in that directory's `mod.rs`.

use std::path::PathBuf;

use laravel::console::{Console, command};

use crate::agent::Agent;
use crate::error::AiError;

fn snake(name: &str) -> String {
    let mut snake = String::new();
    for (index, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if index > 0 {
                snake.push('_');
            }
            snake.extend(c.to_lowercase());
        } else {
            snake.push(c);
        }
    }
    snake
}

fn valid(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `GeneratorCommand::handle()`: writes the file unless it exists.
fn write(
    console: &mut Console,
    kind: &str,
    directory: &str,
    name: &str,
    contents: &str,
    force: bool,
) -> laravel::Result<()> {
    if !valid(name) {
        return Err(AiError::InvalidArgument(format!("The name [{name}] isn't a valid Rust type name.")).into());
    }
    let path: PathBuf = laravel::config()
        .app
        .base_path
        .join("src")
        .join(directory)
        .join(format!("{}.rs", snake(name)));
    if path.exists() && !force {
        console.error(format!("{kind} already exists."));
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, contents.replace("{{ class }}", name))?;
    console.success(format!("{kind} [{}] created successfully.", path.display()));
    console.info(format!(
        "Declare it in src/{directory}/mod.rs: `pub mod {};`",
        snake(name)
    ));
    Ok(())
}

const AGENT: &str = r#"use laravel_ai::messages::Message;
use laravel_ai::{Agent, Tools};

pub struct {{ class }};

impl Agent for {{ class }} {
    /// The instructions that the agent should follow.
    fn instructions(&self) -> String {
        "You are a helpful assistant.".into()
    }

    /// The messages comprising the conversation so far.
    fn messages(&self) -> Vec<Message> {
        Vec::new()
    }

    /// The tools available to the agent.
    fn tools(&self, _tools: &mut Tools) {}
}
"#;

const STRUCTURED_AGENT: &str = r#"use laravel_ai::messages::Message;
use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Agent, Tools};

pub struct {{ class }};

impl Agent for {{ class }} {
    /// The instructions that the agent should follow.
    fn instructions(&self) -> String {
        "You are a helpful assistant.".into()
    }

    /// The messages comprising the conversation so far.
    fn messages(&self) -> Vec<Message> {
        Vec::new()
    }

    /// The tools available to the agent.
    fn tools(&self, _tools: &mut Tools) {}

    /// The agent's structured output schema definition.
    fn schema(&self, schema: &JsonSchema) -> Option<Properties> {
        Some(vec![("value".into(), schema.string().required())])
    }
}
"#;

const TOOL: &str = r#"use laravel_ai::schema::{JsonSchema, Properties};
use laravel_ai::{Request, Tool};

pub struct {{ class }};

impl Tool for {{ class }} {
    /// The description of the tool's purpose.
    fn description(&self) -> String {
        "A description of the tool.".into()
    }

    /// Executes the tool.
    async fn handle(&self, _request: Request) -> laravel::Result<String> {
        todo!()
    }

    /// The tool's schema definition.
    fn schema(&self, schema: &JsonSchema) -> Properties {
        vec![("value".into(), schema.string().required())]
    }
}
"#;

const MIDDLEWARE: &str = r#"use laravel_ai::middleware::{BoxFuture, Next, PendingStep, StepMiddleware, StepResult};

pub struct {{ class }};

impl StepMiddleware for {{ class }} {
    /// Handles the pending generation step.
    fn handle<'a>(&'a self, step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>> {
        Box::pin(async move {
            let result = next.run(step).await?;
            // ...
            Ok(result)
        })
    }
}
"#;

/// Create a new agent.
#[command("make:agent")]
pub async fn make_agent(
    /// The name of the agent, such as `SalesCoach`.
    name: String,
    /// Create the agent even if the agent already exists.
    #[arg(short, long)]
    force: bool,
    /// Generate an agent that returns structured output.
    #[arg(short, long)]
    structured: bool,
    console: &mut Console,
) -> laravel::Result<()> {
    let stub = if structured { STRUCTURED_AGENT } else { AGENT };
    write(console, "Agent", "ai/agents", &name, stub, force)
}

/// Create a new tool.
#[command("make:tool")]
pub async fn make_tool(
    /// The name of the tool, such as `Weather`.
    name: String,
    /// Create the tool even if the tool already exists.
    #[arg(short, long)]
    force: bool,
    console: &mut Console,
) -> laravel::Result<()> {
    write(console, "Tool", "ai/tools", &name, TOOL, force)
}

/// Create a new agent middleware.
#[command("make:agent-middleware")]
pub async fn make_agent_middleware(
    /// The name of the middleware, such as `LogSteps`.
    name: String,
    /// Create the middleware even if the middleware already exists.
    #[arg(short, long)]
    force: bool,
    console: &mut Console,
) -> laravel::Result<()> {
    write(console, "Middleware", "ai/middleware", &name, MIDDLEWARE, force)
}

/// Chat with one of your agents.
#[command("agent:chat")]
pub async fn chat(console: &mut Console) -> laravel::Result<()> {
    let agent = crate::agent::agent("You are a helpful assistant.");
    loop {
        let prompt = console.ask("Prompt...").multiline().await?;
        let response = console
            .spin("Thinking...", || async { agent.prompt(prompt).await })
            .await?;
        let text = match &response.structured {
            Some(structured) => serde_json::to_string_pretty(structured)?,
            None => response.text.clone(),
        };
        console.note("", format!("{text}\n"));
    }
}
