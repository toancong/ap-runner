use anyhow::{Result, ensure};
use laravel_ai::{Agent, AgentResponse, ProviderConfig, messages::Message, data::{ToolCall, ToolResult}, middleware::{BoxFuture, Next, PendingStep, StepMiddleware, StepResult}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, Map, json};
use std::{path::Path, sync::{Arc, Mutex}};
use crate::state::State;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub driver: String,
    pub url: Option<String>,
    pub key_env: Option<String>,
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_lease_credentials: bool,
    #[serde(default)]
    pub options: Map<String, Value>,
}

pub fn load_provider(path: &Path) -> Result<ProviderConfig> {
    config_for_provider(State::read(path)?)
}

pub(crate) const MAX_MANAGED_PROFILE_BYTES: usize = 64 * 1024;

pub(crate) fn managed_provider<R: std::io::Read>(reader: R) -> Result<ProviderConfig> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    reader.take((MAX_MANAGED_PROFILE_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_MANAGED_PROFILE_BYTES, "managed provider profile too large");
    let value = crate::controller_jobs::parse_unique(std::str::from_utf8(&bytes)?)
        .map_err(|_| anyhow::anyhow!("invalid managed provider profile"))?;
    let p: Provider = serde_json::from_value(value)?;
    ensure!(p.key_env.is_none(), "managed provider cannot inherit a credential");
    config_for_provider(p)
}

fn config_for_provider(p: Provider) -> Result<ProviderConfig> {
    ensure!(!p.allow_lease_credentials, "lease-only profile requires authorized resolution");
    let mut cfg = ProviderConfig::new(p.driver);
    if let Some(url) = p.url { cfg = cfg.url(url); }
    ensure!(p.key.is_none() || p.key_env.is_none(), "multiple credential sources");
    if let Some(key) = p.key_env { cfg = cfg.key(std::env::var(key)?); }
    if let Some(key) = p.key { cfg = cfg.key(key); }
    for (key, value) in p.options {
        ensure!(!matches!(key.as_str(), "key" | "driver" | "url"), "reserved provider option");
        cfg = cfg.option(key, value);
    }
    Ok(cfg)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub provider: String,
    pub model: String,
    pub instructions: String,
    pub input: String,
    #[serde(default)]
    pub history: Vec<History>,
    #[serde(default = "default_timeout")]
    pub timeout: u64,
    #[serde(default = "default_steps")]
    pub max_steps: u32,
    pub max_tokens: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    #[serde(default)]
    pub provider_options: Map<String, Value>,
    #[serde(default)]
    pub tools: Vec<crate::bridge::ToolDefinition>,
    #[serde(default)]
    pub native_tools: Vec<crate::bridge::NativeTool>,
    #[serde(default)]
    pub external_inference: bool,
}
pub(crate) const MAX_JOB_SECONDS: u64 = 3600;
fn default_timeout() -> u64 { 120 }
fn default_steps() -> u32 { 20 }

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub enum History {
    User { content: String },
    Assistant {
        content: String,
        #[serde(default)]
        tool_calls: Vec<ToolCall>,
        #[serde(default)]
        replay_blocks: Vec<Value>,
        replay_provider: Option<String>,
    },
    ToolResult { tool_results: Vec<ToolResult> },
}

impl Job {
    pub fn validate(&self) -> Result<()> {
        ensure!(!self.model.trim().is_empty() && !matches!(self.model.as_str(), "*" | "default"), "missing concrete API model");
        self.validate_native()
    }

    pub(crate) fn cli_model_args(&self) -> impl Iterator<Item = &str> {
        (!self.model.is_empty()).then_some(["--model", self.model.as_str()]).into_iter().flatten()
    }

    // Only the authorized CLI adapter uses this path. Empty represents the
    // internal absence of an override; it is never passed as a CLI argument.
    pub(crate) fn validate_native(&self) -> Result<()> {
        State::validate_id(&self.provider)?;
        ensure!(self.model.is_empty() || (!self.model.trim().is_empty() && !matches!(self.model.as_str(), "*" | "default") && !self.model.chars().any(char::is_control)), "invalid model selection");
        ensure!(!self.input.trim().is_empty(), "missing input");
        ensure!((1..=MAX_JOB_SECONDS).contains(&self.timeout) && (1..=100).contains(&self.max_steps), "invalid execution limits");
        ensure!(self.max_tokens != Some(0), "invalid token limit");
        ensure!(self.temperature.is_none_or(|t| t.is_finite() && (0.0..=2.0).contains(&t)), "invalid temperature");
        ensure!(self.top_p.is_none_or(|p| p.is_finite() && (0.0..=1.0).contains(&p)), "invalid top_p");
        crate::bridge::validate_catalog(&self.tools)?;
        ensure!(self.native_tools.is_empty() || !self.external_inference, "native tools require a native provider");
        Ok(())
    }
}

