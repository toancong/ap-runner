use ap_runner::{execution::Job, ToolDefinition};
use serde_json::json;

fn main() -> anyhow::Result<()> {
    let lookup = ToolDefinition {
        name: "lookup".into(),
        description: "Read an example record".into(),
        schema: json!({
            "type": "object",
            "properties": {"query": {"type": "string"}},
            "required": ["query"]
        }),
    };
    let job: Job = serde_json::from_value(json!({
        "provider": "local",
        "model": "example-model",
        "instructions": "Answer using verified evidence.",
        "input": "Find the example record.",
        "tools": [lookup],
        "max_steps": 4
    }))?;
    job.validate()?;
    println!("Job and tool schema are valid.");
    Ok(())
}
