use super::{Invocation, Job, MAX_WIRE_BYTES, Process, Profile, completion, count, decode, optional_count};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

// Deliberately pinned to the deployed CLI and its named permission profile
// interface. Never downgrade to the legacy read-only sandbox (which can read
// the credential home). A runtime canary is required even for this version.
const ISOLATION_PROFILE: &str = "runner-inference";
pub(super) const CREDENTIAL_CANARY: &str = "/home/provider/.codex/runner-isolation-sentinel";
const ISOLATION_ARGS: &[&str] = &[
    "-c", "default_permissions=\"runner-inference\"",
    "-c", r#"permissions.runner-inference.filesystem={":minimal"="read","/workspace"="read","/home/provider"="deny","/proc"="deny"}"#,
    "-c", "permissions.runner-inference.network.enabled=false",
    "-c", "shell_environment_policy.inherit=\"none\"",
    "-c", "cli_auth_credentials_store=\"file\"",
    "-c", "history.persistence=\"none\"",
    "-c", "features.hooks=false",
    "-c", "features.plugins=false",
];

pub(super) fn approved_credential_profile(profile: &Profile) -> bool {
    profile.driver == "codex"
        && profile.version == "codex-cli 0.179.0"
        && profile.home == std::path::Path::new("/home/provider")
        && matches!(profile.executable.to_str(), Some("/usr/local/bin/codex" | "/usr/bin/codex"))
}

// Run the actual provider sandbox with the exact permission profile used by
// app-server. First prove the outer process sees the synthetic credential
// marker; then prove the sandbox can read the workspace but NOT that marker.
// No actual auth file is read, copied, logged or placed in the workspace.
pub(super) async fn prove_credential_boundary(p: &Invocation<'_>) -> Result<()> {
    ensure!(approved_credential_profile(p.profile), "unapproved credential profile");
    p.outer_can_read_canary().await?;
    std::fs::write(p.scratch.join(".runner-isolation-marker"), b"workspace")?;
    let mut args = ISOLATION_ARGS.to_vec();
    args.extend([
        "sandbox", "--permission-profile", ISOLATION_PROFILE, "--", "/bin/sh", "-c",
        "set -eu; /bin/cat /workspace/.runner-isolation-marker >/dev/null; if /bin/cat /home/provider/.codex/runner-isolation-sentinel >/dev/null 2>&1; then exit 31; fi; if /bin/cat /proc/self/status >/dev/null 2>&1; then exit 32; fi; if /bin/cat /proc/1/environ >/dev/null 2>&1; then exit 33; fi",
    ]);
    p.capture(&args, b"").await?;
    Ok(())
}

fn verified_thread_profile(start: &Value, managed: bool) -> bool {
    !managed || start["activePermissionProfile"]["id"] == ISOLATION_PROFILE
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
        let mut cmd = p.command()?;
        if p.is_managed() {
            cmd.args(ISOLATION_ARGS);
        }
        cmd.args(["app-server", "--listen", "stdio://"]);
        let mut process = Process::start(&mut cmd)?;
        let input = process.child.stdin.take().context("missing CLI stdin")?;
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
                    )
                ),
                "unexpected app-server notification before inference"
            );
        }
    }
}

async fn verified_rpc(p: &Invocation<'_>) -> Result<Rpc> {
    let mut rpc = Rpc::open(p)?;
    rpc.call(
        "initialize",
        json!({"clientInfo":{"name":"runner","version":"0.1.0"},
        "capabilities":{"experimentalApi":true}}),
    )
    .await?;
    rpc.send(json!({"method":"initialized"})).await?;
    let account = rpc
        .call("account/read", json!({"refreshToken":false}))
        .await?;
    ensure!(
        account["account"]["type"] == "chatgpt",
        "app-server does not have a ChatGPT session"
    );
    Ok(rpc)
}

pub(crate) async fn check_account(p: &Invocation<'_>) -> Result<()> {
    verified_rpc(p).await.map(|_| ())
}

pub(super) async fn codex(
    p: &Invocation<'_>,
    job: &Job,
    schema: &Value,
    prompt: &str,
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
        "model":job.model,"modelProvider":"openai","cwd":cwd,
        "approvalPolicy":"never","sandbox":"read-only","ephemeral":true,
        "runtimeWorkspaceRoots":[],"environments":[],"dynamicTools":[],
        "selectedCapabilityRoots":[],"config":config
    });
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
    ensure!(
        verified_thread_profile(&start, p.is_managed())
            && start["model"] == job.model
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
    let id = rpc
        .request(
            "turn/start",
            json!({"threadId":thread_id,"input":[
        {"type":"text","text":prompt,"text_elements":[]}
    ],"outputSchema":schema}),
        )
        .await?;
    let mut reply_turn: Option<String> = None;
    let mut observed_turn: Option<String> = None;
    let mut complete = false;
    let mut answer: Option<String> = None;
    let mut usage: Option<Value> = None;
    while !(reply_turn.is_some() && complete && answer.is_some() && usage.is_some()) {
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
                        ensure!(
                            !complete && params["turn"]["status"] == "completed",
                            "CLI turn was not completed"
                        );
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
            | "deprecationNotice" => {}
            _ => anyhow::bail!("unsupported app-server notification"),
        }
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
        &job.model,
    )
}

#[cfg(test)]
mod credential_tests {
    use super::*;

    #[test]
    fn effective_profile_must_be_confirmed_and_no_legacy_fallback() {
        assert!(!verified_thread_profile(&json!({"sandbox":{"type":"readOnly"}}), true));
        assert!(!verified_thread_profile(&json!({"activePermissionProfile":{"id":":workspace"}}), true));
        assert!(verified_thread_profile(&json!({"activePermissionProfile":{"id":ISOLATION_PROFILE}}), true));
        assert!(ISOLATION_ARGS.iter().any(|arg| arg.contains(r#""/home/provider"="deny""#)));
        assert!(ISOLATION_ARGS.iter().any(|arg| arg.contains(r#""/proc"="deny""#)));
    }

    #[test]
    fn version_home_and_binary_are_pinned() {
        let mut profile = Profile {
            driver: "codex".into(),
            executable: "/usr/local/bin/codex".into(),
            home: "/home/provider".into(),
            version: "codex-cli 0.179.0".into(),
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
        };
        let scratch = tempfile::tempdir().unwrap();
        let invocation = Invocation::with_jail(jail, &profile, scratch.path(), &job).unwrap();
        super::super::preflight(&invocation).await.unwrap();
    }
}