struct Trace {
    events: Arc<Mutex<Vec<Value>>>,
    bridge: Option<crate::bridge::Bridge>,
    definitions: Vec<crate::bridge::ToolDefinition>,
    external_inference: bool,
}
impl StepMiddleware for Trace {
    fn handle<'a>(&'a self, mut step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>> {
        Box::pin(async move {
            let number = step.number;
            let id = step.invocation_id.clone();
            let mut allowed = step.tools.names();
            if let Some(bridge) = &self.bridge {
                bridge.active()?;
                let control = bridge.call("before_step", json!({"step":number,"invocation_id":id,"model":step.model,"timeout":step.timeout,"usage":step.usage,"tools":allowed,"final":step.is_final_step})).await?;
                if let Some(names) = control.get("tools") {
                    let selected: Vec<String> = serde_json::from_value(names.clone())?;
                    if selected.iter().any(|n| !allowed.contains(n)) { return Err(laravel::Error::msg("Controller attempted to expand tool grants")); }
                    allowed = selected;
                    step = step.only_tools(&allowed.iter().map(String::as_str).collect::<Vec<_>>());
                }
                if let Some(instructions) = control.get("instructions_suffix").and_then(Value::as_str) {
                    step.instructions.push_str("\n");
                    step.instructions.push_str(instructions);
                }
                if control["stop"] == true { return Err(laravel::Error::msg("Execution stopped by controller")); }
                bridge.inject_pending_inputs(&mut step.messages,self.external_inference)?;
            }
            if step.is_final_step {
                allowed.clear();
                step = step.with_tools(laravel_ai::Tools::new());
            }
            let start_event = json!({"type":"step_started","step":number,"invocation_id":id,"model":step.model,"tools":allowed});
            self.events.lock().unwrap().push(start_event);
            let start = std::time::Instant::now();
            let result = if self.external_inference {
                let bridge = self.bridge.as_ref().ok_or_else(||laravel::Error::msg("External inference requires controller"))?;
                let history: Vec<_> = step.messages.iter().map(crate::bridge::message_value).collect();
                let catalog: Vec<_> = self.definitions.iter().filter(|t|allowed.contains(&t.name)).collect();
                let raw = bridge.call("infer", json!({"step":number,"invocation_id":id,"model":step.model,"instructions":step.instructions,"history":history,"tools":catalog,"final":step.is_final_step,"timeout":step.timeout})).await?;
                crate::bridge::inference_response(raw, &allowed, step.is_final_step).map(StepResult::from)
            } else { next.run(step).await };
            let duration = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            let event = match &result {
                Ok(result) => {
                    let response = result.response().ok_or_else(||laravel::Error::msg("Generation stopped"))?;
                    if response.tool_calls.iter().any(|c| !allowed.contains(&c.name)) {
                        return Err(laravel::Error::msg("Model requested a tool outside the current grant"));
                    }
                    let mut seen=std::collections::HashSet::new();
                    if response.tool_calls.iter().any(|c|c.id.is_empty() || !seen.insert(c.id.clone())) {
                        return Err(laravel::Error::msg("Invalid tool call identity"));
                    }
                    json!({"type":"step_completed","step":number,"invocation_id":id,"duration_ms":duration,"usage":response.usage,"finish_reason":response.finish_reason,"tool_calls":response.tool_calls,"text":response.text})
                },
                Err(_) => json!({"type":"step_failed","step":number,"invocation_id":id,"duration_ms":duration}),
            };
            if let Some(bridge) = &self.bridge {
                bridge.call("after_step", event.clone()).await?;
            }
            self.events.lock().unwrap().push(event);
            result
        })
    }
}

struct RuntimeAgent {
    job: Job,
    trace: Arc<Mutex<Vec<Value>>>,
    bridge: Option<crate::bridge::Bridge>,
}
impl Agent for RuntimeAgent {
    fn instructions(&self) -> String { self.job.instructions.clone() }
    fn messages(&self) -> Vec<Message> {
        self.job.history.iter().map(|h| match h {
            History::User { content } => Message::user(content),
            History::Assistant { content, tool_calls, replay_blocks, replay_provider } => Message::Assistant {
                content: content.clone(), tool_calls: tool_calls.clone(), replay_blocks: replay_blocks.clone(), replay_blocks_provider: replay_provider.clone(),
            },
            History::ToolResult { tool_results } => Message::ToolResult { tool_results: tool_results.clone() },
        }).collect()
    }
    fn max_steps(&self) -> Option<u32> { Some(self.job.max_steps) }
    fn max_tokens(&self) -> Option<u32> { self.job.max_tokens }
    fn temperature(&self) -> Option<f64> { self.job.temperature }
    fn top_p(&self) -> Option<f64> { self.job.top_p }
    fn provider_options(&self, _: &str) -> Map<String, Value> { self.job.provider_options.clone() }
    fn tools(&self, tools: &mut laravel_ai::Tools) {
        if let Some(bridge) = &self.bridge {
            for definition in &self.job.tools {
                // validate_catalog is checked before constructing the agent.
                tools.add(crate::bridge::RemoteTool::new(definition.clone(), bridge.clone()));
            }
        }
        for t in &self.job.native_tools { t.add(tools); }
    }
    fn middleware(&self) -> Vec<Arc<dyn StepMiddleware>> {
        vec![Arc::new(Trace { events:self.trace.clone(), bridge:self.bridge.clone(), definitions:self.job.tools.clone(), external_inference:self.job.external_inference })]
    }
}

