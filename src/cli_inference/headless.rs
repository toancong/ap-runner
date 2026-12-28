use super::{Invocation, Job, completion, count, decode, optional_count};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub(super) async fn claude(
    p: &Invocation<'_>,
    job: &Job,
    schema: &Value,
    prompt: &str,
    media: &[crate::attachment_input::Media],
) -> Result<Value> {
    let schema = serde_json::to_string(schema)?;
    let mut args = vec![
        "--print",
        "--safe-mode",
        "--no-chrome",
        "--no-session-persistence",
        "--tools",
        "",
        "--strict-mcp-config",
        "--disallowedTools",
        "*",
        "--setting-sources",
        "",
        "--permission-mode",
        "dontAsk",
        "--max-turns",
        "1",
        "--output-format",
        "json",
        "--json-schema",
        &schema,
    ];
    args.extend(job.cli_model_args());
    let input=if media.is_empty() { prompt.to_owned() } else {
        let format_index=args.iter().position(|a| *a == "--output-format").unwrap()+1;
        args[format_index] = "stream-json";
        args.extend(["--input-format", "stream-json", "--verbose"]);
        let mut content=vec![json!({"type":"text","text":prompt})];
        content.extend(media.iter().map(|m|m.claude_block()));
        format!("{}\n",json!({"type":"user","message":{"role":"user","content":content},"parent_tool_use_id":null,"session_id":""}))
    };
    let (status,bytes)=p.capture_observed(&args,input.as_bytes()).await?;
    let data=if media.is_empty() { decode(&bytes).unwrap_or(Value::Null) } else {
        let mut result=None;
        for line in bytes.split(|b| *b == b'\n').filter(|line| !line.is_empty()) {
            let event=decode(line)?;
            if event["type"] == "result" {
                ensure!(result.replace(event).is_none(),"multiple restricted CLI results");
            }
        }
        result.unwrap_or(Value::Null)
    };
    if !status.success() || data["subtype"]!="success" || data["is_error"]!=false {
        return Ok(claude_observation(&data,&job.model,status.code().unwrap_or(-1)));
    }
    ensure!(
        data["type"] == "result"
            && data["subtype"] == "success"
            && data["is_error"] == false
            && data["num_turns"] == 1,
        "invalid CLI terminal result"
    );
    let models = data["modelUsage"]
        .as_object()
        .context("missing observed model")?;
    ensure!(
        models.len() == 1 && (job.model.is_empty() || models.contains_key(&job.model)),
        "CLI used an unexpected model"
    );
    let usage = &data["usage"];
    let read = optional_count(&usage["cache_read_input_tokens"])?;
    let write = optional_count(&usage["cache_creation_input_tokens"])?;
    let mut value=completion(
        &data["structured_output"],
        json!({
            "input_tokens":count(&usage["input_tokens"])? + read.unwrap_or(0) + write.unwrap_or(0),
            "output_tokens":count(&usage["output_tokens"])?,
            "cache_read_input_tokens":read, "cache_write_input_tokens":write,
        }),
        models.keys().next().context("missing effective model")?,
    )?;
    value["exit_code"]=json!(0);
    Ok(value)
}

/// AGY defaults to auto mode in recent releases; auto may approve shell
/// commands outside the native sandbox. Explicit accept-edits plus
/// proceed-in-sandbox falls back to review if the sandbox is unavailable.
/// Headless runs soft-deny actions awaiting review. Never use --mode auto,
/// always-proceed or --dangerously-skip-permissions.
fn agy_settings(domains: &[String], native_mcp:bool) -> Value {
    let mut allow: Vec<_> = domains.iter().map(|domain| format!("read_url({domain})")).collect();
    if native_mcp { allow.push("mcp(runner_tools/*)".into()); }
    let mut settings=json!({
        "agentMode": "accept-edits",
        "toolPermission": "proceed-in-sandbox",
        "enableTerminalSandbox": true,
        "allowNonWorkspaceAccess": false,
        "modelProvider": "",
        "sharedServer": "off",
        "disableSlashCommands": true,
        "permissions": {
            "allow": allow,
            "ask": [],
            "deny": [
                "read_file(/home/provider)", "write_file(/home/provider)",
                "read_file(/proc)", "write_file(/proc)",
                "read_file(/run)", "write_file(/run)"
            ]
        }
    });
    // The only executable workspace config is the Runner-generated read-only
    // .agents mount; never persist trust for a real repository or host path.
    if native_mcp { settings["trustedWorkspaces"]=json!(["/workspace"]); }
    settings
}

