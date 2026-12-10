use anyhow::{Result, ensure};
use laravel_ai::{Agent, AgentResponse, ProviderConfig, messages::Message, data::{ToolCall, ToolResult}, middleware::{BoxFuture, Next, PendingStep, StepMiddleware, StepResult}};
use serde::{Deserialize, Serialize};
use serde_json::{Value, Map, json};
use std::{path::Path, sync::{Arc, Mutex}};
use crate::state::State;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub driver: String,
    pub url: Option<String>,
    pub key_env: Option<String>,
    #[serde(default)]
    pub options: Map<String, Value>,
}

pub fn load_provider(path: &Path) -> Result<ProviderConfig> {
    let p: Provider = State::read(path)?;
    let mut cfg = ProviderConfig::new(p.driver);
    if let Some(url) = p.url { cfg = cfg.url(url); }
    if let Some(key) = p.key_env { cfg = cfg.key(std::env::var(key)?); }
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
}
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
        State::validate_id(&self.provider)?;
        ensure!(!self.model.trim().is_empty() && !self.input.trim().is_empty(), "missing model or input");
        ensure!((1..=3600).contains(&self.timeout) && (1..=100).contains(&self.max_steps), "invalid execution limits");
        ensure!(self.max_tokens != Some(0), "invalid token limit");
        ensure!(self.temperature.is_none_or(|t| t.is_finite() && (0.0..=2.0).contains(&t)), "invalid temperature");
        ensure!(self.top_p.is_none_or(|p| p.is_finite() && (0.0..=1.0).contains(&p)), "invalid top_p");
        Ok(())
    }
}

struct Trace(Arc<Mutex<Vec<Value>>>);
impl StepMiddleware for Trace {
    fn handle<'a>(&'a self, step: PendingStep, next: Next<'a>) -> BoxFuture<'a, laravel::Result<StepResult>> {
        Box::pin(async move {
            let number = step.number;
            self.0.lock().unwrap().push(json!({"type":"step_started","step":number}));
            let start = std::time::Instant::now();
            let result = next.run(step).await;
            let duration = start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            let event = match &result {
                Ok(result) => json!({"type":"step_completed","step":number,"duration_ms":duration,"usage":result.response().map(|r|r.usage)}),
                Err(_) => json!({"type":"step_failed","step":number,"duration_ms":duration}),
            };
            self.0.lock().unwrap().push(event);
            result
        })
    }
}

struct RuntimeAgent {
    job: Job,
    trace: Arc<Mutex<Vec<Value>>>,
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
    fn middleware(&self) -> Vec<Arc<dyn StepMiddleware>> { vec![Arc::new(Trace(self.trace.clone()))] }
}

fn response_value(r: &AgentResponse) -> Value {
    json!({"outcome":"completed","invocation_id":r.invocation_id,"text":r.text,"usage":r.usage,"meta":r.meta,"steps":r.steps,"tool_calls":r.tool_calls(),"tool_results":r.tool_results()})
}

pub async fn execute(job: &Job) -> Value {
    let trace = Arc::new(Mutex::new(Vec::new()));
    let agent = RuntimeAgent { job: job.clone(), trace: trace.clone() };
    let start = std::time::Instant::now();
    let mut value = match agent.prompt(&job.input).provider("worker").model(&job.model).timeout(job.timeout).await {
        Ok(r) if r.has_pending_approvals() => json!({"outcome":"unknown","error":"approval_required"}),
        Ok(r) => response_value(&r),
        Err(_) => json!({"outcome":"failed","error":"provider_execution_failed"}),
    };
    value["duration_ms"] = json!(start.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
    value["trace"] = json!(*trace.lock().unwrap());
    value
}

#[cfg(test)]
mod tests {
    use super::*;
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
}
