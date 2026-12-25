//! Bounded, explicitly operator-pinned API inference. No autonomous work loop.
use crate::{
    controller_jobs::parse_unique,
    execution::{Job, Provider, MAX_JOB_SECONDS},
    state::State,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{path::Path, process::Stdio};
use tokio::io::AsyncWriteExt;

#[derive(serde::Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProbePolicy<'a> {
    pub profile: &'a str,
    pub driver: &'a str,
    pub model: &'a str,
}

/// Select the exact locally approved tuple; the wire cannot supply new policy.
pub fn select_policy<'a>(policies: &[ProbePolicy<'a>], request: &'a Value) -> Option<ProbePolicy<'a>> {
    let provider = &request["provider"];
    if provider["resolution"]["type"] != "local_profile" { return None; }
    let model = provider["model"].as_str()?;
    if model.is_empty() || model.len() > 256 || model.chars().any(char::is_control) || model == "*" { return None; }
    policies.iter().find(|policy| provider["driver"] == policy.driver
        && (provider["model"] == policy.model || policy.model == "*") && provider["resolution"]["ref"] == policy.profile)
        .map(|policy| ProbePolicy { profile: policy.profile, driver: policy.driver, model })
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
        self.prepare_json_policy(offer, lease_seconds, 120, false)
    }

    /// A supervised job has an independent operator deadline. A live initial
    /// lease and continued authenticated renewals are still mandatory.
    pub fn prepare_renewable_json(&self, offer: &Value, lease_seconds: u64, max_seconds: u64) -> Result<Job> {
        self.prepare_json_policy(offer, lease_seconds, max_seconds, true)
    }

    fn prepare_json_policy(&self, offer: &Value, lease_seconds: u64, max_seconds: u64, renewable: bool) -> Result<Job> {
        State::validate_id(self.profile)?;
        ensure!((1..=MAX_JOB_SECONDS).contains(&max_seconds), "invalid operator deadline");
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
                    crate::cli_agent::supports(self.driver)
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
            (1..=max_seconds).contains(&timeout)
                && ms == timeout * 1000
                && (if renewable { lease_seconds > 5 } else { timeout.saturating_add(5) <= lease_seconds })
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

#[cfg(test)]
mod api_jail_tests {
    use super::*;

    #[tokio::test]
    async fn remote_api_stops_before_provider_configuration_when_no_jail_exists() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("private");
        let job: Job = serde_json::from_value(json!({
            "provider":format!("missing-{}", uuid::Uuid::new_v4()),
            "model":"fixture-model",
            "instructions":"",
            "input":"Classify.",
            "timeout":3,
            "max_steps":1
        })).unwrap();
        let value = execute_once(&state, &job, "openai-compatible").await.unwrap();
        assert_eq!(value["agent_error"], "managed_agent_unavailable");
        assert!(!state.exists(), "absence of a managed profile must not stage or start a job");
    }
}

pub(crate) fn config_for(state: &State, name: &str, driver: &str) -> Result<Provider> {
    let path = state.path("providers", name)?;
    let mut profile: Provider = State::read(&path)?;
    ensure!(profile.driver == driver, "operator profile driver does not match probe");
    ensure!(profile.key.is_none() || profile.key_env.is_none(), "ambiguous operator profile");
    if let Some(name) = profile.key_env.take() {
        ensure!(
            name.len() <= 128
                && !name.is_empty()
                && name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
                && !name.starts_with("RUNNER_")
                && !name.starts_with("LD_")
                && !name.starts_with("DYLD_")
                && !matches!(name.as_str(), "PATH" | "HOME" | "LANG" | "BASH_ENV" | "ENV"),
            "invalid profile credential name"
        );
        profile.key = Some(std::env::var(name).context("profile credential unavailable")?);
    }
    ensure!(profile.key.as_ref().is_none_or(|value| !value.is_empty()), "empty provider credential");
    Ok(profile)
}

