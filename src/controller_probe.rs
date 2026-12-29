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
    // Null means native CLI default, not a model ID. Only an explicit
    // wildcard grant can authorize an unpinned choice. Direct Claude/AGY
    // profiles are narrowed to their verified concrete models at admission.
    let model = match provider.get("model")? {
        Value::Null if matches!(request["mode"].as_str(), Some("cli_agent" | "cli_inference"))
            && matches!(provider["driver"].as_str(), Some("codex" | "claude")) => "",
        Value::String(model) if !model.trim().is_empty() && model.len() <= 256
            && !model.chars().any(char::is_control) && !matches!(model.as_str(), "*" | "default") => model,
        _ => return None,
    };
    let resolution=&provider["resolution"];
    let mut matching=policies.iter().filter(|policy| provider["driver"]==policy.driver
        && (policy.model=="*" || (!model.is_empty() && model==policy.model)) && match resolution["type"].as_str() {
            Some("local_profile")=>resolution["ref"]==policy.profile,
            Some("lease_reference")=>request["mode"]=="api_inference" && !policy.cli_driver()
                && resolution.get("profile").is_none_or(|p|p==policy.profile),
            _=>false,
        });
    let selected=matching.next()?;
    if resolution["type"]=="lease_reference" && matching.next().is_some() { return None; }
    Some(ProbePolicy{profile:selected.profile,driver:selected.driver,model})
}

/// Keep the short v1 registration probe compatible with controllers that
/// have not implemented renewable execution. Larger text jobs use a lease.
pub(crate) fn legacy_text_probe(request:&Value)->bool {
    let limits=&request["limits"];
    request["mode"]=="api_inference" && request["provider"]["resolution"]["type"]=="local_profile"
        && request.get("tool_grant_refs").is_none() && request.get("input_artifacts").is_none()
        && request.get("workspace").is_none() && request["receipt_details"]!=true && request["output"]["kind"]=="text"
        && limits["timeout_ms"].as_u64().is_some_and(|n|(1000..=15000).contains(&n) && n%1000==0)
        && limits["max_output_tokens"].as_u64().is_some_and(|n|(1..=128).contains(&n))
        && limits["max_steps"]==1 && request["input"].as_str().is_some_and(|s|s.len()<=2048)
        && request.get("instructions").is_none_or(|v|v.as_str().is_some_and(|s|s.len()<=2048))
}
pub(crate) fn text_schema()->Value {
    json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false})
}
/// Native/restricted CLI adapters use the existing JSON output guarantee.
pub(crate) fn unwrap_cli_text(mut response:Value)->Value {
    if response["outcome"]!="completed" { return response; }
    let text=response["text"].as_str().and_then(|s|parse_unique(s).ok()).and_then(|v|
        v.as_object().filter(|m|m.len()==1).and_then(|m|m.get("text").and_then(Value::as_str)).map(str::to_owned));
    match text.filter(|s|!s.is_empty() && s.len()<=JSON_VALUE_BYTES) {
        Some(text)=>{response["text"]=json!(text);response},
        None=>agent_failure(response, "invalid_workspace_result"),
    }
}

