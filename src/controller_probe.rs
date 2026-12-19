//! Bounded, explicitly operator-pinned API inference. No autonomous work loop.
use crate::{
    controller_jobs::parse_unique,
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

const JSON_INPUT_BYTES: usize = 64 * 1024;
const JSON_INSTRUCTIONS_BYTES: usize = 8 * 1024;
const JSON_SCHEMA_BYTES: usize = 16 * 1024;
const JSON_VALUE_BYTES: usize = 64 * 1024;

impl ProbePolicy<'_> {
    pub(crate) fn cli_driver(&self) -> bool {
        crate::cli_inference::supports(self.driver)
    }

    pub fn prepare(&self, offer: &Value, lease_seconds: u64) -> Result<Job> {
        State::validate_id(self.profile)?;
        let req: Value =
            serde_json::from_str(offer["request_json"].as_str().context("missing request")?)?;
        ensure!(
            !self.cli_driver() && req["mode"] == "api_inference"
                && req["output"]["kind"] == "text"
                && req.get("workspace").is_none()
                && req.get("tool_grants").is_none()
                && req.get("tool_grant_refs").is_none()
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

    /// Prepare one pinned inference for a JSON object candidate.
    /// The controller validates the result independently of provider enforcement.
    pub fn prepare_json(&self, offer: &Value, lease_seconds: u64) -> Result<Job> {
        State::validate_id(self.profile)?;
        let encoded = offer["request_json"].as_str().context("missing request")?;
        ensure!(
            encoded.len() <= 128 * 1024,
            "encoded JSON request is too large"
        );
        let request = parse_unique(encoded).map_err(|_| anyhow::anyhow!("invalid JSON request"))?;
        let fields = request
            .as_object()
            .context("expected JSON request object")?;
        let agent = request["mode"] == "cli_agent";
        let inference_mode = if self.cli_driver() { "cli_inference" } else { "api_inference" };
        ensure!(
            fields.keys().all(|key| matches!(
                key.as_str(),
                "mode" | "provider" | "input" | "instructions" | "limits" | "output"
            ) || (agent && key == "workspace"))
                && request["output"]["kind"] == "json"
                && if agent {
                    self.driver == "codex"
                        && request["workspace"] == json!({"ref":"job-scratch","access":"read_write"})
                } else {
                    request["mode"] == inference_mode
                },
            "operator execution mode or workspace policy denied"
        );
        let provider = &request["provider"];
        ensure!(
            provider["driver"] == self.driver
                && provider["model"] == self.model
                && provider["resolution"]["type"] == "local_profile"
                && provider["resolution"]["ref"] == self.profile,
            "structured inference does not change operator provider, profile or model"
        );

        let limits = &request["limits"];
        let ms = limits["timeout_ms"].as_u64().context("missing timeout")?;
        let tokens = limits["max_output_tokens"]
            .as_u64()
            .context("missing token bound")?;
        let timeout = ms / 1000;
        ensure!(
            (1..=120).contains(&timeout)
                && ms == timeout * 1000
                && timeout.saturating_add(5) <= lease_seconds
                && (1..=8192).contains(&tokens)
                && limits["max_steps"] == 1,
            "structured inference exceeds runtime, lease or output limits"
        );
        let input = request["input"].as_str().context("missing text input")?;
        let instructions = match request.get("instructions") {
            Some(value) => value.as_str().context("invalid instructions")?,
            None => "",
        };
        ensure!(
            input.len() <= JSON_INPUT_BYTES && instructions.len() <= JSON_INSTRUCTIONS_BYTES,
            "structured inference prompt is too large"
        );
        let schema = &request["output"]["json_schema"];
        ensure!(schema.is_object(), "missing JSON schema object");
        let schema = serde_json::to_string(schema)?;
        ensure!(
            schema.len() <= JSON_SCHEMA_BYTES,
            "JSON schema is too large"
        );
        let instructions = if self.cli_driver() {
            instructions.to_owned()
        } else {
            format!(
                "{instructions}\n\nReturn exactly one JSON object, without markdown or extra text. \
                 Use this schema as the output description:\n{schema}"
            )
        };
        let job: Job = serde_json::from_value(json!({
            "provider":self.profile, "model":self.model, "input":input,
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
pub(crate) fn has_probe_start(root: &Path, id: &str) -> Result<bool> {
    uuid::Uuid::parse_str(id).context("invalid durable probe identity")?;
    Ok(State::open(root)?
        .root()
        .join(format!("probe-{id}.json"))
        .try_exists()?)
}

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
    if response["outcome"] == "completed"
        && let Some(text) = response["text"].as_str()
        && !text.is_empty()
        && text.len() <= 2048
    {
        let mut receipt = envelope(offer);
        receipt["outcome"] = json!("completed");
        receipt["result"] = json!({"text":text});
        append_observation(&mut receipt, driver, model, response);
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

/// A completed result here only means there is a parseable object candidate.
/// Schema acceptance and use of the candidate belong to the controller.
pub(crate) fn from_json_execution(
    offer: &Value,
    driver: &str,
    model: &str,
    response: &Value,
) -> Value {
    if response["outcome"] != "completed" {
        return from_execution(offer, driver, model, response);
    }
    let candidate = response["text"]
        .as_str()
        .filter(|text| text.len() <= JSON_VALUE_BYTES)
        .and_then(|text| parse_unique(text).ok())
        .filter(Value::is_object);
    let mut receipt = if let Some(value) = candidate {
        let mut receipt = envelope(offer);
        receipt["outcome"] = json!("completed");
        receipt["result"] = json!({"json_value":value});
        receipt
    } else {
        error_receipt(
            offer,
            "failed",
            "invalid_json_candidate",
            "validation",
            "operator_action",
        )
    };
    // A response that cannot be used can still have metered provider work.
    append_observation(&mut receipt, driver, model, response);
    receipt
}

fn append_observation(receipt: &mut Value, driver: &str, model: &str, response: &Value) {
    receipt["provider_driver"] = json!(driver);
    receipt["model"] = json!(
        response["meta"]["model"]
            .as_str()
            .filter(|m| !m.is_empty() && m.len() <= 256)
            .unwrap_or(model)
    );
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

#[cfg(test)]
mod structured_tests {
    use super::*;

    fn offer() -> Value {
        json!({"job_key":"fixture-a","attempt_id":"fixture-b","request_sha256":"1".repeat(64)})
    }

    #[test]
    fn strict_json_object_candidate_uses_json_value_not_text() {
        let actual = from_json_execution(
            &offer(),
            "openai-compatible",
            "fixture-model",
            &json!({
                "outcome":"completed",
                "text":" {\"category\":\"A\",\"properties\":{\"count\":3}} \n",
                "meta":{"model":"fixture-observed"},
                "usage":{"input_tokens":14,"output_tokens":9},
                "duration_ms":5
            }),
        );
        assert_eq!(actual["outcome"], "completed");
        assert_eq!(actual["model"], "fixture-observed");
        assert_eq!(
            actual["result"],
            json!({"json_value":{"category":"A","properties":{"count":3}}})
        );
        assert_eq!(
            actual["usage"],
            json!({"scope":"attempt_total","input_tokens":14,"output_tokens":9})
        );
    }

    #[test]
    fn invalid_complete_response_never_becomes_a_promotion_candidate() {
        let over = json!({"category": "a".repeat(65537)}).to_string();
        for value in [
            "null",
            "[]",
            "{}",
            "{\"properties\":{\"count\":1,\"count\":2}}",
            "json\n{\"category\":\"A\"}\n",
            "{\"category\":\"A\"}{}",
            &over,
        ] {
            let actual = from_json_execution(
                &offer(),
                "openai-compatible",
                "fixture-model",
                &json!({"outcome":"completed","text":value}),
            );
            if value == "{}" {
                assert_eq!(
                    actual["outcome"], "completed",
                    "empty object validity is controller policy"
                );
            } else {
                assert_eq!(actual["outcome"], "failed");
                assert_eq!(actual["error"]["code"], "invalid_json_candidate");
                assert!(actual.get("result").is_none());
            }
        }
    }

    #[test]
    fn uncertain_generation_does_not_publish_even_a_valid_looking_candidate() {
        let body = json!({"outcome":"unknown","text":"{\"category\":\"B\"}"});
        let result = from_json_execution(&offer(), "openai-compatible", "fixture-model", &body);
        assert_eq!(result["outcome"], "unknown");
        assert!(result.get("result").is_none());
        let body = json!({"outcome":"failed","text":"{\"category\":\"B\"}"});
        let result = from_json_execution(&offer(), "openai-compatible", "fixture-model", &body);
        assert_eq!(result["outcome"], "failed");
        assert!(result.get("result").is_none());
    }
}

#[cfg(test)]
mod cli_policy_tests {
    use super::*;

    #[test]
    fn workspace_agent_admission_is_distinct_and_fresh_only() {
        let p = ProbePolicy { profile: "pilot", driver: "codex", model: "fixture-model" };
        let mut req = json!({
            "mode":"cli_agent",
            "provider":{"driver":"codex","model":"fixture-model","resolution":{"type":"local_profile","ref":"pilot"}},
            "input":"Make a draft.",
            "workspace":{"ref":"job-scratch","access":"read_write"},
            "limits":{"timeout_ms":90000,"max_output_tokens":512,"max_steps":1},
            "output":{"kind":"json","json_schema":{"type":"object"}}
        });
        let prepare = |r: &Value| p.prepare_json(&json!({"request_json":r.to_string()}), 120);
        assert!(prepare(&req).is_ok(), "a fresh, locally pinned workspace agent is admitted");
        req["workspace"]["ref"] = json!("/tmp/shared");
        assert!(prepare(&req).is_err());
        req["workspace"]["ref"] = json!("job-scratch");
        req["input_artifacts"] = json!([]);
        assert!(prepare(&req).is_err());
        req.as_object_mut().unwrap().remove("input_artifacts");
        req["mode"] = json!("cli_inference");
        assert!(prepare(&req).is_err());
    }

    #[test]
    fn restricted_cli_admission_requires_local_profile_json_and_no_workspace() {
        let p = ProbePolicy { profile: "pilot", driver: "claude", model: "fixture-model" };
        let request = json!({
            "mode": "cli_inference",
            "provider": {"driver":"claude","model":"fixture-model",
                "resolution":{"type":"local_profile","ref":"pilot"}},
            "limits":{"timeout_ms":20000,"max_output_tokens":128,"max_steps":1},
            "input":"summarize", "output":{"kind":"json","json_schema":{"type":"object"}}
        });
        let offer = |r: &Value| json!({"request_json":r.to_string()});
        assert!(p.prepare_json(&offer(&request), 40).is_ok());
        let mut bad = request.clone();
        bad["mode"] = json!("cli_agent");
        bad["workspace"] = json!({"ref":"foreign","access":"read_write"});
        assert!(p.prepare_json(&offer(&bad), 40).is_err());
        let mut bad = request.clone();
        bad["mode"] = json!("api_inference");
        assert!(p.prepare_json(&offer(&bad), 40).is_err());
        assert!(p.prepare_json(&offer(&request), 24).is_err());
    }
}
