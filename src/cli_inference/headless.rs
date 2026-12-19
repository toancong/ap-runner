use super::{Job, Profile, capture, capture_command, completion, count, decode, optional_count};
use crate::state::State;
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

pub(super) async fn claude(
    p: &Profile,
    cwd: &Path,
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
    let mut command = p.command(cwd)?;
    command.args(args).env(
        "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
        job.max_tokens.unwrap_or(8192).to_string(),
    );
    let data = decode(&capture_command(&mut command, prompt.as_bytes()).await?)?;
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

pub(super) async fn agy(
    p: &Profile,
    cwd: &Path,
    job: &Job,
    schema: &Value,
    prompt: &str,
) -> Result<Value> {
    let settings_path = cwd.join("settings.json");
    let schema_path = cwd.join("schema.json");
    State::write(
        &settings_path,
        &json!({"toolPermission":"strict","allowNonWorkspaceAccess":false,"permissions":{
            "allow":[], "ask":[], "deny":[
                "read_file(*)","write_file(*)","command(*)","read_url(*)",
                "execute_url(*)","download_url(*)","mcp(*)"
            ]
        }}),
    )?;
    State::write(&schema_path, schema)?;
    let args = [
        "--model",
        &job.model,
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--json-schema",
        "schema.json",
        "--disable-slash-commands",
        "--settings",
        "settings.json",
    ];
    let input = format!("{}\n", json!({"event":"user","message":{"content":prompt}}));
    let bytes = capture(p, cwd, &args, input.as_bytes()).await?;
    let mut id = None;
    let mut final_value = None;
    let parsed = (|| -> Result<Value> {
        for line in std::str::from_utf8(&bytes)?
            .lines()
            .filter(|line| !line.trim().is_empty())
        {
            let event = decode(line.as_bytes())?;
            ensure!(final_value.is_none(), "data after terminal CLI event");
            match event["event"].as_str() {
                Some("init") if id.is_none() => {
                    let session = event["conversation_id"]
                        .as_str()
                        .context("missing CLI session")?;
                    ensure!(
                        !session.is_empty()
                            && session.len() <= 128
                            && session.as_bytes()[0].is_ascii_alphanumeric()
                            && session
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                        "invalid CLI session"
                    );
                    id = Some(session.to_owned());
                    ensure!(
                        event["init"]["model"] == job.model
                            && event["init"]["permission_mode"] == "strict",
                        "CLI restrictions not active"
                    );
                }
                Some("step_update") if id.is_some() => {
                    let step = &event["step_update"];
                    let kind = step["step_type"]
                        .as_str()
                        .context("missing CLI step type")?;
                    let internal = kind == "finish"
                        && (step["tool_name"].is_null() || step["tool_name"] == "finish");
                    ensure!(
                        matches!(
                            kind,
                            "user_input"
                                | "agent_response"
                                | "checkpoint"
                                | "finish"
                                | "thinking"
                                | "thought"
                                | "ephemeral_message"
                        ) && (internal
                            || (step.get("tool_name").is_none()
                                && step.get("tool_info").is_none()))
                            && step.get("subagent_info").is_none()
                            && step
                                .get("conversation_id")
                                .is_none_or(|v| v.as_str() == id.as_deref()),
                        "CLI emitted disallowed activity"
                    );
                }
                Some("result") if id.is_some() => {
                    let result = event["result"].clone();
                    ensure!(
                        result
                            .get("conversation_id")
                            .is_none_or(|v| v.as_str() == id.as_deref())
                            && result["status"] == "SUCCESS"
                            && result["num_turns"]
                                .as_u64()
                                .is_some_and(|n| (1..=5).contains(&n)),
                        "invalid CLI terminal result"
                    );
                    final_value = Some(result);
                }
                _ => anyhow::bail!("unsupported CLI event"),
            }
        }
        let result = final_value.context("missing CLI terminal event")?;
        let usage = &result["usage"];
        let cached = optional_count(&usage["cache_read_tokens"])?;
        let thinking = optional_count(&usage["thinking_tokens"])?;
        let input = count(&usage["input_tokens"])?;
        let output = count(&usage["output_tokens"])?;
        let model = job.model.to_ascii_lowercase();
        let usage = if model.starts_with("claude-")
            && cached.is_some()
            && thinking.is_none_or(|n| n <= output)
        {
            json!({"input_tokens":input + cached.unwrap_or(0), "output_tokens":output,
                "cache_read_input_tokens":cached,"reasoning_tokens":thinking})
        } else if model.starts_with("gemini-")
            && cached.is_none_or(|n| n <= input)
            && thinking.is_none_or(|n| n <= output)
        {
            json!({"input_tokens":input,"output_tokens":output,
                "cache_read_input_tokens":cached,"reasoning_tokens":thinking})
        } else {
            Value::Null
        };
        completion(&result["structured_output"], usage, &job.model)
    })();
    if let Some(session) = id {
        let args = ["conversations", "clean", "--yes", &session];
        let cleanup = capture(p, cwd, &args, b"");
        let _ = tokio::time::timeout(Duration::from_secs(3), cleanup).await;
    }
    parsed
}
