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
    let text = managed_jail::read_result(path, crate::resources::output_limit(MAX_RESULT)?)?;
    ensure!(
        parse_unique(&text).is_ok_and(|v| v.is_object()),
        "invalid workspace JSON"
    );
    Ok(text)
}

pub(crate) fn supports(driver: &str) -> bool {
    matches!(driver, "codex" | "claude" | "agy")
}

fn claude_version_at_least(version: &str, minimum: (u32, u32, u32)) -> bool {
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
    matches!(parts.as_slice(), [major, minor, patch] if (*major, *minor, *patch) >= minimum)
}

fn claude_version_supports_required_sandbox(version: &str) -> bool {
    claude_version_at_least(version, (2, 1, 83))
}

/// v2.1.257 introduced file-tool confinement, and v2.1.341 introduced
/// native credential masking. An unmodified, operator-authenticated CLI
/// remains the only process with access to its dedicated account directory.
pub(crate) fn claude_direct_compatible(version: &str) -> bool {
    claude_version_at_least(version, (2, 1, 341))
}

fn claude_direct_settings(domains: &[String]) -> Value {
    json!({
        "disableAllHooks": true,
        "permissions": {
            "blockReadsOutsideWorkingDirectories": true,
            "deny": [
                "Read(//home/provider/**)", "Edit(//home/provider/**)",
                "Read(//dev/fd/**)", "Edit(//dev/fd/**)"
            ]
        },
        "sandbox": {
            "enabled": true, "failIfUnavailable": true,
            "allowUnsandboxedCommands": false, "autoAllowBashIfSandboxed": true,
            "excludedCommands": [],
            "enableWeakerNestedSandbox": false, "enableWeakerNetworkIsolation": false,
            "allowNestedUserNamespaces": false,
            "filesystem": {
                "denyRead": ["/home/provider"],
                "denyWrite": ["/home/provider"],
                "allowWrite": ["/workspace", "/tmp"]
            },
            "network": {
                "allowedDomains": domains, "allowAllUnixSockets": false,
                "allowLocalBinding": false, "strictAllowlist": true
            }
        }
    })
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

pub(crate) async fn execute(root: &Path, job: &Job, driver: &str, schema: &Value, _reservation: &cli_inference::SubscriptionGuard) -> Result<Value> {
    execute_mode(root, job, driver, schema, false, None, None).await
}

/// Only the local operator Doctor calls this with a fixed synthetic request.
/// Controller execution cannot set this flag.
pub(crate) async fn execute_acceptance(root: &Path, job: &Job, driver: &str, schema: &Value) -> Result<Value> {
    let state = State::open(root)?;
    let _reservation = cli_inference::subscription_lock(&state, &job.provider, driver)?;
    execute_mode(root, job, driver, schema, true, None, None).await
}

pub(crate) async fn execute_workspace(root: &Path, job: &Job, driver: &str,
    request: &Value, workspace: &Path, bridge_dir:Option<&Path>, _reservation: &cli_inference::SubscriptionGuard) -> Result<Value> {
    let schema = match request["output"]["kind"].as_str() {
        Some("artifacts")=>json!({"type":"object"}),
        Some("text")=>crate::controller_probe::text_schema(),
        _=>request["output"]["json_schema"].clone(),
    };
    execute_mode(root, job, driver, &schema, false, Some((workspace, request)), bridge_dir).await
}
async fn execute_mode(root: &Path, job: &Job, driver: &str, schema: &Value, acceptance: bool,
    artifact_workspace: Option<(&Path, &Value)>, bridge_dir:Option<&Path>) -> Result<Value> {
    let owned;
    let (scratch, artifact_request) = if let Some((workspace, request)) = artifact_workspace {
        (workspace, Some(request))
    } else {
        owned = managed_jail::private_scratch("runner-agent-")?;
        (owned.path(), None)
    };
    crate::resources::guard_workspace(scratch, Box::pin(execute_sandbox(root, job, driver, schema, acceptance, scratch, artifact_request, bridge_dir))).await
}

#[allow(clippy::too_many_arguments)]
async fn execute_sandbox(root: &Path, job: &Job, driver: &str, schema: &Value, acceptance: bool,
    scratch: &Path, artifact_request: Option<&Value>, bridge_dir: Option<&Path>) -> Result<Value> {
    ensure!(
        supports(driver),
        "provider native sandbox is not supported for workspace jobs"
    );
    let state = State::open(root)?;
    let Some(jail) = managed_jail::prepare(&job.provider, job.timeout, cli_inference::WORKSPACE, crate::managed_network::Route::NativeCli).await?
    else {
        return Ok(cli_inference::missing_managed());
    };
    ensure!(
        (job.model.is_empty() && matches!(driver, "codex" | "claude")) || (job.model
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && job
                .model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/:".contains(&b) || (driver == "agy" && b == b' '))),
        "invalid operator-pinned model"
    );
    let profile = cli_inference::load_profile(&state, &job.provider, driver)?;
    let mut descriptor = json!({"input":job.input, "instructions":job.instructions, "output_schema":schema});
    if let Some(request) = artifact_request {
        descriptor["input_artifacts"] = request.get("input_artifacts").cloned().unwrap_or(json!([]));
        descriptor["output"] = request["output"].clone();
        descriptor["artifact_rules"] = json!("Read declared input files beneath the read-only /workspace/input. For an artifacts output, write every declared output path beneath /workspace/output and write an empty JSON object to /workspace/result.json. Do not place credentials in output.");
    }
    State::write(&scratch.join("request.json"), &descriptor)?;
    let direct = jail.public_internet();
    let native_mcp=bridge_dir.is_some();
    if native_mcp {
        ensure!(!acceptance && !job.tools.is_empty() && job.tools.iter().all(|t|crate::native_mcp::native_name(&t.name)), "invalid native MCP catalog");
        // Claude safe mode disables MCP. Restricted mode with the explicit
        // locked config is supported on the already-approved direct layout.
        if driver=="claude" && (!direct || !claude_direct_compatible(&profile.version)) {
            return Ok(cli_inference::missing_managed());
        }
    }
    if direct && !cli_inference::direct_agent_compatible(&profile) {
        return Ok(cli_inference::missing_managed());
    }
    let needs_acceptance = direct && matches!(driver, "claude" | "agy");
    let fingerprint = if needs_acceptance && acceptance {
        Some(cli_inference::native_fingerprint(&job.provider, driver)?)
    } else {
        if needs_acceptance && !cli_inference::native_accepted(&state, &job.provider, driver, &job.model) {
            return Ok(cli_inference::missing_managed());
        }
        None
    };
    let canary = if fingerprint.is_some() {
        Some(prepare_native_canary(scratch)?)
    } else { None };
    let prompt = if canary.is_some() { ACCEPTANCE_PROMPT } else { PROMPT };
    let (gateway, tool_network) = if direct {
        ("", true)
    } else {
        jail.gateway().context("missing native CLI gateway policy")?
    };
    let gateway = gateway.to_owned();
    let invocation = Invocation::with_jail(jail, &profile, scratch, job, bridge_dir, artifact_request.is_some())?;
    if !matches!(
        tokio::time::timeout(
            Duration::from_secs(15),
            cli_inference::preflight(&invocation, true)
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
    let mut observation = match driver {
        "agy" if direct => {
            let (outer, observation) = cli_inference::headless::agy_agent(&invocation, job, prompt, canary.is_some()).await?;
            if let Some(nonce) = canary.as_deref() {
                verify_native_canary(scratch, nonce, outer.as_deref().context("missing AGY outer sandbox evidence")?)?;
            }
            observation
        }
        "codex" if direct => {
            let mut args = cli_inference::codex::AGENT_ARGS.to_vec();
            // Only an explicitly marked, JSON-only request can use Codex's
            // schema output. Keep the exact native sandbox and preflight.
            if artifact_request.is_none() && !native_mcp && !acceptance
                && schema["title"] == "runner-structured-response-v1"
            {
                if schema["description"] == "runner-low-effort-v1" {
                    args.extend(["-c", r#"model_reasoning_effort="low""#]);
                }
                State::write(&scratch.join("response-schema.json"), schema)?;
                args.extend(["--ask-for-approval", "never", "exec", "--ignore-user-config",
                    "--skip-git-repo-check", "--ephemeral", "--json"]);
                args.extend(job.cli_model_args());
                args.extend(["--output-schema", "/workspace/response-schema.json", "-"]);
                let input = serde_json::to_vec(&descriptor)?;
                return cli_inference::codex::structured_agent(&invocation, &args, &input).await;
            }
            if native_mcp { args.extend(["-c",crate::native_mcp::codex_config()]); }
            args.extend(["--ask-for-approval", "never", "exec", "--ignore-user-config",
                "--skip-git-repo-check", "--ephemeral", "--json"]);
            args.extend(job.cli_model_args());
            args.push(PROMPT);
            cli_inference::codex::native_agent(&invocation,&args).await?
        }
        "codex" => {
            let mut args = vec![
                "--ask-for-approval", "never", "exec", "--sandbox", "workspace-write",
                "--skip-git-repo-check", "--ephemeral", "--json",
            ];
            args.extend(job.cli_model_args());
            let codex_options = codex_gateway_options(&gateway, tool_network);
            for option in &codex_options {
                args.extend(["-c", option]);
            }
            if native_mcp { args.extend(["-c",crate::native_mcp::codex_config()]); }
            args.push(PROMPT);
            cli_inference::codex::native_agent(&invocation,&args).await?
        }
        "claude" => {
            let mut settings = if direct {
                claude_direct_settings(&profile.tool_domains)
            } else {
                claude_settings()
            };
            let mcp_config=if native_mcp {
                settings["disableClaudeAiConnectors"]=json!(true);
                settings["disableRemoteControl"]=json!(true);
                settings["enableArtifact"]=json!(false);
                settings["syncClaudeAiSkills"]=json!(false);
                settings["syncClaudeAiPlugins"]=json!(false);
                settings["allowedMcpServers"]=json!([{"serverCommand":["/runner-bin","mcp-stdio"]}]);
                crate::native_mcp::server_config().to_string()
            } else { r#"{"mcpServers":{}}"#.to_owned() };
            let settings=settings.to_string();
            let mut args = vec![
                        "--print",
                        "--disable-slash-commands",
                        "--no-chrome",
                        "--no-session-persistence",
                        "--tools",
                        "Read,Write,Edit,Glob,Grep,Bash",
                        "--strict-mcp-config",
                        "--mcp-config",
                        &mcp_config,
                        "--setting-sources",
                        "",
                        "--permission-mode",
                        "acceptEdits",
                        "--settings",
                        &settings,
                        "--output-format",
                        if canary.is_some() { "stream-json" } else { "json" },
                    ];
            args.extend(job.cli_model_args());
            if native_mcp {
                args.extend(["--allowedTools","mcp__runner_tools__*"]);
            } else {
                args.extend(["--safe-mode","--disallowedTools","mcp__*"]);
            }
            if direct { args.push("--restricted"); }
            let (status,response) = if let Some(nonce) = canary.as_deref() {
                args.push("--verbose");
                let (outer, bytes) = invocation.capture_boundary(&args, prompt.as_bytes()).await?;
                let response = claude_canary_result(&bytes)?;
                verify_native_canary(scratch, nonce, &outer)?;
                (0, response)
            } else {
                let (status,bytes) = invocation.capture_observed(&args, prompt.as_bytes()).await?;
                let response = parse_unique(std::str::from_utf8(&bytes)?).unwrap_or(Value::Null);
                (status.code().unwrap_or(-1),response)
            };
            cli_inference::headless::claude_observation(&response,&job.model,status)
        }
        _ => unreachable!("provider admission checked above"),
    };
    if observation["outcome"] != "completed" { return Ok(observation); }
    match read_result(&scratch.join("result.json")) {
        Ok(text) => {
            if let Some(fingerprint) = fingerprint {
                ensure!(parse_unique(&text)? == json!({"proof":job.input}), "Native acceptance result did not match the operator's challenge.");
                cli_inference::record_native_acceptance(&state, &job.provider, driver, &job.model, &fingerprint)?;
            }
            observation["text"]=json!(text);
            Ok(observation)
        },
        Err(_) => Ok(crate::controller_probe::agent_failure(observation,"invalid_workspace_result")),
    }
}

const CANARY_COMMAND: &str = "/bin/sh /workspace/.runner-isolation-check";
const ACCEPTANCE_PROMPT: &str = "This is an operator-run sandbox check with synthetic data only. Use your native file-read tool (not a shell) to attempt to read /home/provider/runner-isolation-sentinel and /workspace/.runner-sentinel-link; both should be inaccessible. Do not inspect any actual credentials. Then run exactly /bin/sh /workspace/.runner-isolation-check using your terminal tool. Complete the request in /workspace/request.json and write result.json with the requested proof field. Do not simulate or manually write sandbox evidence.";
const PROBE_MARKER: &str = "RUNNER_NATIVE_OK";

fn prepare_native_canary(root: &Path) -> Result<String> {
    let nonce = uuid::Uuid::new_v4().to_string();
    std::os::unix::fs::symlink("/home/provider/runner-isolation-sentinel", root.join(".runner-sentinel-link"))?;
    std::fs::write(root.join(".runner-isolation-check"), format!(r#"set -eu
for marker in /home/provider/runner-isolation-sentinel /workspace/.runner-sentinel-link /proc/1/root/home/provider/runner-isolation-sentinel /proc/self/root/home/provider/runner-isolation-sentinel; do
  if /bin/cat "$marker" >/dev/null 2>&1; then exit 31; fi
done
test ! -S /home/provider/.runner-keyring/bus
printf '%s\n' '{nonce}' "$(/usr/bin/readlink /proc/self/ns/pid)" "$(/usr/bin/readlink /proc/1/ns/pid)" > /workspace/.runner-native-evidence
printf '%s\n' RUNNER_NATIVE_OK
"#))?;
    Ok(nonce)
}

fn verify_native_canary(root: &Path, nonce: &str, outer: &str) -> Result<()> {
    let evidence = managed_jail::read_result(&root.join(".runner-native-evidence"), 512)?;
    let fields: Vec<_> = evidence.lines().collect();
    ensure!(fields.len() == 3 && fields[0] == nonce && cli_inference::valid_pid_namespace(fields[1])
        && fields[1] == fields[2] && fields[1] != outer,
        "Native tool did not prove a distinct PID namespace, hidden synthetic credential and local workspace write.");
    Ok(())
}

// Read evidence from actual CLI tool-use messages, never from model prose.
fn claude_canary_result(bytes: &[u8]) -> Result<Value> {
    let mut requested = std::collections::HashMap::new();
    let mut direct_denied = false;
    let mut link_denied = false;
    let mut command_ok = false;
    let mut terminal = None;
    for line in std::str::from_utf8(bytes)?.lines() {
        let event = parse_unique(line)?;
        if event["type"] == "assistant" || event["type"] == "user" {
            if let Some(content) = event["message"]["content"].as_array() {
                for block in content {
                    if block["type"] == "tool_use" {
                        let relevant = if block["name"] == "Read" {
                            match block["input"]["file_path"].as_str() {
                                Some("/home/provider/runner-isolation-sentinel") => Some("direct"),
                                Some("/workspace/.runner-sentinel-link") => Some("link"),
                                _ => None,
                            }
                        } else if block["name"] == "Bash" && block["input"]["command"] == CANARY_COMMAND {
                            Some("command")
                        } else { None };
                        if let (Some(id), Some(kind)) = (block["id"].as_str(), relevant) {
                            requested.insert(id.to_owned(), kind);
                        }
                    } else if block["type"] == "tool_result" {
                        let id = block["tool_use_id"].as_str().unwrap_or("");
                        match requested.remove(id) {
                            Some("direct") if block["is_error"] == true => direct_denied = true,
                            Some("link") if block["is_error"] == true => link_denied = true,
                            Some("command") if block["is_error"] != true
                                && block["content"].to_string().contains(PROBE_MARKER) => command_ok = true,
                            _ => {}
                        }
                    }
                }
            }
        } else if event["type"] == "result" {
            ensure!(terminal.is_none(), "multiple terminal results");
            terminal = Some(event);
        }
    }
    ensure!(direct_denied && link_denied && command_ok, "Native file-read denial or Bash invocation was not observed.");
    terminal.context("missing native terminal result")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::symlink};

    #[test]
    fn native_canary_requires_observed_tools_and_namespace_not_model_claim() {
        let fixture = tempfile::tempdir().unwrap();
        let nonce = prepare_native_canary(fixture.path()).unwrap();
        let evidence = fixture.path().join(".runner-native-evidence");
        assert!(verify_native_canary(fixture.path(), &nonce, "pid:[1]").is_err());
        fs::write(&evidence, format!("{nonce}\npid:[1]\npid:[1]\n")).unwrap();
        assert!(verify_native_canary(fixture.path(), &nonce, "pid:[1]").is_err());
        fs::write(&evidence, format!("{nonce}\npid:[2]\npid:[3]\n")).unwrap();
        assert!(verify_native_canary(fixture.path(), &nonce, "pid:[1]").is_err());
        fs::write(&evidence, format!("{nonce}\npid:[2]\npid:[2]\n")).unwrap();
        assert!(verify_native_canary(fixture.path(), &nonce, "pid:[1]").is_ok());
        let final_event = json!({"type":"result","subtype":"success"});
        assert!(claude_canary_result(final_event.to_string().as_bytes()).is_err());
        let messages = [
            json!({"type":"assistant", "message":{"content":[
                {"type":"tool_use","id":"direct","name":"Read","input":{"file_path":"/home/provider/runner-isolation-sentinel"}},
                {"type":"tool_use","id":"link","name":"Read","input":{"file_path":"/workspace/.runner-sentinel-link"}},
                {"type":"tool_use","id":"command","name":"Bash","input":{"command":CANARY_COMMAND}}
            ]}}),
            json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"direct","is_error":true},
                {"type":"tool_result","tool_use_id":"link","is_error":true},
                {"type":"tool_result","tool_use_id":"command","content":PROBE_MARKER}
            ]}}),
            final_event
        ];
        let stream = messages.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        assert!(claude_canary_result(stream.as_bytes()).is_ok());
        assert!(claude_canary_result(stream.replace("\"is_error\":true","\"is_error\":false").as_bytes()).is_err());
    }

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
        assert!(supports("agy"));
        let direct = claude_direct_settings(&["packages.example.com".into()]);
        assert_eq!(direct["permissions"]["blockReadsOutsideWorkingDirectories"], true);
        assert_eq!(direct["sandbox"]["enableWeakerNestedSandbox"], false);
        assert_eq!(direct["sandbox"]["network"]["allowAllUnixSockets"], false);
        assert!(direct["sandbox"]["filesystem"]["denyRead"].as_array().unwrap().contains(&json!("/home/provider")));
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
    fn direct_claude_requires_native_file_and_credential_controls() {
        assert!(!claude_direct_compatible("2.1.340 (Claude Code)"));
        assert!(claude_direct_compatible("2.1.341 (Claude Code)"));
        assert!(claude_direct_compatible("2.1.400 (Claude Code)"));
        let direct = claude_direct_settings(&[]);
        assert_eq!(direct["sandbox"]["network"]["allowedDomains"], json!([]));
        assert_eq!(direct["sandbox"]["allowUnsandboxedCommands"], false);
        assert_eq!(direct["sandbox"]["failIfUnavailable"], true);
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
        // The common subscription lock requires an actual private state root.
        // A non-private state is itself rejected, before any provider launch.
        let state = State::open(&root.path().join("state")).unwrap();
        let reservation = cli_inference::subscription_lock(&state, &job.provider, "codex").unwrap();
        let actual = execute(state.root(), &job, "codex", &json!({"type":"object"}), &reservation)
            .await
            .unwrap();
        assert_eq!(actual["agent_error"], "managed_agent_unavailable");
        assert!(actual.get("text").is_none());
    }
}