fn response_value(r: &AgentResponse) -> Value {
    json!({"outcome":"completed","invocation_id":r.invocation_id,"text":r.text,"usage":r.usage,"meta":r.meta,"steps":r.steps,"tool_calls":r.tool_calls(),"tool_results":r.tool_results()})
}

/// Stable failure categories in a runtime execution receipt. Provider-specific
/// error classification is separate from these conservative outcome categories.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionErrorCode {
    ControllerRequired,
    ApprovalRequired,
    IncompleteGeneration,
    ExecutionOutcomeUncertain,
    ControllerOutcomeUncertain,
}

/// The pinned SDK classifies known provider errors but discards reset headers
/// and some HTTP status details. Retain only typed evidence, not raw messages.
fn provider_failure(error:&laravel::Error) -> Value {
    use laravel_ai::AiError;
    let Some(error)=error.downcast_ref::<AiError>() else {
        return json!({"outcome":"unknown","error":ExecutionErrorCode::ExecutionOutcomeUncertain});
    };
    let http_status=|s:&str| s.strip_prefix("HTTP request returned status code ")
        .and_then(|s|s.split_once(": "))
        .and_then(|(status,_)|status.parse::<u16>().ok()).filter(|status|(100..=599).contains(status));
    let (code,category,http)=match error {
        AiError::InvalidApiKey{message,..}=>("authentication_failed","auth",http_status(message)),
        AiError::InsufficientCredits(message)=>("quota_exhausted","quota_exhausted",http_status(message)),
        AiError::RateLimited(message)=>("rate_limited","rate_limited",http_status(message)),
        AiError::ProviderOverloaded(message)=>("provider_unavailable","provider",http_status(message)),
        AiError::ProviderConnection(_)=>return json!({"outcome":"unknown","error":"provider_connection_uncertain"}),
        AiError::InvalidArgument(_)=>("invalid_provider_request","validation",None),
        AiError::NoSuchTool(_)=>("tool_not_granted","permission",None),
        AiError::Provider(message)=>match http_status(message) {
            Some(status @ (400|422))=>("invalid_provider_request","validation",Some(status)),
            Some(403)=>("provider_permission_denied","permission",Some(403)),
            Some(404) => {
                let body=message.split_once(": ").and_then(|(_, body)|serde_json::from_str::<Value>(body).ok());
                let code=if body.as_ref().is_some_and(|v|matches!(v["error"]["code"].as_str(), Some("model_not_found"|"model_unavailable"))) {
                    "model_unavailable"
                } else { "provider_unavailable" };
                (code,"provider",Some(404))
            },
            Some(status @ 500..=599)=>return json!({"outcome":"unknown","error":ExecutionErrorCode::ExecutionOutcomeUncertain,"provider_error":{"http_status":status}}),
            _=>return json!({"outcome":"unknown","error":ExecutionErrorCode::ExecutionOutcomeUncertain}),
        },
        _=>return json!({"outcome":"unknown","error":ExecutionErrorCode::ExecutionOutcomeUncertain}),
    };
    // An earlier tool step may have had side effects. Never advertise these
    // failures as automatic retry-safe or invent a quota reset timestamp.
    let mut detail=json!({"code":code,"category":category,"recovery":"operator_action"});
    if let Some(status)=http { detail["http_status"]=json!(status); }
    json!({"outcome":"failed","provider_error":detail})
}