/// Preserve only the observed metadata when a completed candidate fails
/// validation, artifact delivery or bridge evidence requirements.
pub(crate) fn agent_failure(response:Value, code:&str)->Value {
    let mut failure=json!({"outcome":"failed","agent_error":code});
    for key in ["meta","usage","duration_ms","exit_code"] {
        if let Some(value)=response.get(key) { failure[key]=value.clone(); }
    }
    failure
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
        let remote_tools = !agent && !self.cli_driver() && renewable
            && request.get("tool_grant_refs").and_then(Value::as_array).is_some_and(|v| !v.is_empty());
        let lease_credential = !agent && !self.cli_driver() && renewable
            && request["provider"]["resolution"]["type"]=="lease_reference";
        let inference_mode = if self.cli_driver() { "cli_inference" } else { "api_inference" };
        ensure!(
            fields.keys().all(|key| matches!(
                key.as_str(),
                "mode" | "provider" | "input" | "instructions" | "limits" | "output"
            ) || (agent && key == "workspace") || (renewable && key == "input_artifacts")
                || ((agent || !self.cli_driver()) && renewable && key == "tool_grant_refs")
                || (renewable && key=="receipt_details"))
                && (request["output"]["kind"] == "json" || (agent && renewable && request["output"]["kind"] == "artifacts")
                    || (renewable && request["output"]["kind"] == "text"))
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
                && ((self.model.is_empty() && self.cli_driver() && provider.get("model") == Some(&Value::Null))
                    || (!self.model.is_empty() && provider["model"] == self.model))
                && ((provider["resolution"]["type"] == "local_profile"
                    && provider["resolution"]["ref"] == self.profile)
                    || (lease_credential && provider["resolution"].get("profile").is_none_or(|p|p==self.profile))),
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
                && (limits["max_steps"] == 1 || (remote_tools && limits["max_steps"].as_u64().is_some_and(|v|(1..=100).contains(&v)))),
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
        let schema = if renewable && request["output"]["kind"] == "text" { text_schema() }
        else if request["output"]["kind"] == "artifacts" {
            // Ledger validates the full declaration; enforce this separately for direct callers.
            ensure!(agent && renewable && request["output"]["artifact_paths"].as_array().is_some_and(|paths|
                !paths.is_empty() && paths.len() <= 256 && paths.iter().all(|p| p.as_str().is_some_and(crate::artifact_transfer::path_ok))),
                "invalid artifact output declaration");
            json!({"type":"object"})
        } else { request["output"]["json_schema"].clone() };
        ensure!(schema.is_object(), "missing JSON schema object");
        let schema = serde_json::to_string(&schema)?;
        ensure!(
            schema.len() <= JSON_SCHEMA_BYTES,
            "JSON schema is too large"
        );
        let instructions = if self.cli_driver() || request["output"]["kind"] == "text" {
            instructions.to_owned()
        } else {
            format!(
                "{instructions}\n\nReturn exactly one JSON object, without markdown or extra text. \
                 Use this schema as the output description:\n{schema}"
            )
        };
        let job: Job = serde_json::from_value(json!({
            "provider":self.profile, "model":self.model, "input":input,
            "instructions":instructions, "timeout":timeout, "max_steps":limits["max_steps"], "max_tokens":tokens,
        }))?;
        if self.cli_driver() { job.validate_native()?; } else { job.validate()?; }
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

    #[test]
    fn lease_resolution_never_accepts_remote_endpoints_or_unapproved_profile() {
        let local=|| serde_json::from_value::<Provider>(json!({"driver":"openai-compatible",
            "url":"https://models.example.invalid/","allow_lease_credentials":true})).unwrap();
        let mut response=json!({"version":1,"credential_ref":"ref-a","key":"synthetic-secret","expires_at":200});
        let profile=resolve_lease_profile(local(),&response,"ref-a",100,90).unwrap();
        assert_eq!(profile.url.as_deref(),Some("https://models.example.invalid/"));
        assert_eq!(profile.key.as_deref(),Some("synthetic-secret"));
        assert!(!profile.allow_lease_credentials);
        assert!(resolve_lease_profile(local(),&response,"ref-b",100,90).is_err());
        assert!(resolve_lease_profile(local(),&response,"ref-a",100,101).is_err());
        response["url"]=json!("http://untrusted.invalid");
        assert!(resolve_lease_profile(local(),&response,"ref-a",100,90).is_err());
        response.as_object_mut().unwrap().remove("url");
        let mut unapproved=local();unapproved.allow_lease_credentials=false;
        assert!(resolve_lease_profile(unapproved,&response,"ref-a",100,90).is_err());
    }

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
    ensure!(!profile.allow_lease_credentials, "lease-only profile requires a lease reference");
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

pub(crate) fn lease_profile(state:&State, name:&str, driver:&str)->Result<Provider> {
    let provider:Provider=State::read(&state.path("providers",name)?)?;
    ensure!(provider.driver==driver && provider.allow_lease_credentials && provider.key.is_none()
        && provider.key_env.is_none(), "lease credential resolution is not operator approved");
    Ok(provider)
}

/// Only the secret comes from the controller. The approved local profile
/// controls provider, endpoint and options; never accept remote endpoint data.
pub(crate) fn resolve_lease_profile(mut provider:Provider, response:&Value, reference:&str,
    now:u64, timeout:u64)->Result<Provider> {
    ensure!(provider.allow_lease_credentials && provider.key.is_none() && provider.key_env.is_none(),
        "invalid local credential policy");
    ensure!(response.as_object().is_some_and(|m|m.len()==4) && response["version"]==1
        && response["credential_ref"]==reference
        && response["expires_at"].as_u64().is_some_and(|v|v>=now.saturating_add(timeout)),
        "invalid or insufficiently scoped lease credential response");
    let secret=response["key"].as_str().filter(|key|!key.is_empty() && key.len()<=32*1024
        && !key.chars().any(char::is_control)).context("invalid lease credential")?;
    provider.key=Some(secret.to_owned());
    provider.allow_lease_credentials=false;
    Ok(provider)
}

pub(crate) async fn execute_once(root: &Path, job: &Job, driver: &str) -> Result<Value> {
    execute_api(root, job, driver, None, None).await
}

pub(crate) async fn execute_api(root: &Path, job: &Job, driver: &str, bridge_dir:Option<&Path>, resolved:Option<Provider>) -> Result<Value> {
    execute_api_inputs(root, job, driver, bridge_dir, resolved, None).await
}

pub(crate) async fn execute_api_inputs(root: &Path, job: &Job, driver: &str, bridge_dir:Option<&Path>, resolved:Option<Provider>, attachments:Option<(&Path, &[crate::artifact_transfer::Manifest])>) -> Result<Value> {
    let Some(mut jail) = crate::managed_jail::prepare(&job.provider, job.timeout, "/runner-output", crate::managed_network::Route::Api).await? else {
        return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
    };
    let state = State::open(root)?;
    let profile = match resolved {
        Some(profile) => { ensure!(profile.driver==driver && !profile.allow_lease_credentials && profile.key.is_some() && profile.key_env.is_none(),"invalid resolved API credential"); profile },
        None => config_for(&state, &job.provider, driver)?,
    };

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
    if let Some((path, manifests)) = attachments {
        State::write(&input.join("attachments.json"), &manifests)?;
        jail.bind_ro(path, "/workspace/input")?;
        jail.set_env("RUNNER_ATTACHMENTS", "/runner-input/attachments.json")?;
        jail.set_env("RUNNER_ATTACHMENT_ROOT", "/workspace/input")?;
        jail.set_env("RUNNER_ATTACHMENT_DRIVER", driver)?;
    }
    jail.bind_ro(&input, "/runner-input")?;
    jail.bind_rw(&output, "/runner-output")?;
    if let Some(bridge) = bridge_dir {
        jail.bind_ro(bridge, "/runner-bridge")?;
        let retrieved=bridge.join("retrieved");
        if retrieved.is_dir() {
            jail.bind_ro(&retrieved, "/workspace/retrieved")?;
            jail.set_env("RUNNER_RETRIEVED_ROOT", "/workspace/retrieved")?;
            if attachments.is_none() { jail.set_env("RUNNER_ATTACHMENT_DRIVER", driver)?; }
        }
        jail.set_env("RUNNER_CONTROLLER_SOCKET", "/runner-bridge/control.sock")?;
    }
    jail.set_env("RUNNER_PROVIDER_STDIN", "1")?;
    let mut command = jail.command(Path::new("/runner-bin"));
    command.stdin(Stdio::piped()).args(["execute-job", "--job", "/runner-input/job.json", "--result", "/runner-output/result.json"]);
    let mut process = crate::managed_jail::Process::start(&mut command)?;
    let mut stdin = process.take_stdin().context("isolated worker stdin unavailable")?;
    stdin.write_all(&credential).await?;
    stdin.shutdown().await?;
    drop(stdin);
    crate::resources::guard_workspace(scratch.path(), process.require_success()).await?;
    drop(process);
    let result = crate::managed_jail::read_result(&output.join("result.json"), crate::resources::output_limit(1024 * 1024)?)?;
    let mut value = parse_unique(&result).map_err(|_| anyhow::anyhow!("invalid jailed API result"))?;
    ensure!(value.is_object(), "invalid jailed API result");
    value["exit_code"]=json!(0);
    Ok(value)
}

pub(crate) fn from_execution(offer: &Value, driver: &str, model: &str, response: &Value) -> Value {
    if response["outcome"] == "approval_required" {
        if let Some(reference) = response["approval_ref"].as_str().filter(|s| crate::controller_jobs::opaque(s)) {
            let mut receipt = envelope(offer);
            receipt["outcome"] = json!("approval_required");
            receipt["approval_ref"] = json!(reference);
            append_observation(&mut receipt, driver, model, response);
            return receipt;
        }
    }
    if response["outcome"] == "completed"
        && let Some(text) = response["text"].as_str()
        && !text.is_empty()
        && text.len() <= if offer["request_json"].as_str().and_then(|s|parse_unique(s).ok()).is_some_and(|request|!legacy_text_probe(&request)) { JSON_VALUE_BYTES } else { 2048 }
    {
        let mut receipt = envelope(offer);
        receipt["outcome"] = json!("completed");
        receipt["result"] = json!({"text":text});
        append_observation(&mut receipt, driver, model, response);
        return receipt;
    }
    if response["outcome"] == "failed" {
        if let Some((code, category)) = response["agent_error"].as_str().and_then(|code| match code {
            "managed_agent_unavailable" | "native_tool_bridge_unverified" => Some((code, "runtime")),
            "invalid_workspace_result" | "unsupported_attachment" | "invalid_attachment_content" => Some((code, "validation")),
            "credential_resolution_denied" => Some((code, "auth")),
            "artifact_transfer_failed" => Some((code, "transport")),
            _ => None,
        }) {
            let mut receipt = error_receipt(offer, "failed", code, category, "operator_action");
            if let Some(status)=response["error_http_status"].as_u64().filter(|s|(100..=599).contains(s)) {
                receipt["error"]["http_status"]=json!(status);
            }
            append_observation(&mut receipt, driver, model, response);
            return receipt;
        }
        if let Some(detail) = response["provider_error"].as_object() {
            let code=detail.get("code").and_then(Value::as_str);
            let category=detail.get("category").and_then(Value::as_str);
            if matches!((code,category),
                (Some("authentication_failed"),Some("auth")) |
                (Some("quota_exhausted"|"api_key_spend_limit_exceeded"|"project_spend_limit_exceeded"|"organization_spend_limit_exceeded"|"gateway_spend_limit_exceeded"),Some("quota_exhausted")) |
                (Some("rate_limited"),Some("rate_limited")) |
                (Some("provider_unavailable"|"model_unavailable"|"session_budget_exceeded"),Some("provider")) |
                (Some("invalid_provider_request"|"context_window_exceeded"),Some("validation")) |
                (Some("managed_agent_unavailable"),Some("runtime")) |
                (Some("tool_not_granted"|"provider_permission_denied"),Some("permission"))) {
                let mut receipt=error_receipt(offer,"failed",code.unwrap(),category.unwrap(),"operator_action");
                if let Some(status)=detail.get("http_status").and_then(Value::as_u64).filter(|s|(100..=599).contains(s)) {
                    receipt["error"]["http_status"]=json!(status);
                }
                if let Some(step) = detail.get("model_step").and_then(Value::as_u64).filter(|s|(1..=100).contains(s)) {
                    receipt["error"]["model_step"] = json!(step);
                }
                // Only an explicit, validated provider reset timestamp may
                // justify after_reset; never recommend replay of execution.
                if matches!(category, Some("quota_exhausted"|"rate_limited")) && detail.get("recovery") == Some(&json!("after_reset")) {
                    if let Some(at) = detail.get("retry_at").and_then(Value::as_u64).filter(|n|(1..=9_007_199_254_740_991).contains(n)) {
                        receipt["error"]["retry_at"] = json!(at);
                        receipt["error"]["recovery"] = json!("after_reset");
                    }
                }
                append_observation(&mut receipt, driver, model, response);
                return receipt;
            }
        }
        let mut receipt = error_receipt(offer, "failed", "incomplete_generation", "provider", "operator_action");
        append_observation(&mut receipt, driver, model, response);
        return receipt;
    }
    let code = match response["error"].as_str() {
        Some("provider_connection_uncertain") => "provider_connection_uncertain",
        Some("controller_outcome_uncertain") => "controller_outcome_uncertain",
        Some("native_cli_terminal_failed") => "native_cli_terminal_failed",
        Some("execution_timeout") => "execution_timeout",
        Some("lease_expired") => "lease_expired",
        _ => "worker_outcome_uncertain",
    };
    let mut receipt = error_receipt(offer, "unknown", code, "outcome_uncertain", "unknown");
    if let Some(status)=response["provider_error"]["http_status"].as_u64().filter(|s|(100..=599).contains(s)) {
        receipt["error"]["http_status"]=json!(status);
    }
    if let Some(step)=response["provider_error"]["model_step"].as_u64().filter(|s|(1..=100).contains(s)) {
        receipt["error"]["model_step"]=json!(step);
    }
    append_observation(&mut receipt, driver, model, response);
    receipt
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

pub(crate) fn from_artifact_execution(offer: &Value, driver: &str, model: &str, response: &Value) -> Value {
    if response["artifacts"].as_array().is_none_or(|items| items.is_empty()) {
        let mut receipt=error_receipt(offer, "failed", "invalid_workspace_result", "validation", "operator_action");
        append_observation(&mut receipt, driver, model, response);
        return receipt;
    }
    let mut receipt = envelope(offer);
    receipt["outcome"] = json!("completed");
    receipt["result"] = json!({"artifacts":response["artifacts"]});
    append_observation(&mut receipt, driver, model, response);
    receipt
}

pub(crate) fn append_observation(receipt: &mut Value, driver: &str, model: &str, response: &Value) {
    receipt["provider_driver"] = json!(driver);
    receipt["model"] = json!(
        response["meta"]["model"]
            .as_str()
            .filter(|m| !m.is_empty() && m.len() <= 256 && !matches!(*m, "*" | "default") && !m.chars().any(char::is_control))
            .or_else(|| (!model.is_empty()).then_some(model))
    );
    if let Some(code)=response["exit_code"].as_u64().filter(|v|*v<=255) {
        receipt["exit_code"]=json!(code);
    }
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
        // Status/admission scans do not hold the slot's execution lock.
        // A settled ticket may disappear between discovery and open; this
        // is absence, not ledger corruption. All other read errors stay fatal.
        let pending: PendingProbe = match State::read(&path) {
            Ok(pending) => pending,
            Err(error) if error.downcast_ref::<std::io::Error>()
                .is_some_and(|cause| cause.kind() == std::io::ErrorKind::NotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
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

#[cfg(test)]
mod terminal_metadata_tests {
    use super::*;
    #[test]
    fn failed_and_unknown_receipts_keep_observed_model_usage_and_exit_code() {
        let offer=json!({"job_key":"job","attempt_id":"attempt","request_sha256":"a".repeat(64)});
        for (outcome, code) in [("failed","incomplete_generation"),("unknown","worker_outcome_uncertain")] {
            let response=json!({"outcome":outcome,"meta":{"model":"observed"},"usage":{"input_tokens":30,"output_tokens":5,"cache_read_input_tokens":10},"exit_code":1});
            let receipt=from_execution(&offer,"codex","requested",&response);
            assert_eq!(receipt["error"]["code"],code);
            assert_eq!(receipt["model"],"observed");
            assert_eq!(receipt["usage"]["input_tokens"],30);
            assert_eq!(receipt["usage"]["cached_input_tokens"],10);
            assert_eq!(receipt["exit_code"],1);
        }
    }

    #[test]
    fn typed_provider_metadata_preserves_only_valid_fields_and_conservative_recovery() {
        let offer=json!({"job_key":"job","attempt_id":"attempt","request_sha256":"a".repeat(64)});
        let response=json!({"outcome":"failed","provider_error":{"code":"model_unavailable","category":"provider","recovery":"operator_action","http_status":404,"model_step":2,"message":"private body"},"usage":{"input_tokens":32}});
        let receipt=from_execution(&offer,"openai","requested",&response);
        assert_eq!(receipt["error"]["code"],"model_unavailable");
        assert_eq!(receipt["error"]["http_status"],404);
        assert_eq!(receipt["error"]["model_step"],2);
        assert_eq!(receipt["usage"]["input_tokens"],32);
        assert!(receipt["error"].get("message").is_none());
    }
}