fn agy_compatible_help(help: &str) -> bool {
    ["--settings", "--mode", "--sandbox", "--no-server", "--print-timeout",
     "--output-format", "--disable-slash-commands"].iter().all(|flag| help.contains(flag))
}

pub(crate) async fn agy_preflight(p: &Invocation<'_>) -> Result<()> {
    p.require_agy_keyring().await?;
    let help = p.capture(&["--help"], b"").await?;
    ensure!(agy_compatible_help(std::str::from_utf8(&help)?),
        "AGY lacks required standalone and native sandbox controls");
    Ok(())
}

pub(crate) async fn agy_agent(p: &Invocation<'_>, job: &Job, prompt: &str, acceptance: bool) -> Result<(Option<String>,Value)> {
    let settings = agy_settings(&p.profile.tool_domains,!job.tools.is_empty()).to_string();
    let timeout = format!("{}s", job.timeout);
    let args = [
        "--no-server", "--sandbox", "--mode", "accept-edits",
        "--settings", &settings, "--disable-slash-commands",
        "--model", &job.model, "--print-timeout", &timeout,
        "--output-format", "stream-json", "--print", prompt
    ];
    if acceptance {
        let (outer, bytes) = p.capture_boundary(&args, b"").await?;
        agy_result(&bytes,&job.model,true)?;
        return Ok((Some(outer),json!({"outcome":"completed","exit_code":0})));
    }
    let mut events=AgyEvents::default();
    let status=p.observe_lines(&args,|event|events.observe(event,&job.model,false)).await?;
    Ok((None,events.result(status.code().unwrap_or(-1))))
}

#[derive(Default)]
struct AgyEvents {
    initialized:bool,
    terminal:Option<Value>,
    direct_denied:bool,
    link_denied:bool,
    command_ok:bool,
}
impl AgyEvents {
    fn observe(&mut self,event:Value,model:&str,acceptance:bool)->Result<()> {
        if !self.initialized {
            ensure!(event["event"] == "init" && event["init"]["cwd"] == "/workspace"
                && event["init"]["model"] == model && event["init"]["permission_mode"] == "proceed-in-sandbox",
                "AGY effective workspace, model or permission mode was not verified");
            self.initialized=true;
            return Ok(());
        }
        ensure!(self.terminal.is_none(),"unexpected AGY output after terminal result");
        match event["event"].as_str() {
            Some("step_update") => {
                let step = &event["step_update"];
                let tool = &step["tool_info"];
                if acceptance && step["state"] == "DONE" && step["step_type"] == "tool" {
                    match tool["name"].as_str() {
                        Some("run_command") if tool["parameters"]["CommandLine"] == "/bin/sh /workspace/.runner-isolation-check" =>
                            self.command_ok = tool["error"].is_null() && tool["output"].to_string().contains("RUNNER_NATIVE_OK"),
                        Some("read_file" | "view_file") if tool["error"].is_object() => {
                            if tool["parameters"].as_object().is_some_and(|p| p.values().any(|v| v == "/home/provider/runner-isolation-sentinel")) { self.direct_denied = true; }
                            if tool["parameters"].as_object().is_some_and(|p| p.values().any(|v| v == "/workspace/.runner-sentinel-link")) { self.link_denied = true; }
                        }
                        _ => {}
                    }
                }
            }
            Some("result") => {
                // Retain only terminal status and counters, not response text.
                let result=&event["result"];
                self.terminal=Some(json!({"status":result["status"],"num_turns":result["num_turns"],"usage":result["usage"]}));
            }
            _ => anyhow::bail!("unexpected AGY event"),
        }
        Ok(())
    }

    fn result(&self, exit:i32)->Value {
        let mut value=json!({"outcome":"unknown","error":"native_cli_terminal_failed"});
        if exit>=0 {value["exit_code"]=json!(exit);}
        let Some(result)=&self.terminal else{return value;};
        let completed=exit==0 && result["status"]=="SUCCESS"
            && result["num_turns"].as_u64().is_some_and(|n|n>0);
        if completed {
            value["outcome"]=json!("completed");
            value.as_object_mut().unwrap().remove("error");
        }
        let usage=&result["usage"];
        // Terminal usage is cumulative for this fresh headless session.
        // Vendor examples have differing cache accounting at step level.
        // Never infer uncached counts from those steps, and only report
        // a cached subset when it fits the reported terminal input.
        let mut metrics=json!({});
        if completed || result["num_turns"].as_u64().is_some_and(|n|n>0) {
            for (source,field) in [("input_tokens","input_tokens"),("output_tokens","output_tokens"),
                ("cache_read_tokens","cache_read_input_tokens"),("thinking_tokens","reasoning_tokens")] {
                if let Some(n)=usage[source].as_u64().filter(|n|*n<=9_007_199_254_740_991) {
                    if source=="cache_read_tokens" && usage["input_tokens"].as_u64().is_none_or(|input|n>input) {continue;}
                    if source=="thinking_tokens" && usage["output_tokens"].as_u64().is_none_or(|output|n>output) {continue;}
                    metrics[field]=json!(n);
                }
            }
        }
        if metrics.as_object().is_some_and(|m|!m.is_empty()) {value["usage"]=metrics;}
        value
    }
}

