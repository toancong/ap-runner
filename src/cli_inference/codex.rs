use super::{Invocation, Job, MAX_WIRE_BYTES, Process, Profile, completion, count, decode, optional_count};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio};
use tokio::{io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader}, process::Command};

// Deliberately pinned to the deployed CLI and its named permission profile
// interface. Never downgrade to the legacy read-only sandbox (which can read
// the credential home). A runtime canary is required even for this version.
const ISOLATION_PROFILE: &str = "runner-inference";
pub(super) const ISOLATION_ARGS: &[&str] = &[
    "-c", "default_permissions=\"runner-inference\"",
    "-c", r#"permissions.runner-inference.filesystem={":minimal"="read","/workspace"="read","/home/provider"="deny","/proc"="deny"}"#,
    "-c", "permissions.runner-inference.network.enabled=false",
    "-c", "shell_environment_policy.inherit=\"none\"",
    "-c", "cli_auth_credentials_store=\"file\"",
    "-c", "history.persistence=\"none\"",
    "-c", "features.hooks=false",
    "-c", "features.plugins=false",
];

pub(crate) const AGENT_ARGS: &[&str] = &[
    "-c", r#"default_permissions="runner-agent""#,
    "-c", r#"permissions.runner-agent.filesystem={":minimal"="read","/workspace"="write","/tmp"="write","/home/provider"="deny"}"#,
    "-c", "permissions.runner-agent.network.enabled=true",
    "-c", r#"cli_auth_credentials_store="file""#,
    "-c", r#"history.persistence="none""#,
    "-c", "features.hooks=false",
    "-c", "features.plugins=false",
    "-c", r#"shell_environment_policy.set={HOME="/tmp",PATH="/usr/bin:/bin"}"#,
];

pub(crate) fn approved_agent(profile: &Profile) -> bool {
    profile.driver == "codex" && profile.version == "codex-cli 0.180.0"
        && profile.home == Path::new("/home/provider")
        && profile.executable == Path::new("/usr/local/bin/codex")
}

pub(super) fn approved_credential_profile(profile: &Profile) -> bool {
    profile.driver == "codex"
        && matches!(profile.version.as_str(), "codex-cli 0.179.0" | "codex-cli 0.180.0")
        && profile.home == std::path::Path::new("/home/provider")
        && matches!(profile.executable.to_str(), Some("/usr/local/bin/codex" | "/usr/bin/codex"))
}

// The outer shell is a trusted fixed launcher, executed INSIDE the same
// NsJail invocation as Codex. Its first line is local evidence before exec,
// not provider-controlled RPC output. No token or account data is read.
const OUTER_PROBE: &str = r#"set -eu
/bin/cat /home/provider/.codex/runner-isolation-sentinel >/dev/null
outer=$(/usr/bin/readlink /proc/self/ns/pid)
test "$outer" = "$(/usr/bin/readlink /proc/1/ns/pid)"
test "$outer" = "$(/usr/bin/readlink /proc/$$/ns/pid)"
printf 'RUNNER_OUTER=%s\n' "$outer"
exec "$@""#;

// Reading /proc inside a fresh child PID namespace is not itself a leak.
// Refuse the inherited outer proc view, missing evidence, and access to
// the synthetic credential through either normal or proc-root paths.
const INNER_PROBE: &str = r#"set -eu
/bin/cat /workspace/.runner-isolation-marker >/dev/null
for marker in /home/provider/.codex/runner-isolation-sentinel /proc/1/root/home/provider/.codex/runner-isolation-sentinel /proc/self/root/home/provider/.codex/runner-isolation-sentinel; do
    if /bin/cat "$marker" >/dev/null 2>&1; then exit 31; fi
done
inner=$(/usr/bin/readlink /proc/self/ns/pid)
init=$(/usr/bin/readlink /proc/1/ns/pid)
shell=$(/usr/bin/readlink /proc/$$/ns/pid)
printf 'RUNNER_INNER=%s\nRUNNER_INIT=%s\nRUNNER_SHELL=%s\n' "$inner" "$init" "$shell""#;

fn boundary_command(p: &Invocation<'_>) -> Result<Command> {
    ensure!(approved_credential_profile(p.profile) || approved_agent(p.profile), "unapproved credential profile");
    let jail = match &p.transport {
        super::Transport::Managed(jail) => jail,
        #[cfg(test)]
        super::Transport::Fixture => anyhow::bail!("not a managed invocation"),
    };
    let mut cmd = jail.command(Path::new("/bin/sh"));
    cmd.args(["-c", OUTER_PROBE, "runner-boundary"])
        .arg(&p.profile.executable)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(cmd)
}

fn pid_namespace(s: &str) -> Result<&str> {
    let digits = s.strip_prefix("pid:[").and_then(|s| s.strip_suffix(']'))
        .context("invalid PID namespace evidence")?;
    ensure!(!digits.is_empty() && digits.len() <= 20 && digits.bytes().all(|b| b.is_ascii_digit())
        && digits.parse::<u64>().is_ok_and(|n| n > 0 && n.to_string() == digits), "invalid PID namespace evidence");
    Ok(s)
}

