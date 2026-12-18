//! Bounded, explicitly operator-pinned API text probe. Not the production work loop.
use crate::{
    execution::{Job, Provider},
    state::State,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

pub struct ProbePolicy<'a> {
    pub profile: &'a str,
    pub driver: &'a str,
    pub model: &'a str,
}

impl ProbePolicy<'_> {
    pub fn prepare(&self, offer: &Value, lease_seconds: u64) -> Result<Job> {
        State::validate_id(self.profile)?;
        let req: Value =
            serde_json::from_str(offer["request_json"].as_str().context("missing request")?)?;
        ensure!(
            req["mode"] == "api_inference"
                && req["output"]["kind"] == "text"
                && req.get("workspace").is_none()
                && req.get("tool_grants").is_none()
                && req.get("input_artifacts").is_none(),
            "probe accepts only API text without tools or files"
        );
        let provider = &req["provider"];
        ensure!(
            provider["driver"] == self.driver
                && provider["model"] == self.model
                && provider["resolution"]["type"] == "local_profile"
                && provider["resolution"]["ref"] == self.profile,
            "probe does not change operator provider, profile or model"
        );
        let limits = &req["limits"];
        let ms = limits["timeout_ms"].as_u64().context("missing timeout")?;
        let tokens = limits["max_output_tokens"]
            .as_u64()
            .context("missing token bound")?;
        let timeout = ms / 1000;
        ensure!(
            (1..=15).contains(&timeout)
                && ms == timeout * 1000
                && timeout.saturating_add(5) <= lease_seconds
                && (1..=128).contains(&tokens)
                && limits["max_steps"] == 1,
            "probe exceeds runtime, lease or output limits"
        );
        let input = req["input"].as_str().context("missing text input")?;
        let instructions = req["instructions"].as_str().unwrap_or("");
        ensure!(
            input.len() <= 2048 && instructions.len() <= 2048,
            "probe prompt is too large"
        );
        let job: Job = serde_json::from_value(json!({
            "provider": self.profile, "model": self.model, "input":input,
            "instructions":instructions, "timeout":timeout, "max_steps":1, "max_tokens":tokens,
        }))?;
        job.validate()?;
        Ok(job)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum RestartState {
    New,
    Uncertain,
}

/// A persisted start is never assumed to mean a call was not made.
pub fn reserve_probe(root: &Path, id: &str) -> Result<RestartState> {
    let state = State::open(root)?;
    uuid::Uuid::parse_str(id).context("invalid durable probe identity")?;
    let _guard = state.lock(&format!("probe-{id}"))?;
    let marker = state.root().join(format!("probe-{id}.json"));
    if marker.try_exists()? {
        return Ok(RestartState::Uncertain);
    }
    State::write(&marker, &json!({"state":"started"}))?;
    Ok(RestartState::New)
}

fn config_for(state: &State, job: &Job, driver: &str) -> Result<(std::path::PathBuf, Provider)> {
    let path = state.path("providers", &job.provider)?;
    let profile: Provider = State::read(&path)?;
    ensure!(
        profile.driver == driver,
        "operator profile driver does not match probe"
    );
    Ok((path, profile))
}

pub(crate) async fn execute_once(root: &Path, id: &str, job: &Job, driver: &str) -> Result<Value> {
    let state = State::open(root)?;
    let (profile_path, profile) = config_for(&state, job, driver)?;
    ensure!(
        profile.key.is_none() || profile.key_env.is_none(),
        "ambiguous operator profile"
    );
    let key = if let Some(name) = profile.key_env.as_deref() {
        ensure!(
            name.len() <= 128
                && !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                && !name.starts_with("RUNNER_")
                && !name.starts_with("LD_")
                && !name.starts_with("DYLD_")
                && !matches!(name, "PATH" | "HOME" | "LANG" | "BASH_ENV" | "ENV"),
            "invalid profile credential name"
        );
        Some((
            name,
            std::env::var_os(name).context("profile credential unavailable")?,
        ))
    } else {
        None
    };
    let source = state.root().join(format!("probe-input-{id}.json"));
    let result = state.root().join(format!("probe-result-{id}.json"));
    State::write(&source, job)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .env_clear()
        .env("RUNNER_PROVIDER_CONFIG", profile_path)
        .arg("execute-job")
        .arg("--job")
        .arg(&source)
        .arg("--result")
        .arg(&result)
        .current_dir(state.root())
        .kill_on_drop(true)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some((name, value)) = key {
        command.env(name, value);
    }
    let status = tokio::time::timeout(Duration::from_secs(job.timeout), command.status()).await;
    let value = match status {
        Ok(Ok(exit)) if exit.success() => State::read(&result),
        _ => Err(anyhow::anyhow!("API execution outcome is uncertain")),
    };
    let _ = std::fs::remove_file(source);
    let _ = std::fs::remove_file(result);
    value
}

pub(crate) fn from_execution(offer: &Value, driver: &str, model: &str, response: &Value) -> Value {
    let mut receipt = envelope(offer);
    if response["outcome"] == "completed"
        && let Some(text) = response["text"].as_str()
        && !text.is_empty()
        && text.len() <= 2048
    {
        receipt["outcome"] = json!("completed");
        receipt["provider_driver"] = json!(driver);
        receipt["model"] = json!(
            response["meta"]["model"]
                .as_str()
                .filter(|m| !m.is_empty() && m.len() <= 256)
                .unwrap_or(model)
        );
        receipt["result"] = json!({"text":text});
        if let Some(ms) = response["duration_ms"].as_u64() {
            receipt["duration_ms"] = json!(ms.min(9_007_199_254_740_991));
        }
        let mut usage = json!({"scope":"attempt_total"});
        for (source, field) in [
            ("input_tokens", "input_tokens"),
            ("output_tokens", "output_tokens"),
            ("cache_read_input_tokens", "cached_input_tokens"),
            ("cache_write_input_tokens", "cache_write_input_tokens"),
            ("reasoning_tokens", "reasoning_tokens"),
        ] {
            if let Some(value) = response["usage"][source]
                .as_u64()
                .filter(|v| *v <= 9_007_199_254_740_991)
            {
                usage[field] = json!(value);
            }
        }
        if usage.as_object().is_some_and(|m| m.len() > 1) {
            receipt["usage"] = usage;
        }
        return receipt;
    }
    if response["outcome"] == "failed" {
        return error_receipt(
            offer,
            "failed",
            "incomplete_generation",
            "provider",
            "operator_action",
        );
    }
    error_receipt(
        offer,
        "unknown",
        "worker_outcome_uncertain",
        "outcome_uncertain",
        "unknown",
    )
}

fn envelope(offer: &Value) -> Value {
    json!({"version":1,"type":"job_receipt","job_key":offer["job_key"],
        "attempt_id":offer["attempt_id"],"request_sha256":offer["request_sha256"],
        "receipt_id":uuid::Uuid::new_v4().to_string()})
}

pub(crate) fn error_receipt(
    offer: &Value,
    outcome: &str,
    code: &str,
    category: &str,
    recovery: &str,
) -> Value {
    let mut receipt = envelope(offer);
    receipt["outcome"] = json!(outcome);
    receipt["error"] = json!({"code":code,"category":category,"recovery":recovery});
    receipt
}

/// Private durable lease ticket. Never log the proof or offer.
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct PendingProbe {
    registration_id: String,
    pub offer: Value,
    pub lease_token: String,
    pub lease_expires_at: u64,
}

pub struct ProbeOutbox(State);

impl ProbeOutbox {
    pub fn open(root: &Path) -> Result<Self> {
        Ok(Self(State::open(root)?))
    }

    fn path(&self, alias: &str) -> Result<std::path::PathBuf> {
        State::validate_id(alias)?;
        ensure!(alias.len() <= 64, "invalid binding alias");
        Ok(self.0.root().join(format!("probe-outbox-{alias}.json")))
    }

    // The caller must hold its binding probe-run lock over load/send/clear.
    pub fn load(&self, alias: &str, registration_id: &str) -> Result<Option<PendingProbe>> {
        let path = self.path(alias)?;
        if !path.try_exists()? {
            return Ok(None);
        }
        let pending: PendingProbe = State::read(&path)?;
        ensure!(
            pending.registration_id == registration_id,
            "pending probe belongs to a different registration"
        );
        Ok(Some(pending))
    }

    pub fn save(
        &self,
        alias: &str,
        registration_id: &str,
        offer: &Value,
        lease_token: &str,
        lease_expires_at: u64,
    ) -> Result<()> {
        let path = self.path(alias)?;
        State::validate_id(registration_id)?;
        ensure!(!path.try_exists()?, "probe outbox already has pending work");
        State::write(
            &path,
            &PendingProbe {
                registration_id: registration_id.to_owned(),
                offer: offer.clone(),
                lease_token: lease_token.to_owned(),
                lease_expires_at,
            },
        )
    }

    pub fn clear(&self, alias: &str) -> Result<()> {
        std::fs::remove_file(self.path(alias)?)?;
        std::fs::File::open(self.0.root())?.sync_all()?;
        Ok(())
    }
}