pub(crate) async fn execute_once(root: &Path, job: &Job, driver: &str) -> Result<Value> {

    let Some(mut jail) = crate::managed_jail::prepare(&job.provider, job.timeout, "/runner-output", crate::managed_network::Route::Api).await? else {
        return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
    };
    let state = State::open(root)?;
    let profile = config_for(&state, &job.provider, driver)?;

    // Only these two private per-job directories cross the boundary. No
    // controller binding, outbox, address book, state or inherited environment.
    let scratch = crate::managed_jail::private_scratch("runner-api-")?;
    let input = scratch.path().join("input");
    let output = scratch.path().join("output");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(&input)?;
    std::fs::DirBuilder::new().mode(0o700).create(&output)?;
    State::write(&input.join("job.json"), job)?;
    let credential = serde_json::to_vec(&profile)?;
    ensure!(credential.len() <= crate::execution::MAX_MANAGED_PROFILE_BYTES,
            "managed provider configuration too large");
    jail.bind_ro(&std::env::current_exe()?, "/runner-bin")?;
    jail.bind_ro(&input, "/runner-input")?;
    jail.bind_rw(&output, "/runner-output")?;
    jail.set_env("RUNNER_PROVIDER_STDIN", "1")?;
    let mut command = jail.command(Path::new("/runner-bin"));
    command.stdin(Stdio::piped()).args(["execute-job", "--job", "/runner-input/job.json", "--result", "/runner-output/result.json"]);
    let mut process = crate::managed_jail::Process::start(&mut command)?;
    let mut stdin = process.take_stdin().context("isolated worker stdin unavailable")?;
    stdin.write_all(&credential).await?;
    stdin.shutdown().await?;
    drop(stdin);
    ensure!(process.wait().await?.success(), "API execution outcome is uncertain");
    drop(process);
    let result = crate::managed_jail::read_result(&output.join("result.json"), 1024 * 1024)?;
    let value = parse_unique(&result).map_err(|_| anyhow::anyhow!("invalid jailed API result"))?;
    ensure!(value.is_object(), "invalid jailed API result");
    Ok(value)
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scope_denied: bool,
}

pub struct ProbeOutbox(std::path::PathBuf);

impl ProbeOutbox {
    pub fn open(root: &Path) -> Result<Self> {
        Ok(Self(State::open(root)?.root().to_owned()))
    }

    /// Slot zero of a legacy registration uses its original durable outbox.
    /// Other slots and replacement registrations use disjoint private state.
    pub(crate) fn for_slot(root: &Path, alias: &str, registration_id: &str,
        incarnation: Option<&str>, slot: usize) -> Result<Self> {
        State::validate_id(alias)?;
        State::validate_id(registration_id)?;
        if slot == 0 && incarnation.is_none() {
            return Self::open(root);
        }
        let incarnation = incarnation.unwrap_or("initial");
        State::validate_id(incarnation)?;
        let mut path = root.to_owned();
        for component in ["controller-outboxes", alias, incarnation, registration_id, &format!("slot-{slot}")] {
            use std::{fs, os::unix::fs::{DirBuilderExt, PermissionsExt}};
            path.push(component);
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => fs::File::open(path.parent().context("missing outbox parent")?)?.sync_all()?,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            let metadata = fs::symlink_metadata(&path)?;
            ensure!(metadata.is_dir() && !metadata.file_type().is_symlink() && metadata.permissions().mode() & 0o077 == 0,
                "invalid controller outbox directory");
        }
        Ok(Self(path))
    }

    pub(crate) fn pending_slots(root: &Path, alias: &str, registration_id: &str,
        incarnation: Option<&str>) -> Result<Vec<usize>> {
        State::validate_id(alias)?;
        State::validate_id(registration_id)?;
        let mut slots = Vec::new();
        if incarnation.is_none() && Self::open(root)?.load(alias, registration_id)?.is_some() {
            slots.push(0);
        }
        let binding = root.join("controller-outboxes").join(alias).join(incarnation.unwrap_or("initial")).join(registration_id);
        if binding.try_exists()? {
            for entry in std::fs::read_dir(binding)? {
                let entry = entry?;
                if let Some(slot) = entry.file_name().to_str().and_then(|n| n.strip_prefix("slot-")).and_then(|n| n.parse::<usize>().ok()) {
                    if slot < 256 && Self::for_slot(root, alias, registration_id, incarnation, slot)?.load(alias, registration_id)?.is_some() {
                        slots.push(slot);
                    }
                }
            }
        }
        slots.sort_unstable();
        slots.dedup();
        Ok(slots)
    }

    fn path(&self, alias: &str) -> Result<std::path::PathBuf> {
        State::validate_id(alias)?;
        ensure!(alias.len() <= 64, "invalid binding alias");
        Ok(self.0.join(format!("probe-outbox-{alias}.json")))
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
        self.save_scoped(alias, registration_id, offer, lease_token, lease_expires_at, false)
    }

    pub(crate) fn save_scoped(&self, alias: &str, registration_id: &str, offer: &Value,
        lease_token: &str, lease_expires_at: u64, scope_denied: bool) -> Result<()> {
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
                scope_denied,
            },
        )
    }

    /// A terminal rejection never becomes an acknowledged receipt. Persist
    /// the delivery disposition without the lease secret, retain the existing
    /// durable receipt, and allow the next independent claim.
    pub(crate) fn reject(&self, alias: &str, id: &str, receipt_id: &str, status: u16) -> Result<()> {
        State::validate_id(alias)?;
        uuid::Uuid::parse_str(id).context("invalid durable job ID")?;
        ensure!(matches!(status, 409 | 410), "not a terminal receipt rejection");
        let marker = self.0.join(format!("probe-rejected-{alias}-{id}.json"));
        State::write(&marker, &json!({"receipt_id":receipt_id,"http_status":status,"accepted":false}))?;
        self.clear(alias)
    }

    pub fn clear(&self, alias: &str) -> Result<()> {
        std::fs::remove_file(self.path(alias)?)?;
        std::fs::File::open(&self.0)?.sync_all()?;
        Ok(())
    }
}