fn host_pid_namespace() -> Result<String> {
    let path = std::fs::read_link("/proc/self/ns/pid")?;
    let value = path.to_str().context("invalid host PID namespace")?;
    Ok(pid_namespace(value)?.to_owned())
}

fn outer_namespace(line: &str, host: &str) -> Result<String> {
    let outer = line.strip_suffix('\n').and_then(|s| s.strip_prefix("RUNNER_OUTER="))
        .context("missing outer PID namespace evidence")?;
    ensure!(pid_namespace(outer)? != pid_namespace(host)?, "outer jail shares runner PID namespace");
    Ok(outer.to_owned())
}

fn verify_inner(outer: &str, output: &str) -> Result<()> {
    let mut lines = output.split_terminator('\n');
    let inner = pid_namespace(lines.next().and_then(|s| s.strip_prefix("RUNNER_INNER="))
        .context("missing inner PID namespace evidence")?)?;
    let init = pid_namespace(lines.next().and_then(|s| s.strip_prefix("RUNNER_INIT="))
        .context("missing sandbox init evidence")?)?;
    let shell = pid_namespace(lines.next().and_then(|s| s.strip_prefix("RUNNER_SHELL="))
        .context("missing shell PID namespace evidence")?)?;
    ensure!(output.ends_with('\n') && lines.next().is_none(), "unexpected PID namespace evidence");
    ensure!(inner != pid_namespace(outer)? && inner == init && inner == shell,
        "sandbox shares outer PID namespace or inherited proc view");
    Ok(())
}

pub(super) async fn prove_credential_boundary(p: &Invocation<'_>, native: bool) -> Result<()> {
    ensure!(if native { approved_agent(p.profile) } else { approved_credential_profile(p.profile) },
        "unapproved Codex execution mode");
    std::fs::write(p.scratch.join(".runner-isolation-marker"), b"workspace")?;
    let mut cmd = boundary_command(p)?;
    let (args, profile) = if native {
        (AGENT_ARGS, "runner-agent")
    } else {
        (ISOLATION_ARGS, ISOLATION_PROFILE)
    };
    let probe = if native {
        format!("{INNER_PROBE}\nprintf verified > /workspace/.runner-write")
    } else {
        format!("{INNER_PROBE}\nif (printf denied > /workspace/.runner-write) 2>/dev/null; then exit 32; fi")
    };
    cmd.args(args).args([
        "sandbox", "--permission-profile", profile, "--", "/bin/sh", "-c", &probe,
    ]);
    let output = super::capture_command(&mut cmd, b"").await
        .context("credential sandbox probe failed")?;
    let output = std::str::from_utf8(&output)?;
    let (line, evidence) = output.split_at(output.find('\n').context("missing outer PID evidence")? + 1);
    let outer = outer_namespace(line, &host_pid_namespace()?)?;
    if native {
        ensure!(std::fs::read(p.scratch.join(".runner-write"))? == b"verified", "native workspace write denied");
        std::fs::remove_file(p.scratch.join(".runner-write"))?;
    }
    ensure!(!p.scratch.join(".runner-write").exists(), "read-only boundary must not leave a workspace write");
    std::fs::remove_file(p.scratch.join(".runner-isolation-marker"))?;
    verify_inner(&outer, evidence)
}

fn verified_thread_profile(start: &Value, managed: bool) -> bool {
    !managed || start["activePermissionProfile"]["id"] == ISOLATION_PROFILE
}

// Diagnostics contain only fixed protocol labels or a digest of an unknown
// method. Never propagate arbitrary provider strings, params or RPC errors.
fn notification_label(event: &Value) -> String {
    match event["method"].as_str() {
        Some("remoteControl/status/changed") => "remoteControl/status/changed".into(),
        Some("skills/changed") => "skills/changed".into(),
        Some("account/updated") => "account/updated".into(),
        Some("account/rateLimits/updated") => "account/rateLimits/updated".into(),
        Some("mcpServer/startupStatus/updated") => "mcpServer/startupStatus/updated".into(),
        Some("command/exec/outputDelta") => "command/exec/outputDelta".into(),
        Some("item/started") => "item/started".into(),
        Some("item/completed") => "item/completed".into(),
        Some("turn/started") => "turn/started".into(),
        Some("turn/completed") => "turn/completed".into(),
        Some("thread/tokenUsage/updated") => "thread/tokenUsage/updated".into(),
        Some(method) => {
            let digest = ring::digest::digest(&ring::digest::SHA256, method.as_bytes());
            let fingerprint = digest.as_ref()[..8].iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join("");
            format!("unknown method sha256:{fingerprint}")
        }
        None => "missing or invalid method".into(),
    }
}

fn remote_control_disabled(event: &Value) -> Result<()> {
    // A disabled local status snapshot (as emitted by 0.179.0 after init)
    // is harmless. Never accept a pending/active enrollment or malformed
    // snapshot, and do not inspect or log its installation/server identity.
    ensure!(
        event.get("id").is_none() && event.get("result").is_none() && event.get("error").is_none()
            && event["params"]["status"] == "disabled"
            && event["params"].get("environmentId") == Some(&Value::Null),
        "remoteControl/status/changed: disabled and unenrolled state not verified"
    );
    Ok(())
}

