use super::{Invocation, Job, completion, count, decode, optional_count};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(super) async fn claude(
    p: &Invocation<'_>,
    job: &Job,
    schema: &Value,
    prompt: &str,
) -> Result<Value> {
    let schema = serde_json::to_string(schema)?;
    let args = [
        "--print",
        "--safe-mode",
        "--no-chrome",
        "--no-session-persistence",
        "--tools",
        "",
        "--strict-mcp-config",
        "--disallowedTools",
        "*",
        "--setting-sources",
        "",
        "--permission-mode",
        "dontAsk",
        "--max-turns",
        "1",
        "--model",
        &job.model,
        "--output-format",
        "json",
        "--json-schema",
        &schema,
    ];
    let data = decode(&p.capture(&args, prompt.as_bytes()).await?)?;
    ensure!(
        data["type"] == "result"
            && data["subtype"] == "success"
            && data["is_error"] == false
            && data["num_turns"] == 1,
        "invalid CLI terminal result"
    );
    let models = data["modelUsage"]
        .as_object()
        .context("missing observed model")?;
    ensure!(
        models.len() == 1 && models.contains_key(&job.model),
        "CLI used an unexpected model"
    );
    let usage = &data["usage"];
    let read = optional_count(&usage["cache_read_input_tokens"])?;
    let write = optional_count(&usage["cache_creation_input_tokens"])?;
    completion(
        &data["structured_output"],
        json!({
            "input_tokens":count(&usage["input_tokens"])? + read.unwrap_or(0) + write.unwrap_or(0),
            "output_tokens":count(&usage["output_tokens"])?,
            "cache_read_input_tokens":read, "cache_write_input_tokens":write,
        }),
        &job.model,
    )
}
