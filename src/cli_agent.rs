//! Opt-in native workspace agent. The operator, not the controller, provisions
//! the jail root, network policy, and the installed CLI/account.
use crate::{controller_jobs::parse_unique, execution::Job, state::State};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::Command;

const JAIL: &str = "/usr/bin/nsjail";
const PROFILES: &str = "/etc/ap-runner/cli-agents";
const MAX_RESULT: usize = 64 * 1024;
const PROMPT: &str = "Read /workspace/request.json with your workspace tools. Complete that task using the instructions and output schema in that file. Write exactly one JSON object to /workspace/result.json using your workspace file tools. Do not write credentials or logs to the result. A final chat message alone is not an output.";

fn operator_file(path: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let meta = fs::metadata(&canonical)?;
    ensure!(
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
        "file is not owned by the system administrator"
    );
    for ancestor in canonical.ancestors().skip(1) {
        let meta = fs::metadata(ancestor)?;
        ensure!(
            meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "untrusted operator directory"
        );
    }
    Ok(canonical)
}

fn read_result(path: &Path) -> Result<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= MAX_RESULT as u64,
        "not a bounded regular workspace result"
    );
    let mut bytes = Vec::new();
    f.take(MAX_RESULT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_RESULT, "agent result exceeds bound");
    let text = String::from_utf8(bytes)?;
    ensure!(
        parse_unique(&text).is_ok_and(|v| v.is_object()),
        "invalid workspace JSON"
    );
    Ok(text)
}

pub(crate) async fn execute(job: &Job, schema: &Value) -> Result<Value> {
    State::validate_id(&job.provider)?;
    let profile = Path::new(PROFILES).join(format!("{}.cfg", job.provider));
    let (Ok(jail), Ok(config)) = (operator_file(Path::new(JAIL)), operator_file(&profile)) else {
        return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
    };
    // Only the pinned local profile name selects a root-owned file. A profile
    // link outside the named policy directory is not a supported deployment.
    if config != profile || unsafe { libc::geteuid() } == 0 {
        return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
    }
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
    let scratch = tempfile::Builder::new()
        .prefix("runner-agent-")
        .tempdir_in("/tmp")?;
    State::write(
        &scratch.path().join("request.json"),
        &json!({
            "input":job.input, "instructions":job.instructions, "output_schema":schema
        }),
    )?;
    let mount = format!("{}:/workspace", scratch.path().display());
    let mut cmd = Command::new(jail);
    cmd.env_clear()
        .args([
            "--config",
            config.to_str().context("invalid config path")?,
            "--mode",
            "o",
            "--cwd",
            "/workspace",
            "--bindmount",
            &mount,
            "--time_limit",
            &job.timeout.to_string(),
            "--",
            "/usr/bin/codex",
            "--ask-for-approval",
            "never",
            "exec",
            "--sandbox",
            "workspace-write",
            "--skip-git-repo-check",
            "--ephemeral",
            "--model",
            &job.model,
            "-c",
            "sandbox_workspace_write.network_access=false",
            PROMPT,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .kill_on_drop(true);
    // The lease supervisor may drop this future. Kill the owned group in
    // addition to the nsjail parent; the required jail PID namespace cleans
    // up its descendants. Never start an unsandboxed substitute.
    let mut process = crate::cli_inference::Process::start(&mut cmd)?;
    let status = tokio::time::timeout(Duration::from_secs(job.timeout), process.wait()).await;
    match status {
        Ok(Ok(status)) if status.success() => {}
        _ => anyhow::bail!("workspace agent outcome uncertain"),
    }
    drop(process);
    match read_result(&scratch.path().join("result.json")) {
        Ok(text) => Ok(json!({"outcome":"completed","text":text})),
        Err(_) => Ok(json!({"outcome":"failed","agent_error":"invalid_workspace_result"})),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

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

    #[tokio::test]
    async fn missing_operator_policy_cannot_launch_or_fall_back() {
        let job: Job = serde_json::from_value(json!({
            "provider":"missing-operator-profile","model":"fixture-model",
            "input":"Make a draft.","instructions":"","timeout":3,"max_steps":1
        }))
        .unwrap();
        let actual = execute(&job, &json!({"type":"object"})).await.unwrap();
        assert_eq!(actual["agent_error"], "managed_agent_unavailable");
        assert!(actual.get("text").is_none());
    }
}