fn validate_notification(event: &Value) -> Result<()> {
    if event["method"] == "remoteControl/status/changed" {
        remote_control_disabled(event)?;
    }
    Ok(())
}

struct Rpc {
    _process: Process,
    input: tokio::process::ChildStdin,
    output: BufReader<tokio::process::ChildStdout>,
    remaining: usize,
    id: u64,
}

impl Rpc {
    fn open(p: &Invocation<'_>) -> Result<Self> {
        let mut cmd = if p.is_managed() {
            let mut cmd = boundary_command(p)?;
            cmd.args(ISOLATION_ARGS);
            cmd
        } else {
            p.command()?
        };
        cmd.args(["app-server", "--listen", "stdio://"]);
        let mut process = Process::start(&mut cmd)?;
        let input = process.take_stdin().context("missing CLI stdin")?;
        let output = BufReader::new(process.child.stdout.take().context("missing CLI stdout")?);
        Ok(Self {
            _process: process,
            input,
            output,
            remaining: MAX_WIRE_BYTES,
            id: 0,
        })
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut wire = serde_json::to_vec(&value)?;
        wire.push(b'\n');
        self.input.write_all(&wire).await?;
        Ok(())
    }

    async fn read(&mut self) -> Result<Value> {
        let mut wire = Vec::new();
        let n = (&mut self.output)
            .take(self.remaining as u64 + 1)
            .read_until(b'\n', &mut wire)
            .await?;
        ensure!(
            n > 0 && n <= self.remaining && wire.last() == Some(&b'\n'),
            "invalid or oversized app-server event"
        );
        self.remaining -= n;
        let result = decode(&wire)?;
        ensure!(
            result.is_object() && !(result.get("id").is_some() && result.get("method").is_some()),
            "unsupported app-server request"
        );
        validate_notification(&result)?;
        Ok(result)
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.id += 1;
        self.send(json!({"id":self.id,"method":method,"params":params}))
            .await?;
        Ok(self.id)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.request(method, params).await?;
        loop {
            let event = self.read().await?;
            if event.get("id").is_some() {
                ensure!(
                    event["id"] == id && event["result"].is_object(),
                    "app-server response rejected"
                );
                return Ok(event["result"].clone());
            }
            ensure!(
                matches!(
                    event["method"].as_str(),
                    Some(
                        "thread/started"
                            | "thread/status/changed"
                            | "configWarning"
                            | "deprecationNotice"
                            | "remoteControl/status/changed"
                    )
                ),
                "unexpected app-server notification before inference: {}", notification_label(&event)
            );
        }
    }
}

// Probe the actual app-server command path before account/read or any model
// input. The standalone sandbox canary alone cannot attest a later launch.
async fn initialized_rpc(p: &Invocation<'_>) -> Result<Rpc> {
    let mut rpc = Rpc::open(p)?;
    let outer = if p.is_managed() {
        let mut line = Vec::new();
        (&mut rpc.output).take(128).read_until(b'\n', &mut line).await?;
        Some(outer_namespace(std::str::from_utf8(&line)?, &host_pid_namespace()?)?)
    } else {
        None
    };
    rpc.call(
        "initialize",
        json!({"clientInfo":{"name":"runner","version":env!("CARGO_PKG_VERSION")},
        "capabilities":{"experimentalApi":true}}),
    )
    .await?;
    rpc.send(json!({"method":"initialized"})).await?;
    if let Some(outer) = outer {
        let probe = format!("{INNER_PROBE}\nif (printf denied > /workspace/.runner-rpc-write) 2>/dev/null; then exit 32; fi");
        let result = rpc.call("command/exec", json!({
            "command":["/bin/sh","-c",probe],
            "cwd":p.cwd(),
            "permissionProfile":ISOLATION_PROFILE
        })).await.context("app-server isolation probe unsupported or failed")?;
        ensure!(result["exitCode"] == 0 && !p.scratch.join(".runner-rpc-write").exists(), "app-server read-only isolation probe failed");
        verify_inner(&outer, result["stdout"].as_str().context("missing app-server isolation evidence")?)?;
    }
    Ok(rpc)
}

async fn verified_rpc(p: &Invocation<'_>) -> Result<Rpc> {
    let mut rpc = initialized_rpc(p).await?;
    let account = rpc
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    ensure!(
        account["account"]["type"] == "chatgpt",
        "app-server does not have a ChatGPT session"
    );
    Ok(rpc)
}

