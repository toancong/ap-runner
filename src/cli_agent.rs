//! Opt-in native workspace agent. The operator, not the controller, provisions
//! the jail root, network policy, and the installed CLI/account.
use crate::{
    cli_inference::{self, Invocation},
    controller_jobs::parse_unique,
    execution::Job,
    managed_jail,
    state::State,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, time::Duration};

const MAX_RESULT: usize = 64 * 1024;
const PROMPT: &str = "Read /workspace/request.json with your workspace tools. Complete that task using the instructions and output schema in that file. Write exactly one JSON object to /workspace/result.json using your workspace file tools. Do not write credentials or logs to the result. A final chat message alone is not an output.";

fn read_result(path: &Path) -> Result<String> {
    let text = managed_jail::read_result(path, MAX_RESULT)?;
    ensure!(
        parse_unique(&text).is_ok_and(|v| v.is_object()),
        "invalid workspace JSON"
    );
    Ok(text)
}

pub(crate) fn supports(driver: &str) -> bool {
    matches!(driver, "codex" | "claude")
}

fn claude_version_supports_required_sandbox(version: &str) -> bool {
    let Some(version) = version.strip_suffix(" (Claude Code)") else {
        return false;
    };
    let Ok(parts) = version
        .split('.')
        .map(str::parse::<u32>)
        .collect::<Result<Vec<_>, _>>()
    else {
        return false;
    };
    matches!(parts.as_slice(), [major, minor, patch] if (*major, *minor, *patch) >= (2, 1, 83))
}

fn codex_gateway_options(gateway: &str, tool_network: bool) -> [String; 5] {
    [
        r#"model_provider="runner_gateway""#.into(),
        r#"model_providers.runner_gateway.name="Runner gateway""#.into(),
        format!("model_providers.runner_gateway.base_url={}", json!(gateway)),
        r#"model_providers.runner_gateway.wire_api="responses""#.into(),
        format!("sandbox_workspace_write.network_access={tool_network}"),
    ]
}

fn claude_settings() -> Value {
    // This is a tightening of the provider sandbox, not a replacement for it.
    // Validate an installed version and retain its strict native failure policy.
    json!({
        "disableAllHooks":true,
        "sandbox":{
            "enabled":true, "failIfUnavailable":true,
            "allowUnsandboxedCommands":false, "autoAllowBashIfSandboxed":true,
            "excludedCommands":[],
        },
    })
}

fn codex_sandbox_probe_args(help: &str) -> Vec<&'static str> {
    // Pinned Codex versions use either the platform-specific Linux subcommand
    // or the host-aware sandbox command. Both require native execution.
    let linux_subcommand = help.lines().any(|line| {
        line.trim_start().split_ascii_whitespace().next() == Some("linux") && line.starts_with(' ')
    });
    if linux_subcommand {
        vec!["sandbox", "linux", "--", "/usr/bin/true"]
    } else {
        vec!["sandbox", "--", "/usr/bin/true"]
    }
}

fn gateway_requirements(driver: &str, version: &str, tool_network: bool) -> Result<()> {
    match driver {
        "codex" => Ok(()),
        "claude" => {
            ensure!(!tool_network, "Package network access requires a Codex workspace profile");
            ensure!(
                claude_version_supports_required_sandbox(version.trim()),
                "Claude version does not support the required native sandbox"
            );
            Ok(())
        }
        _ => anyhow::bail!("Unsupported native gateway driver"),
    }
}

pub(crate) async fn gateway_preflight(
    invocation: &Invocation<'_>,
    driver: &str,
    version: &str,
    tool_network: bool,
) -> Result<()> {
    gateway_requirements(driver, version, tool_network)?;
    if driver == "codex" {
        let help = invocation.capture(&["sandbox", "--help"], b"").await?;
        let args = codex_sandbox_probe_args(std::str::from_utf8(&help)?);
        invocation.capture(&args, b"").await?;
    }
    Ok(())
}

