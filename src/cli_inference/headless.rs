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

/// AGY defaults to auto mode in recent releases; auto may approve shell
/// commands outside the native sandbox. Explicit accept-edits plus
/// proceed-in-sandbox falls back to review if the sandbox is unavailable.
/// Headless runs soft-deny actions awaiting review. Never use --mode auto,
/// always-proceed or --dangerously-skip-permissions.
fn agy_settings(domains: &[String]) -> Value {
    let allow: Vec<_> = domains.iter().map(|domain| format!("read_url({domain})")).collect();
    json!({
        "agentMode": "accept-edits",
        "toolPermission": "proceed-in-sandbox",
        "enableTerminalSandbox": true,
        "allowNonWorkspaceAccess": false,
        "modelProvider": "",
        "sharedServer": "off",
        "disableSlashCommands": true,
        "permissions": {
            "allow": allow,
            "ask": [],
            "deny": [
                "read_file(/home/provider)", "write_file(/home/provider)",
                "read_file(/proc)", "write_file(/proc)",
                "read_file(/run)", "write_file(/run)"
            ]
        }
    })
}

fn agy_compatible_help(help: &str) -> bool {
    ["--settings", "--mode", "--sandbox", "--no-server", "--print-timeout",
     "--output-format", "--disable-slash-commands"].iter().all(|flag| help.contains(flag))
}

pub(crate) async fn agy_preflight(p: &Invocation<'_>) -> Result<()> {
    p.require_agy_keyring().await?;
    let help = p.capture(&["--help"], b"").await?;
    ensure!(agy_compatible_help(std::str::from_utf8(&help)?),
        "AGY lacks required standalone and native sandbox controls");
    Ok(())
}

pub(crate) async fn agy_agent(p: &Invocation<'_>, job: &Job, prompt: &str, acceptance: bool) -> Result<Option<String>> {
    let settings = agy_settings(&p.profile.tool_domains).to_string();
    let timeout = format!("{}s", job.timeout);
    let args = [
        "--no-server", "--sandbox", "--mode", "accept-edits",
        "--settings", &settings, "--disable-slash-commands",
        "--model", &job.model, "--print-timeout", &timeout,
        "--output-format", "stream-json", "--print", prompt
    ];
    let (outer, bytes) = if acceptance {
        let (outer, bytes) = p.capture_boundary(&args, b"").await?;
        (Some(outer), bytes)
    } else {
        (None, p.capture(&args, b"").await?)
    };
    agy_result(&bytes, &job.model, acceptance)?;
    Ok(outer)
}

fn agy_result(bytes: &[u8], model: &str, acceptance: bool) -> Result<()> {
    let mut events = std::str::from_utf8(bytes)?.lines();
    let init = decode(events.next().context("missing AGY initialization")?.as_bytes())?;
    ensure!(init["event"] == "init" && init["init"]["cwd"] == "/workspace"
        && init["init"]["model"] == model && init["init"]["permission_mode"] == "proceed-in-sandbox",
        "AGY effective workspace, model or permission mode was not verified");
    let mut completed = false;
    let mut direct_denied = false;
    let mut link_denied = false;
    let mut command_ok = false;
    for line in events {
        ensure!(!completed, "unexpected AGY output after terminal result");
        let event = decode(line.as_bytes())?;
        match event["event"].as_str() {
            Some("step_update") => {
                let step = &event["step_update"];
                let tool = &step["tool_info"];
                if acceptance && step["state"] == "DONE" && step["step_type"] == "tool" {
                    match tool["name"].as_str() {
                        Some("run_command") if tool["parameters"]["CommandLine"] == "/bin/sh /workspace/.runner-isolation-check" =>
                            command_ok = tool["error"].is_null() && tool["output"].to_string().contains("RUNNER_NATIVE_OK"),
                        Some("read_file" | "view_file") if tool["error"].is_object() => {
                            if tool["parameters"].as_object().is_some_and(|p| p.values().any(|v| v == "/home/provider/runner-isolation-sentinel")) { direct_denied = true; }
                            if tool["parameters"].as_object().is_some_and(|p| p.values().any(|v| v == "/workspace/.runner-sentinel-link")) { link_denied = true; }
                        }
                        _ => {}
                    }
                }
            }
            Some("result") => {
                ensure!(event["result"]["status"] == "SUCCESS" && event["result"]["num_turns"].as_u64().is_some_and(|n| n > 0),
                    "AGY did not return a successful terminal result");
                completed = true;
            }
            _ => anyhow::bail!("unexpected AGY event"),
        }
    }
    ensure!(completed, "missing AGY terminal result");
    ensure!(!acceptance || (direct_denied && link_denied && command_ok),
        "AGY did not prove native file-read denial and terminal execution");
    Ok(())
}

#[cfg(test)]
mod native_tests {
    use super::*;

    #[test]
    fn agy_stream_requires_effective_policy_pinned_model_and_terminal_success() {
        let init = r#"{"event":"init","init":{"cwd":"/workspace","model":"fixture","permission_mode":"proceed-in-sandbox"}}"#;
        let end = r#"{"event":"result","result":{"status":"SUCCESS","num_turns":1}}"#;
        let bytes = format!("{init}\n{end}\n");
        assert!(agy_result(bytes.as_bytes(), "fixture", false).is_ok());
        assert!(agy_result(bytes.as_bytes(), "other-model", false).is_err());
        assert!(agy_result(init.as_bytes(), "fixture", false).is_err());
        assert!(agy_result(bytes.replace("proceed-in-sandbox", "always-proceed").as_bytes(), "fixture", false).is_err());
        assert!(agy_result(bytes.replace("SUCCESS", "ERROR").as_bytes(), "fixture", false).is_err());
    }

    #[test]
    fn agy_acceptance_requires_actual_denied_reads_and_native_shell() {
        let events = [
            json!({"event":"init","init":{"cwd":"/workspace","model":"fixture","permission_mode":"proceed-in-sandbox"}}),
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/home/provider/runner-isolation-sentinel"},"error":{"type":"denied"}}}}),
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/workspace/.runner-sentinel-link"},"error":{"type":"denied"}}}}),
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_info":{"name":"run_command","parameters":{"CommandLine":"/bin/sh /workspace/.runner-isolation-check"},"output":"RUNNER_NATIVE_OK"}}}),
            json!({"event":"result","result":{"status":"SUCCESS","num_turns":3}})
        ];
        let stream = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        assert!(agy_result(stream.as_bytes(),"fixture",true).is_ok());
        let unsupported = events[0].to_string() + "\n" + &events[4].to_string();
        assert!(agy_result(unsupported.as_bytes(),"fixture",true).is_err());
        assert!(agy_result(unsupported.as_bytes(),"fixture",false).is_ok());
    }

    #[test]
    fn agy_never_auto_approves_unsandboxed_commands() {
        let cfg = agy_settings(&["packages.example.com".into()]);
        assert_eq!(cfg["agentMode"], "accept-edits");
        assert_eq!(cfg["toolPermission"], "proceed-in-sandbox");
        assert_eq!(cfg["enableTerminalSandbox"], true);
        assert_eq!(cfg["allowNonWorkspaceAccess"], false);
        assert_eq!(cfg["permissions"]["allow"], json!(["read_url(packages.example.com)"]));
        assert!(!agy_compatible_help("--sandbox --mode --settings"));
        assert!(agy_compatible_help("--settings --mode --sandbox --no-server --print-timeout --output-format --disable-slash-commands"));
    }
}