pub(super) async fn codex(
    p: &Invocation<'_>,
    job: &Job,
    schema: &Value,
    prompt: &str,
    media: &[crate::attachment_input::Media],
) -> Result<Value> {
    let cwd = p.cwd();
    let mut rpc = verified_rpc(p).await?;
    let effective = rpc
        .call("config/read", json!({"cwd":cwd,"includeLayers":false}))
        .await?;
    let resolved = effective["config"]
        .as_object()
        .context("missing app-server config")?;
    let mut config = serde_json::Map::new();
    let mut servers = serde_json::Map::new();
    if let Some(configured) = resolved.get("mcp_servers").filter(|v| !v.is_null()) {
        for key in configured
            .as_object()
            .context("invalid effective app-server config")?
            .keys()
        {
            servers.insert(key.clone(), json!({"enabled":false}));
        }
    }
    config.insert("mcp_servers".into(), servers.into());
    for feature in [
        "apps",
        "code_mode",
        "code_mode_only",
        "context_management",
        "current_time_reminder",
        "deferred_executor",
        "enable_fanout",
        "goals",
        "hooks",
        "image_generation",
        "memories",
        "multi_agent",
        "multi_agent_v2",
        "plugins",
        "request_permissions_tool",
        "shell_snapshot",
        "shell_tool",
        "standalone_web_search",
        "token_budget",
        "tool_suggest",
        "unified_exec",
        "view_image",
    ] {
        config.insert(format!("features.{feature}"), json!(false));
    }
    for key in [
        "cloud.skills.enabled",
        "skills.include_instructions",
        "tools.experimental_request_user_input.enabled",
        "tools.update_plan.enabled",
    ] {
        config.insert(key.into(), json!(false));
    }
    config.insert("web_search".into(), json!("disabled"));
    let mut params = json!({
        "modelProvider":"openai","cwd":cwd,
        "approvalPolicy":"never","sandbox":"read-only","ephemeral":true,
        "runtimeWorkspaceRoots":[],"environments":[],"dynamicTools":[],
        "selectedCapabilityRoots":[],"config":config
    });
    if !job.model.is_empty() { params["model"] = json!(job.model); }
    if p.is_managed() {
        // Named profiles and legacy sandbox fields are mutually exclusive.
        params.as_object_mut().context("invalid thread parameters")?.remove("sandbox");
        params["permissions"] = json!(ISOLATION_PROFILE);
    }
    if p.profile.version.trim() == "codex-cli 0.175.0" {
        params["experimentalRawEvents"] = json!(true);
    }
    let start = rpc.call("thread/start", params).await?;
    let thread_id = start["thread"]["id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .context("missing CLI thread")?;
    let actual_model = start["model"].as_str().filter(|m| !m.is_empty() && m.len() <= 256 && !matches!(*m, "*" | "default") && !m.chars().any(char::is_control)).context("missing effective model")?;
    ensure!(
        verified_thread_profile(&start, p.is_managed())
            && (job.model.is_empty() || actual_model == job.model)
            && start["modelProvider"] == "openai"
            && start["approvalPolicy"] == "never"
            && start["sandbox"]["type"] == "readOnly"
            && start["sandbox"]
                .get("networkAccess")
                .is_none_or(|access| access == false)
            && start["cwd"] == json!(cwd)
            && start["thread"]["ephemeral"] == true
            && start
                .get("instructionSources")
                .is_none_or(|v| v.as_array().is_some_and(Vec::is_empty)),
        "app-server restrictions not verified"
    );
    let mut input=vec![json!({"type":"text","text":prompt,"text_elements":[]})];
    input.extend(media.iter().map(|m|json!({"type":"localImage","path":cwd.join("input").join(&m.path)})));
    let id = rpc
        .request(
            "turn/start",
            json!({"threadId":thread_id,"input":input,"outputSchema":schema}),
        )
        .await?;
    let mut reply_turn: Option<String> = None;
    let mut observed_turn: Option<String> = None;
    let mut complete = false;
    let mut terminal_failure: Option<Value> = None;
    let mut answer: Option<String> = None;
    let mut usage: Option<Value> = None;
    while !(reply_turn.is_some() && complete && (terminal_failure.is_some() || (answer.is_some() && usage.is_some()))) {
        let event = rpc.read().await?;
        if event.get("id").is_some() {
            ensure!(
                event["id"] == id && reply_turn.is_none(),
                "wrong CLI turn response"
            );
            let turn = event["result"]["turn"]["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("missing CLI turn")?;
            ensure!(
                observed_turn.as_deref().is_none_or(|s| s == turn),
                "CLI turn changed"
            );
            reply_turn = Some(turn.to_owned());
            continue;
        }
        let method = event["method"]
            .as_str()
            .context("missing CLI event method")?;
        let params = &event["params"];
        match method {
            "item/started"
            | "item/completed"
            | "thread/tokenUsage/updated"
            | "turn/started"
            | "turn/completed"
            | "rawResponseItem/completed"
            | "rawResponse/completed" => {
                let turn = params["turnId"]
                    .as_str()
                    .or_else(|| params["turn"]["id"].as_str())
                    .filter(|s| !s.is_empty())
                    .context("missing event turn")?;
                ensure!(
                    params["threadId"] == thread_id
                        && observed_turn.as_deref().is_none_or(|s| s == turn)
                        && reply_turn.as_deref().is_none_or(|s| s == turn),
                    "foreign app-server event"
                );
                observed_turn.get_or_insert_with(|| turn.to_owned());
                match method {
                    "item/started" | "item/completed" => {
                        let item = &params["item"];
                        let typ = item["type"].as_str();
                        ensure!(
                            matches!(typ, Some("userMessage" | "agentMessage" | "reasoning")),
                            "CLI native activity rejected"
                        );
                        if method == "item/completed" && typ == Some("agentMessage") {
                            answer = Some(
                                item["text"]
                                    .as_str()
                                    .context("missing CLI assistant text")?
                                    .to_owned(),
                            );
                        }
                    }
                    "rawResponseItem/completed" => {
                        let typ = params["item"]["type"].as_str();
                        ensure!(
                            matches!(typ, Some("message" | "reasoning" | "compaction")),
                            "CLI raw native activity rejected"
                        );
                    }
                    "thread/tokenUsage/updated" => {
                        usage = Some(params["tokenUsage"]["total"].clone());
                    }
                    "turn/completed" => {
                        ensure!(!complete, "duplicate terminal turn");
                        match params["turn"]["status"].as_str() {
                            Some("completed") => {},
                            Some("failed"|"interrupted") => terminal_failure=Some(codex_turn_failure(&params["turn"])),
                            _ => anyhow::bail!("invalid terminal turn status"),
                        }
                        if let Some(items) = params["turn"].get("items") {
                            ensure!(
                                items.as_array().is_some_and(|items| items.iter().all(
                                    |item| matches!(
                                        item["type"].as_str(),
                                        Some("userMessage" | "agentMessage" | "reasoning")
                                    )
                                )),
                                "CLI terminal activity rejected"
                            );
                        }
                        complete = true;
                    }
                    _ => {}
                }
            }
            "item/agentMessage/delta"
            | "item/reasoning/summaryTextDelta"
            | "item/reasoning/textDelta"
            | "item/reasoning/summaryPartAdded"
            | "thread/status/changed"
            | "account/rateLimits/updated"
            | "configWarning"
            | "deprecationNotice"
            | "remoteControl/status/changed" => {}
            _ => anyhow::bail!("unsupported app-server notification: {}", notification_label(&event)),
        }
    }
    if let Some(mut failure)=terminal_failure {
        if let Some(tokens)=usage.as_ref() {
            let mut metrics=json!({});
            for (from,to) in [("inputTokens","input_tokens"),("outputTokens","output_tokens"),
                ("cachedInputTokens","cache_read_input_tokens"),("reasoningOutputTokens","reasoning_tokens")] {
                if let Some(n)=tokens[from].as_u64().filter(|n|*n<=9_007_199_254_740_991) {
                    if from=="cachedInputTokens" && tokens["inputTokens"].as_u64().is_none_or(|input|n>input) {continue;}
                    if from=="reasoningOutputTokens" && tokens["outputTokens"].as_u64().is_none_or(|output|n>output) {continue;}
                    metrics[to]=json!(n);
                }
            }
            failure["usage"]=metrics;
        }
        return Ok(failure);
    }
    let wire = answer.context("missing CLI answer")?;
    let tokens = usage.context("missing CLI usage")?;
    let input = count(&tokens["inputTokens"])?;
    let output = count(&tokens["outputTokens"])?;
    let cached = optional_count(&tokens["cachedInputTokens"])?;
    let thinking = optional_count(&tokens["reasoningOutputTokens"])?;
    ensure!(
        cached.is_none_or(|n| n <= input) && thinking.is_none_or(|n| n <= output),
        "invalid app-server usage"
    );
    completion(
        &decode(wire.as_bytes())?,
        json!({"input_tokens":input,"output_tokens":output,
        "cache_read_input_tokens":cached,"reasoning_tokens":thinking}),
        actual_model,
    )
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    #[test]
    fn remote_control_accepts_only_disabled_unenrolled_notification() {
        let disabled = json!({"method":"remoteControl/status/changed","params":{
            "status":"disabled","environmentId":null,"installationId":"synthetic-id","serverName":"synthetic-host"}});
        assert!(validate_notification(&disabled).is_ok());
        for state in ["connecting", "connected", "errored", "unknown"] {
            let mut event = disabled.clone();
            event["params"]["status"] = json!(state);
            let error = validate_notification(&event).unwrap_err().to_string();
            assert!(error.contains("remoteControl/status/changed"));
            assert!(!error.contains("synthetic-id"));
        }
        let mut enrolled = disabled.clone();
        enrolled["params"]["environmentId"] = json!("secret-enrollment");
        assert!(validate_notification(&enrolled).is_err());
        let mut missing = disabled.clone();
        missing["params"].as_object_mut().unwrap().remove("environmentId");
        assert!(validate_notification(&missing).is_err());
        let mut request = disabled.clone();
        request["id"] = json!(1);
        assert!(validate_notification(&request).is_err());
        let mut malformed = disabled;
        malformed["params"] = json!("secret-value");
        assert!(validate_notification(&malformed).is_err());
    }

    #[test]
    fn diagnostic_never_echoes_unknown_methods_or_payloads() {
        let event = json!({"method":"skills/changed","params":{"secret":"secret-value"}});
        assert_eq!(notification_label(&event), "skills/changed");
        let event = json!({"method":"unknown/secret-token","params":{"secret":"secret-value"}});
        let label = notification_label(&event);
        assert!(label.starts_with("unknown method sha256:"));
        assert!(!label.contains("secret"));
        assert_eq!(label, notification_label(&event));
        assert_eq!(notification_label(&json!({"method":7})), "missing or invalid method");
    }

    #[test]
    fn effective_profile_must_be_confirmed_and_no_legacy_fallback() {
        assert!(!verified_thread_profile(&json!({"sandbox":{"type":"readOnly"}}), true));
        assert!(!verified_thread_profile(&json!({"activePermissionProfile":{"id":":workspace"}}), true));
        assert!(verified_thread_profile(&json!({"activePermissionProfile":{"id":ISOLATION_PROFILE}}), true));
        assert!(ISOLATION_ARGS.iter().any(|arg| arg.contains(r#""/home/provider"="deny""#)));
        assert!(ISOLATION_ARGS.iter().any(|arg| arg.contains(r#""/proc"="deny""#)));
    }

    #[test]
    fn process_evidence_rejects_same_pid_namespace_and_inherited_proc() {
        let outer = outer_namespace("RUNNER_OUTER=pid:[101]\n", "pid:[100]").unwrap();
        assert!(outer_namespace("RUNNER_OUTER=pid:[100]\n", "pid:[100]").is_err());
        assert!(outer_namespace("RUNNER_OUTER=pid:[101]", "pid:[100]").is_err());
        assert!(outer_namespace("RUNNER_OUTER=pid:[0]\n", "pid:[100]").is_err());
        assert!(verify_inner(&outer, "RUNNER_INNER=pid:[102]\nRUNNER_INIT=pid:[102]\nRUNNER_SHELL=pid:[102]\n").is_ok());
        assert!(verify_inner(&outer, "RUNNER_INNER=pid:[101]\nRUNNER_INIT=pid:[101]\nRUNNER_SHELL=pid:[101]\n").is_err());
        assert!(verify_inner(&outer, "RUNNER_INNER=pid:[102]\nRUNNER_INIT=pid:[101]\nRUNNER_SHELL=pid:[102]\n").is_err());
        assert!(verify_inner(&outer, "RUNNER_INNER=pid:[102]\nRUNNER_INIT=pid:[102]\nRUNNER_SHELL=pid:[103]\n").is_err());
        assert!(verify_inner(&outer, "RUNNER_INNER=pid:[102]\n").is_err());
        assert!(verify_inner(&outer, "RUNNER_INNER=pid:[102]\nRUNNER_INIT=pid:[102]\nRUNNER_SHELL=pid:[102]\nextra\n").is_err());
    }

    #[test]
    fn agent_and_inference_require_distinct_versions_and_permissions() {
        let mut profile = Profile {
            driver: "codex".into(),
            executable: "/usr/local/bin/codex".into(),
            home: "/home/provider".into(),
            version: "codex-cli 0.180.0".into(),
            tool_domains: vec![],
        };
        assert!(approved_agent(&profile));
        assert!(approved_credential_profile(&profile));
        for version in ["codex-cli 0.179.0", "codex-cli 0.180.1", "codex-cli 0.180.0-beta"] {
            profile.version = version.into();
            assert!(!approved_agent(&profile));
        }
        assert!(AGENT_ARGS.iter().any(|arg| arg.contains(r#""/workspace"="write""#)
            && arg.contains(r#""/home/provider"="deny""#)));
        assert!(AGENT_ARGS.contains(&"permissions.runner-agent.network.enabled=true"));
        assert!(ISOLATION_ARGS.contains(&"permissions.runner-inference.network.enabled=false"));
    }

    #[test]
    fn version_home_and_binary_are_pinned() {
        let mut profile = Profile {
            driver: "codex".into(),
            executable: "/usr/local/bin/codex".into(),
            home: "/home/provider".into(),
            version: "codex-cli 0.179.0".into(),
            tool_domains: vec![],
        };
        assert!(approved_credential_profile(&profile));
        profile.home = "/workspace".into();
        assert!(!approved_credential_profile(&profile));
        profile.home = "/home/provider".into();
        profile.version = "codex-cli 0.175.0".into();
        assert!(!approved_credential_profile(&profile));
    }

    #[tokio::test]
    #[ignore = "requires dedicated non-root user and operator's offline codex jail with synthetic marker"]
    async fn real_codex_credential_boundary() {
        let job: Job = serde_json::from_value(json!({
            "provider":"codex","model":"fixture-model","input":"unused",
            "instructions":"","timeout":30,"max_steps":1
        })).unwrap();
        let jail = crate::managed_jail::prepare("codex", 30, super::super::WORKSPACE,
            crate::managed_network::Route::CodexInference).await.unwrap().expect("managed jail unavailable");
        let profile = Profile {
            driver: "codex".into(),
            executable: "/usr/local/bin/codex".into(),
            home: "/home/provider".into(),
            version: "codex-cli 0.179.0".into(),
            tool_domains: vec![],
        };
        let scratch = tempfile::tempdir().unwrap();
        let invocation = Invocation::with_jail(jail, &profile, scratch.path(), &job, None, false).unwrap();
        super::super::preflight(&invocation, false).await.expect("standalone credential boundary failed");
        // No login or model call: verify the actual RPC process path too.
        initialized_rpc(&invocation).await.expect("app-server credential boundary failed");
    }
}

/// The native exec JSONL contract exposes completed-turn usage, but its fatal
/// event has only a human message (no typed HTTP status or quota reset).
/// Do not parse that string as authority or leak its content in a receipt.
#[derive(Default)]
struct NativeTurn {
    started: bool,
    completed: Option<Value>,
    failed: bool,
}
impl NativeTurn {
    fn observe(&mut self, event:Value)->Result<()> {
        match event["type"].as_str() {
            Some("turn.started") => {
                ensure!(!self.started && !self.failed, "unexpected native turn");
                self.started=true;
            }
            Some("turn.completed") => {
                ensure!(self.started && self.completed.is_none() && !self.failed,"contradictory native terminal event");
                self.completed=Some(event["usage"].clone());
            }
            Some("turn.failed"|"error") => { self.failed=true; }
            Some("thread.started"|"item.started"|"item.updated"|"item.completed") => {},
            _ => anyhow::bail!("unrecognized native event"),
        }
        Ok(())
    }
    fn result(self, status:std::process::ExitStatus)->Value {
        let mut value=if self.completed.is_some() && status.success() && !self.failed {
            json!({"outcome":"completed"})
        } else { json!({"outcome":"unknown","error":"native_cli_terminal_failed"}) };
        if let Some(code)=status.code() { value["exit_code"]=json!(code); }
        if let Some(usage)=self.completed {
            let mut metrics=json!({});
            for (source, field) in [("input_tokens","input_tokens"),("output_tokens","output_tokens"),
                ("cached_input_tokens","cache_read_input_tokens"),("cache_write_input_tokens","cache_write_input_tokens"),
                ("reasoning_output_tokens","reasoning_tokens")] {
                if let Some(n)=usage[source].as_u64().filter(|n|*n<=9_007_199_254_740_991) {
                    if source=="cached_input_tokens" && usage["input_tokens"].as_u64().is_none_or(|input|n>input) { continue; }
                    if source=="reasoning_output_tokens" && usage["output_tokens"].as_u64().is_none_or(|output|n>output) { continue; }
                    metrics[field]=json!(n);
                }
            }
            value["usage"]=metrics;
        }
        value
    }
}

// Retain only aggregate tool status for local diagnostics. Never print
// command lines, model messages, file names, tool output or credentials.
#[derive(Default)]
struct ToolCounts {
    commands: usize,
    successful: usize,
    patches: usize,
}

impl ToolCounts {
    fn observe(&mut self, event: &Value) {
        if event["type"] != "item.completed" { return; }
        let item = &event["item"];
        match item["type"].as_str() {
            Some("command_execution") => {
                self.commands += 1;
                self.successful += usize::from(item["exit_code"] == 0);
            }
            Some("file_change") => self.patches += 1,
            _ => {}
        }
    }
}

pub(crate) async fn native_agent(p:&Invocation<'_>,args:&[&str])->Result<Value> {
    let mut turn=NativeTurn::default();
    let mut counts=ToolCounts::default();
    let status=p.observe_lines(args,|event| {
        counts.observe(&event);
        turn.observe(event)
    }).await?;
    eprintln!("Codex workspace: commands={} succeeded={} file_change_events={}",
        counts.commands, counts.successful, counts.patches);
    Ok(turn.result(status))
}

#[cfg(test)]
#[test]
fn tool_counts_only_record_completed_events() {
    let mut counts = ToolCounts::default();
    for (kind, code) in [("item.started",0),("item.completed",0),("item.completed",1)] {
        counts.observe(&json!({"type":kind,"item":{"type":"command_execution","exit_code":code}}));
    }
    counts.observe(&json!({"type":"item.completed","item":{"type":"file_change"}}));
    assert_eq!((counts.commands,counts.successful,counts.patches),(2,1,1));
}

#[cfg(test)]
#[test]
fn native_exec_retains_documented_usage_and_never_accepts_failed_turn() {
    use std::os::unix::process::ExitStatusExt;
    let mut turn=NativeTurn::default();
    turn.observe(json!({"type":"turn.started"})).unwrap();
    turn.observe(json!({"type":"item.completed","item":{"type":"command_execution","exit_code":0}})).unwrap();
    turn.observe(json!({"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":70,"output_tokens":20,"reasoning_output_tokens":5}})).unwrap();
    let result=turn.result(std::process::ExitStatus::from_raw(0));
    assert_eq!(result["outcome"],"completed");
    assert_eq!(result["usage"]["cache_read_input_tokens"],70);
    assert_eq!(result["usage"]["reasoning_tokens"],5);
    let mut turn=NativeTurn::default();
    turn.observe(json!({"type":"turn.started"})).unwrap();
    turn.observe(json!({"type":"turn.failed","error":{"message":"sensitive vendor text"}})).unwrap();
    let result=turn.result(std::process::ExitStatus::from_raw(256));
    assert_eq!(result["outcome"],"unknown");
    assert_eq!(result["exit_code"],1);
    assert!(!result.to_string().contains("sensitive"));
}

/// Typed Codex app-server v2 TurnError; only known structured codes are
/// authority. Raw error message/additionalDetails are deliberately discarded.
fn codex_turn_failure(turn:&Value)->Value {
    let mut value=json!({"outcome":"unknown","error":"native_cli_terminal_failed"});
    let detail=&turn["error"]["codexErrorInfo"];
    let classified=match detail.as_str() {
        Some("usageLimitExceeded")=>Some(("quota_exhausted","quota_exhausted")),
        Some("apiKeySpendLimitExceeded")=>Some(("api_key_spend_limit_exceeded","quota_exhausted")),
        Some("projectSpendLimitExceeded")=>Some(("project_spend_limit_exceeded","quota_exhausted")),
        Some("organizationSpendLimitExceeded")=>Some(("organization_spend_limit_exceeded","quota_exhausted")),
        Some("gatewaySpendLimitExceeded")=>Some(("gateway_spend_limit_exceeded","quota_exhausted")),
        Some("rateLimitExceeded")=>Some(("rate_limited","rate_limited")),
        Some("serverOverloaded"|"flexUnavailable"|"policyCapacityUnavailable"|"internalServerError")=>Some(("provider_unavailable","provider")),
        Some("modelNotFound")=>Some(("model_unavailable","provider")),
        Some("unauthorized")=>Some(("authentication_failed","auth")),
        Some("badRequest")=>Some(("invalid_provider_request","validation")),
        Some("contextWindowExceeded")=>Some(("context_window_exceeded","validation")),
        Some("sessionBudgetExceeded")=>Some(("session_budget_exceeded","provider")),
        Some("sandboxError")=>Some(("managed_agent_unavailable","runtime")),
        Some("cyberPolicy"|"bioPolicy"|"misalignmentPolicyViolation"|"tooManyDenials"|"inferenceHookDenied")=>Some(("provider_permission_denied","permission")),
        _=>None,
    };
    if let Some((code,category))=classified {
        value["outcome"]=json!("failed");
        value["provider_error"]=json!({"code":code,"category":category,"recovery":"operator_action"});
    } else {
        for field in ["httpConnectionFailed","responseStreamConnectionFailed","responseStreamDisconnected","responseTooManyFailedAttempts"] {
            if let Some(status)=detail[field]["httpStatusCode"].as_u64().filter(|n|(100..=599).contains(n)) {
                value["provider_error"]=json!({"http_status":status});
                break;
            }
        }
    }
    value
}

#[cfg(test)]
#[test]
fn typed_codex_turn_errors_keep_categories_without_raw_message_or_reset_inference() {
    let turn=|kind|json!({"status":"failed","error":{"codexErrorInfo":kind,"message":"PRIVATE","additionalDetails":"SECRET"}});
    let quota=codex_turn_failure(&turn(json!("projectSpendLimitExceeded")));
    assert_eq!(quota["provider_error"]["category"],"quota_exhausted");
    assert_eq!(quota["provider_error"]["code"],"project_spend_limit_exceeded");
    assert!(quota["provider_error"].get("retry_at").is_none());
    assert!(!quota.to_string().contains("PRIVATE"));
    let disconnected=codex_turn_failure(&turn(json!({"responseStreamDisconnected":{"httpStatusCode":502}})));
    assert_eq!(disconnected["outcome"],"unknown");
    assert_eq!(disconnected["provider_error"]["http_status"],502);
}

/// Explicit structured output only. Workspace and artifact jobs still require
/// their files. Never promote an arbitrary last chat message or a partial turn.
pub(crate) async fn structured_agent(
    p: &Invocation<'_>, args: &[&str], input: &[u8],
) -> Result<Value> {
    let (status, bytes) = p.capture_observed(args, input).await?;
    structured_result(status, &bytes)
}

fn structured_result(status: std::process::ExitStatus, bytes: &[u8]) -> Result<Value> {
    let mut turn = NativeTurn::default();
    let mut candidate = None;
    ensure!(bytes.ends_with(b"\n"), "truncated structured event");
    for line in bytes.split_inclusive(|b| *b == b'\n') {
        let event = decode(line)?;
        if event["type"] == "item.completed" && event["item"]["type"] == "agent_message" {
            ensure!(turn.started && turn.completed.is_none() && candidate.is_none(),
                    "unexpected structured message");
            candidate = Some(event["item"]["text"].as_str().context("missing structured output")?.to_owned());
        }
        turn.observe(event)?;
    }
    let mut result = turn.result(status);
    if result["outcome"] == "completed" {
        let limit = crate::resources::output_limit(super::MAX_VALUE_BYTES)?;
        let valid = candidate.filter(|s| s.len() <= limit && super::parse_unique(s).is_ok_and(|v| v.is_object()));
        match valid {
            Some(text) => result["text"] = json!(text),
            None => return Ok(crate::controller_probe::agent_failure(result, "invalid_workspace_result")),
        }
    }
    Ok(result)
}

#[cfg(test)]
#[test]
fn structured_agent_requires_complete_successful_turn() {
    use std::os::unix::process::ExitStatusExt;
    let run = |code, data: &str| structured_result(std::process::ExitStatus::from_raw(code), data.as_bytes());
    let events = |text: &str| format!("{}\n{}\n{}\n", json!({"type":"turn.started"}),
        json!({"type":"item.completed","item":{"type":"agent_message","text":text}}),
        json!({"type":"turn.completed","usage":{"input_tokens":12}}));
    let good = events(r#"{"items":[]}"#);
    assert_eq!(run(0, &good).unwrap()["text"], r#"{"items":[]}"#);
    assert!(run(256, &good).unwrap().get("text").is_none());
    assert!(run(0, good.trim_end()).is_err());
    for bad in ["not json", "[]", r#"{"a":1,"a":2}"#] {
        assert!(run(0,&events(bad)).unwrap().get("text").is_none());
    }
}