/// Execute a validated job in an active Laravel application context configured
/// with the worker provider. The optional controller is scoped to this process.
pub async fn execute(job: &Job) -> Value {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let bridge = std::env::var_os("RUNNER_CONTROLLER_SOCKET").map(crate::bridge::Bridge::new);
    if (!job.tools.is_empty() || job.external_inference) && bridge.is_none() {
        return json!({"outcome":"failed","error":ExecutionErrorCode::ControllerRequired});
    }
    let agent = RuntimeAgent { job: job.clone(), trace: trace.clone(), bridge:bridge.clone() };
    let start = std::time::Instant::now();
    let mut input=job.input.clone();
    let mut files=Vec::new();
    if let Some(manifest_path)=std::env::var_os("RUNNER_ATTACHMENTS") {
        let prepared=(|| {
            let manifests: Vec<crate::artifact_transfer::Manifest>=State::read(Path::new(&manifest_path))
                .map_err(|_|"invalid_attachment_content")?;
            let driver=std::env::var("RUNNER_ATTACHMENT_DRIVER").map_err(|_|"unsupported_attachment")?;
            let root=std::env::var_os("RUNNER_ATTACHMENT_ROOT").ok_or("invalid_attachment_content")?;
            crate::attachment_input::prepare(Path::new(&root), &manifests, &driver)
        })();
        match prepared {
            Ok((text,media)) => { input.push_str(&text); files.extend(media.iter().map(|m|m.sdk_file())); },
            Err(code) => return json!({"outcome":"failed","agent_error":code}),
        }
    }
    let mut value = match agent.prompt(&input).attachments(files).provider("worker").model(&job.model).timeout(job.timeout).await {
        Ok(r) if r.has_pending_approvals() => json!({"outcome":"unknown","error":ExecutionErrorCode::ApprovalRequired}),
        Ok(r) if r.text.trim().is_empty() || r.steps.last().is_none_or(|s| s.finish_reason != laravel_ai::data::FinishReason::Stop) => {
            let mut v=response_value(&r); v["outcome"]=json!("failed"); v["error"]=json!(ExecutionErrorCode::IncompleteGeneration); v
        },
        Ok(r) => response_value(&r),
        Err(error) => provider_failure(&error),
    };
    if let Some(reference) = bridge.as_ref().and_then(|b| b.approval_ref()) {
        value = json!({"outcome":"approval_required","approval_ref":reference});
    } else if bridge.as_ref().is_some_and(|b| b.is_fenced()) {
        value = json!({"outcome":"unknown","error":ExecutionErrorCode::ControllerOutcomeUncertain});
    }
    if value.get("provider_error").is_some() {
        if let Some(step) = trace.lock().unwrap().iter().rev().find(|event|event["type"]=="step_failed")
            .and_then(|event|event["step"].as_u64()).and_then(|step|step.checked_add(1)).filter(|step|(1..=100).contains(step)) {
            value["provider_error"]["model_step"]=json!(step);
        }
    }
    value["duration_ms"] = json!(start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
    value["trace"] = json!(*trace.lock().unwrap());
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn managed_pipe_accepts_one_bounded_profile_but_no_inherited_secret_source() {
        assert!(managed_provider(&br#"{"driver":"openai-compatible","key":"fixture"}"#[..]).is_ok());
        assert!(managed_provider(&br#"{"driver":"openai-compatible","key_env":"FIXTURE_KEY"}"#[..]).is_err());
        assert!(managed_provider(&br#"{"driver":"openai-compatible","key":"first","key":"second"}"#[..]).is_err());
        assert!(managed_provider(&vec![b' '; MAX_MANAGED_PROFILE_BYTES + 1][..]).is_err());
    }

    #[test]
    fn rejects_invalid_limits_and_unknown_fields() {
        let mut v = json!({"provider":"local","model":"test","instructions":"test","input":"hello"});
        let job: Job = serde_json::from_value(v.clone()).unwrap();
        assert!(job.validate().is_ok());
        v["max_steps"] = json!(0);
        assert!(serde_json::from_value::<Job>(v.clone()).unwrap().validate().is_err());
        v["unexpected"] = json!(true);
        assert!(serde_json::from_value::<Job>(v).is_err());
    }
    #[test]
    fn typed_provider_errors_preserve_category_without_inventing_reset_or_leaking_body() {
        use laravel_ai::AiError;
        let auth:laravel::Error=AiError::InvalidApiKey{provider:"fixture".into(),message:"HTTP request returned status code 400: private-body".into()}.into();
        let result=provider_failure(&auth);
        assert_eq!(result["outcome"],"failed");
        assert_eq!(result["provider_error"]["category"],"auth");
        assert_eq!(result["provider_error"]["http_status"],400);
        assert!(!result.to_string().contains("private-body"));
        let quota:laravel::Error=AiError::insufficient_credits("fixture").into();
        let result=provider_failure(&quota);
        assert_eq!(result["provider_error"]["category"],"quota_exhausted");
        assert!(result["provider_error"].get("retry_at").is_none());
        assert!(result["provider_error"].get("http_status").is_none());
        let disconnected:laravel::Error=AiError::provider_connection("fixture").into();
        assert_eq!(provider_failure(&disconnected)["outcome"],"unknown");
    }

}