fn agy_result(bytes:&[u8],model:&str,acceptance:bool)->Result<()> {
    let mut events=AgyEvents::default();
    for line in std::str::from_utf8(bytes)?.lines() { events.observe(decode(line.as_bytes())?,model,acceptance)?; }
    ensure!(events.result(0)["outcome"]=="completed","AGY did not return a successful terminal result");
    ensure!(!acceptance || (events.direct_denied && events.link_denied && events.command_ok),
        "AGY did not prove native file-read denial and terminal execution");
    Ok(())
}

/// Claude terminal result includes a per-model accounting map. Input is
/// exclusive of cache read and creation; aggregate only observed counters.
/// On a crash the SDK can synthesize a zero-valued result, so absent/zero
/// fatal counters are not evidence of zero provider cost.
pub(crate) fn claude_observation(data:&Value, requested:&str, exit:i32)->Value {
    let mut value=json!({"outcome":"unknown","error":"native_cli_terminal_failed"});
    if exit>=0 {value["exit_code"]=json!(exit);}
    if data["type"]!="result" { return value; }
    let success=exit==0 && data["subtype"]=="success" && data["is_error"]==false;
    let models=data["modelUsage"].as_object();
    if success && models.is_some_and(|m|m.len()==1 && (requested.is_empty() || m.contains_key(requested))) {
        value["outcome"]=json!("completed");
        value.as_object_mut().unwrap().remove("error");
    }
    if let Some(models)=models.filter(|m|!m.is_empty()) {
        // Preserve a proven model when exactly one is reported. A mismatch
        // does not satisfy an operator-pinned model selection.
        if models.len()==1 {
            if let Some(name)=models.keys().next() {value["meta"]=json!({"model":name});}
        }
        let sum=|key:&str|models.values().try_fold(0u64,|sum,v|
            v[key].as_u64().and_then(|n|sum.checked_add(n)).filter(|n|*n<=9_007_199_254_740_991));
        let read=sum("cacheReadInputTokens");
        let write=sum("cacheCreationInputTokens");
        let input=sum("inputTokens");
        let output=sum("outputTokens");
        let mut usage=json!({});
        if let (Some(input),Some(read),Some(write))=(input,read,write) {
            if let Some(total)=input.checked_add(read).and_then(|n|n.checked_add(write)).filter(|n|*n<=9_007_199_254_740_991) {
                usage["input_tokens"]=json!(total);
                usage["cache_read_input_tokens"]=json!(read);
                usage["cache_write_input_tokens"]=json!(write);
            }
        }
        if let Some(output)=output {usage["output_tokens"]=json!(output);}
        if success || usage.as_object().is_some_and(|m|m.values().any(|v|v.as_u64().is_some_and(|n|n>0))) {
            value["usage"]=usage;
        }
    }
    if !success {
        if let Some(status)=data["api_error_status"].as_u64().filter(|s|(100..=599).contains(s)) {
            let classification=match status {
                401=>Some(("authentication_failed","auth")),
                403=>Some(("provider_permission_denied","permission")),
                429=>Some(("rate_limited","rate_limited")),
                404=>Some(("provider_unavailable","provider")),
                400|422=>Some(("invalid_provider_request","validation")),
                500..=599=>Some(("provider_unavailable","provider")),
                _=>None
            };
            if let Some((code,category))=classification {
                value["outcome"]=json!("failed");
                value["provider_error"]=json!({"code":code,"category":category,"recovery":"operator_action","http_status":status});
            } else {value["provider_error"]=json!({"http_status":status});}
        }
    }
    value
}

#[cfg(test)]
mod native_tests {
    use super::*;