#[cfg(test)]
mod structured_tests {
    use super::*;

    #[test]
    fn replacement_incarnation_cannot_load_older_slot_or_lease() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("private");
        State::open(&root).unwrap();
        let old = ProbeOutbox::for_slot(&root,"alias","same-registration",Some("old"),3).unwrap();
        old.save("alias","same-registration",&offer(),"old-secret-proof",1000).unwrap();
        assert_eq!(ProbeOutbox::pending_slots(&root,"alias","same-registration",Some("old")).unwrap(),vec![3]);
        assert!(ProbeOutbox::pending_slots(&root,"alias","same-registration",Some("new")).unwrap().is_empty());
        let new = ProbeOutbox::for_slot(&root,"alias","same-registration",Some("new"),3).unwrap();
        assert!(new.load("alias","same-registration").unwrap().is_none());
        assert_eq!(old.load("alias","same-registration").unwrap().unwrap().lease_token,"old-secret-proof");
    }

    fn offer() -> Value {
        json!({"job_key":"fixture-a","attempt_id":"fixture-b","request_sha256":"1".repeat(64)})
    }

    #[test]
    fn terminal_rejection_preserves_disposition_and_releases_only_its_ticket() {
        let temp = tempfile::tempdir().unwrap();
        let state = temp.path().join("state");
        let outbox = ProbeOutbox::open(&state).unwrap();
        outbox.save("alpha", "registration", &offer(), "secret-proof", 1).unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        assert!(outbox.reject("alpha", &id, "receipt-1", 503).is_err());
        assert!(outbox.load("alpha", "registration").unwrap().is_some());
        outbox.reject("alpha", &id, "receipt-1", 409).unwrap();
        assert!(outbox.load("alpha", "registration").unwrap().is_none());
        let record: Value = State::read(&state.join(format!("probe-rejected-alpha-{id}.json"))).unwrap();
        assert_eq!(record, json!({"receipt_id":"receipt-1","http_status":409,"accepted":false}));
        assert!(!record.to_string().contains("secret-proof"));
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
    fn controller_job_offers_preserve_the_wire_and_receipt() {
        let offers: Vec<Value> = serde_json::from_str(include_str!(
            "../tests/fixtures/controller_job_offers.json"
        )).unwrap();
        for offer in offers {
            let descriptor: Value = serde_json::from_str(offer["request_json"].as_str().unwrap()).unwrap();
            let driver = descriptor["provider"]["driver"].as_str().unwrap();
            let policy = ProbePolicy { driver, model: "fixture-model", profile: "fixture-json" };
            assert!(policy.prepare_json(&offer, 64).is_err());
            let job = policy.prepare_json(&offer, 150).unwrap();
            assert_eq!(job.timeout, 60);
            assert_eq!(job.max_tokens, Some(2048));
            assert!(job.input.contains("Sample request"));
            assert!(!job.input.contains("internal_note"));

            let response = json!({"outcome":"completed", "text":r#"{"summary":"synthetic"}"#});
            let receipt = from_json_execution(&offer, driver, policy.model, &response);
            assert_eq!(receipt["request_sha256"], offer["request_sha256"]);
            assert_eq!(receipt["attempt_id"], offer["attempt_id"]);
            assert_eq!(receipt["result"], json!({"json_value":{"summary":"synthetic"}}));
        }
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
    fn workspace_admission_accepts_supported_driver_selectors_but_not_unknown_driver() {
        for (driver, accepted) in [("codex", true), ("claude", true), ("agy", true), ("unknown", false)] {
            let p = ProbePolicy { profile:"pilot", driver, model:"fixture-model" };
            let req = json!({
                "mode":"cli_agent",
                "provider":{"driver":driver,"model":"fixture-model","resolution":{"type":"local_profile","ref":"pilot"}},
                "input":"Make a draft.",
                "workspace":{"ref":"job-scratch","access":"read_write"},
                "limits":{"timeout_ms":90000,"max_output_tokens":512,"max_steps":1},
                "output":{"kind":"json","json_schema":{"type":"object"}}
            });
            assert_eq!(p.prepare_json(&json!({"request_json":req.to_string()}),120).is_ok(),accepted,"{driver}");
        }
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