pub(crate) async fn execute(root: &Path, job: &Job, driver: &str, schema: &Value) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(job.timeout), execute_attempt(root, job, driver, schema))
        .await
        .context("managed execution deadline")?
}

async fn execute_attempt(root: &Path, job: &Job, driver: &str, schema: &Value) -> Result<Value> {
    ensure!(
        supports(driver),
        "provider native sandbox is not supported for workspace jobs"
    );
    let Some(jail) = managed_jail::prepare(&job.provider, job.timeout, cli_inference::WORKSPACE, crate::managed_network::Route::NativeCli).await?
    else {
        return Ok(cli_inference::missing_managed());
    };
    ensure!(
        job.model
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && job
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b)),
        "invalid operator-pinned model"
    );
    let state = State::open(root)?;
    let profile = cli_inference::load_profile(&state, &job.provider, driver)?;
    let scratch = managed_jail::private_scratch("runner-agent-")?;
    State::write(
        &scratch.path().join("request.json"),
        &json!({
            "input":job.input, "instructions":job.instructions, "output_schema":schema
        }),
    )?;
    let direct = jail.public_internet();
    if direct && !cli_inference::codex::approved_agent(&profile) {
        return Ok(cli_inference::missing_managed());
    }
    let _subscription = direct.then(|| state.lock("cli-subscription")).transpose()?;
    let (gateway, tool_network) = if direct {
        ("", true)
    } else {
        jail.gateway().context("missing native CLI gateway policy")?
    };
    let gateway = gateway.to_owned();
    let invocation = Invocation::with_jail(jail, &profile, scratch.path(), job)?;
    if !matches!(
        tokio::time::timeout(
            Duration::from_secs(15),
            cli_inference::preflight(&invocation)
        )
        .await,
        Ok(Ok(()))
    ) {
        return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
    }
    if !direct && !matches!(
        tokio::time::timeout(
            Duration::from_secs(15),
            gateway_preflight(&invocation, driver, &profile.version, tool_network),
        ).await,
        Ok(Ok(()))
    ) {
        return Ok(cli_inference::missing_managed());
    }
    match driver {
        "codex" if direct => {
            let mut args = cli_inference::codex::AGENT_ARGS.to_vec();
            args.extend(["--ask-for-approval", "never", "exec", "--ignore-user-config",
                "--skip-git-repo-check", "--ephemeral", "--model", &job.model, PROMPT]);
            invocation.capture(&args, b"").await?;
        }
        "codex" => {
            let mut args = vec![
                "--ask-for-approval", "never", "exec", "--sandbox", "workspace-write",
                "--skip-git-repo-check", "--ephemeral", "--model", &job.model,
            ];
            let codex_options = codex_gateway_options(&gateway, tool_network);
            for option in &codex_options {
                args.extend(["-c", option]);
            }
            args.push(PROMPT);
            invocation.capture(&args, b"").await?;
        }
        "claude" => {
            let settings = claude_settings().to_string();
            let bytes = invocation
                .capture(
                    &[
                        "--print",
                        "--safe-mode",
                        "--no-chrome",
                        "--no-session-persistence",
                        "--tools",
                        "Read,Write,Edit,Glob,Grep,Bash",
                        "--strict-mcp-config",
                        "--disallowedTools",
                        "mcp__*",
                        "--mcp-config",
                        r#"{"mcpServers":{}}"#,
                        "--setting-sources",
                        "",
                        "--permission-mode",
                        "acceptEdits",
                        "--settings",
                        &settings,
                        "--model",
                        &job.model,
                        "--output-format",
                        "json",
                    ],
                    PROMPT.as_bytes(),
                )
                .await?;
            let response = parse_unique(std::str::from_utf8(&bytes)?)?;
            ensure!(
                response["type"] == "result"
                    && response["subtype"] == "success"
                    && response["is_error"] == false
                    && response["modelUsage"]
                        .as_object()
                        .is_some_and(|m| m.len() == 1 && m.contains_key(&job.model)),
                "workspace agent outcome uncertain"
            );
        }
        _ => unreachable!("provider admission checked above"),
    }
    match read_result(&scratch.path().join("result.json")) {
        Ok(text) => Ok(json!({"outcome":"completed","text":text})),
        Err(_) => Ok(json!({"outcome":"failed","agent_error":"invalid_workspace_result"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn only_the_regular_bounded_workspace_result_is_returned() {
        let scratch = tempfile::tempdir().unwrap();
        let result = scratch.path().join("result.json");
        assert!(read_result(&result).is_err());
        let outside = scratch.path().join("not-result.json");
        fs::write(&outside, b"{\"ok\":true}").unwrap();
        symlink(&outside, &result).unwrap();
        assert!(read_result(&result).is_err());
        fs::remove_file(&result).unwrap();
        fs::hard_link(&outside, &result).unwrap();
        assert!(read_result(&result).is_err());
        fs::remove_file(&result).unwrap();
        fs::write(&result, b"{\"ok\":true,\"ok\":false}").unwrap();
        assert!(read_result(&result).is_err());
        fs::write(&result, vec![b' '; MAX_RESULT + 1]).unwrap();
        assert!(read_result(&result).is_err());
        fs::write(&result, b"{\"ok\":true}").unwrap();
        assert_eq!(
            parse_unique(&read_result(&result).unwrap()).unwrap(),
            json!({"ok":true})
        );
    }

    #[test]
    fn native_capabilities_are_pinned_without_relaxing_inner_policy() {
        let gateway = codex_gateway_options("https://ai.example.com/v1", false);
        assert_eq!(gateway[2], r#"model_providers.runner_gateway.base_url="https://ai.example.com/v1""#);
        assert_eq!(gateway[4], "sandbox_workspace_write.network_access=false");
        assert!(supports("codex"));
        assert!(supports("claude"));
        assert!(!supports("agy"));
        assert!(!claude_version_supports_required_sandbox(
            "2.1.82 (Claude Code)"
        ));
        assert!(!claude_version_supports_required_sandbox(
            "2.1.83-rc.1 (Claude Code)"
        ));
        assert!(claude_version_supports_required_sandbox(
            "2.1.83 (Claude Code)"
        ));
        assert_eq!(claude_settings()["sandbox"]["failIfUnavailable"], true);
        assert_eq!(
            claude_settings()["sandbox"]["allowUnsandboxedCommands"],
            false
        );
        assert_eq!(
            codex_sandbox_probe_args(
                "Commands:
  linux   Run under Linux sandbox"
            ),
            ["sandbox", "linux", "--", "/usr/bin/true"]
        );
        assert_eq!(
            codex_sandbox_probe_args("Usage: codex sandbox [COMMAND]..."),
            ["sandbox", "--", "/usr/bin/true"]
        );
    }

    #[test]
    fn gateway_requirements_reject_old_claude_tool_network_and_unknown_driver() {
        assert!(gateway_requirements("claude", "2.1.82 (Claude Code)", false).is_err());
        assert!(gateway_requirements("claude", "2.1.83 (Claude Code)", true).is_err());
        assert!(gateway_requirements("claude", "2.1.83 (Claude Code)", false).is_ok());
        assert!(gateway_requirements("codex", "codex-cli 0.180.0", true).is_ok());
        assert!(gateway_requirements("agy", "agy 1.6.0", false).is_err());
    }

    #[tokio::test]
    async fn missing_operator_policy_cannot_launch_or_fall_back() {
        let job: Job = serde_json::from_value(json!({
            "provider":"missing-operator-profile","model":"fixture-model",
            "input":"Make a draft.","instructions":"","timeout":3,"max_steps":1
        }))
        .unwrap();
        let root = tempfile::tempdir().unwrap();
        let actual = execute(root.path(), &job, "codex", &json!({"type":"object"}))
            .await
            .unwrap();
        assert_eq!(actual["agent_error"], "managed_agent_unavailable");
        assert!(actual.get("text").is_none());
    }
}