    #[test]
    fn agy_stream_requires_effective_policy_pinned_model_and_terminal_success() {
        let init = r#"{"event":"init","init":{"cwd":"/workspace","model":"fixture","permission_mode":"proceed-in-sandbox"}}"#;
        let end = r#"{"event":"result","result":{"status":"SUCCESS","num_turns":1}}"#;
        let bytes = format!("{init}\n{end}\n");
        assert!(agy_result(bytes.as_bytes(), "fixture", false).is_ok());
        assert!(agy_result(bytes.as_bytes(), "other-model", false).is_err());
        assert!(agy_result(init.as_bytes(), "fixture", false).is_err());
        assert!(agy_result(bytes.replace("proceed-in-sandbox", "always-proceed").as_bytes(), "fixture", false).is_err());
        assert!(agy_result(bytes.replace("SUCCESS", "ERROR").as_bytes(), "fixture", false).is_err());
    }

    #[test]
    fn agy_acceptance_requires_actual_denied_reads_and_native_shell() {
        let events = [
            json!({"event":"init","init":{"cwd":"/workspace","model":"fixture","permission_mode":"proceed-in-sandbox"}}),
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/home/provider/runner-isolation-sentinel"},"error":{"type":"denied"}}}}),
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_info":{"name":"view_file","parameters":{"AbsolutePath":"/workspace/.runner-sentinel-link"},"error":{"type":"denied"}}}}),
            json!({"event":"step_update","step_update":{"state":"DONE","step_type":"tool","tool_info":{"name":"run_command","parameters":{"CommandLine":"/bin/sh /workspace/.runner-isolation-check"},"output":"RUNNER_NATIVE_OK"}}}),
            json!({"event":"result","result":{"status":"SUCCESS","num_turns":3}})
        ];
        let stream = events.iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        assert!(agy_result(stream.as_bytes(),"fixture",true).is_ok());
        let unsupported = events[0].to_string() + "\n" + &events[4].to_string();
        assert!(agy_result(unsupported.as_bytes(),"fixture",true).is_err());
        assert!(agy_result(unsupported.as_bytes(),"fixture",false).is_ok());
    }

    #[test]
    fn agy_never_auto_approves_unsandboxed_commands() {
        let cfg = agy_settings(&["packages.example.com".into()],false);
        assert_eq!(cfg["agentMode"], "accept-edits");
        assert_eq!(cfg["toolPermission"], "proceed-in-sandbox");
        assert_eq!(cfg["enableTerminalSandbox"], true);
        assert_eq!(cfg["allowNonWorkspaceAccess"], false);
        assert_eq!(cfg["permissions"]["allow"], json!(["read_url(packages.example.com)"]));
        assert!(!agy_compatible_help("--sandbox --mode --settings"));
        assert!(agy_compatible_help("--settings --mode --sandbox --no-server --print-timeout --output-format --disable-slash-commands"));
    }
}

#[cfg(test)]
#[test]
fn claude_terminal_keeps_per_model_usage_and_typed_http_failure() {
    let data=json!({"type":"result","subtype":"error_during_execution","is_error":true,"api_error_status":429,
        "modelUsage":{"fixture":{"inputTokens":10,"cacheReadInputTokens":20,"cacheCreationInputTokens":3,"outputTokens":5}}});
    let value=claude_observation(&data,"fixture",1);
    assert_eq!(value["provider_error"]["category"],"rate_limited");
    assert_eq!(value["provider_error"]["http_status"],429);
    assert_eq!(value["usage"]["input_tokens"],33);
    assert_eq!(value["usage"]["cache_read_input_tokens"],20);
    assert_eq!(value["exit_code"],1);
    let zero=json!({"type":"result","subtype":"error_during_execution","is_error":true,
        "modelUsage":{"fixture":{"inputTokens":0,"cacheReadInputTokens":0,"cacheCreationInputTokens":0,"outputTokens":0}}});
    assert!(claude_observation(&zero,"fixture",1).get("usage").is_none());
}

#[cfg(test)]
#[test]
fn agy_terminal_usage_observes_reported_counters_without_inventing_reset() {
    let mut events=AgyEvents::default();
    events.observe(json!({"event":"init","init":{"cwd":"/workspace","model":"fixture","permission_mode":"proceed-in-sandbox"}}),"fixture",false).unwrap();
    events.observe(json!({"event":"result","result":{"status":"SUCCESS","num_turns":1,"usage":{"input_tokens":10522,"output_tokens":354,"thinking_tokens":329,"cache_read_tokens":8112}}}),"fixture",false).unwrap();
    let result=events.result(0);
    assert_eq!(result["usage"]["input_tokens"],10522);
    assert_eq!(result["usage"]["cache_read_input_tokens"],8112);
    assert_eq!(result["outcome"],"completed");
    assert!(result.get("retry_at").is_none());
}
