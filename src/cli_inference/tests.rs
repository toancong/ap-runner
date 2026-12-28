use super::*;

async fn scenario_with_transport(
    driver: &str,
    case: &str,
    fixture: bool,
) -> (Result<Value>, tempfile::TempDir) {
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(home.join("fixture-case"), case).unwrap();
    let executable = base.path().join(driver);
    fs::write(
        &executable,
        include_str!("../../tests/fixtures/restricted_provider.py"),
    )
    .unwrap();
    let profile = Profile {
        driver: driver.into(),
        executable,
        home,
        version: "fixture 1".into(),
        tool_domains: vec![],
    };
    let root = base.path().join("state");
    let job: Job = serde_json::from_value(json!({"provider":"fixture","model":if case == "native-default" { "" } else { "fixture-model" },
        "input":"fixture prompt","instructions":"","timeout":15,"max_steps":1,"max_tokens":128}))
    .unwrap();
    let schema = json!({"type":"object"});
    let value = if fixture {
        let scratch = base.path().join("work");
        fs::create_dir(&scratch).unwrap();
        fs::set_permissions(&scratch, fs::Permissions::from_mode(0o700)).unwrap();
        let invocation = Invocation {
            profile: &profile,
            scratch: &scratch,
            transport: Transport::Fixture,
            _agy_config_guard: None,
        };
        if case == "attachment" {
            let input=scratch.join("input");
            fs::create_dir(&input).unwrap();
            let bytes=b"\x89PNG\r\n\x1a\nfixture";
            fs::write(input.join("image.png"),bytes).unwrap();
            let manifest=crate::artifact_transfer::Manifest {path:"image.png".into(),bytes:bytes.len() as u64,
                content_type:Some("image/png".into()),sha256:ring::digest::digest(&ring::digest::SHA256,bytes).as_ref().iter().map(|v|format!("{v:02x}")).collect()};
            execute_with_inputs(&invocation,&job,driver,&schema,&[manifest]).await
        } else { execute_with(&invocation, &job, driver, &schema).await }
    } else {
        let file = base.path().join("operator-profile.json");
        State::write(
            &file,
            &Profile {
                driver: driver.into(),
                executable: PathBuf::from("/usr/bin/claude"),
                home: PathBuf::from("/home/provider"),
                version: "2.1.83 (Claude Code)".into(),
                tool_domains: vec![],
            },
        )
        .unwrap();
        configure(&root, "fixture", &file).unwrap();
        execute(&root, &job, driver, &schema, &lock_execution_groups(&State::open(&root).unwrap(), &[], true).unwrap()).await
    };
    (value, base)
}

async fn scenario(driver: &str, case: &str) -> (Result<Value>, tempfile::TempDir) {
    scenario_with_transport(driver, case, true).await
}

#[tokio::test]
async fn restricted_codex_and_claude_protocols_return_structured_json_and_usage() {
    for driver in ["claude", "codex"] {
        let (result, _) = scenario(driver, "positive").await;
        let result = result.unwrap();
        assert_eq!(result["text"], r#"{"answer":"fixture"}"#);
        assert_eq!(
            result["usage"]["input_tokens"],
            if driver == "claude" { 15 } else { 9 }
        );
    }
}

#[tokio::test]
async fn native_default_omits_override_at_real_restricted_process_boundary() {
    for driver in ["codex", "claude"] {
        let (result, tmp) = scenario(driver, "native-default").await;
        let result = result.unwrap();
        assert_eq!(result["outcome"], "completed");
        assert_eq!(result["meta"]["model"], "fixture-model");
        assert!(tmp.path().join("home/called").exists());
    }
}

#[tokio::test]
async fn restricted_cli_receives_native_image_input() {
    for driver in ["codex","claude"] {
        let (result, tmp)=scenario(driver,"attachment").await;
        assert_eq!(result.unwrap()["outcome"],"completed");
        assert!(tmp.path().join("home/called").exists());
    }
}

#[tokio::test]
async fn rejects_api_session_without_starting_inference() {
    let (result, tmp) = scenario("claude", "wrong-account").await;
    assert_eq!(result.unwrap()["outcome"], "failed");
    assert!(!tmp.path().join("home/called").exists());
}

#[tokio::test]
async fn refuses_native_activity_even_if_json_candidate_follows() {
    let (result, _) = scenario("codex", "native-event").await;
    assert!(result.is_err());
}

#[tokio::test]
async fn agy_wire_mode_does_not_enable_remote_execution() {
    let root = tempfile::tempdir().unwrap();
    let job = serde_json::from_value(json!({
        "provider":"fixture","model":"fixture-model","input":"test","instructions":"","timeout":15
    })).unwrap();
    let schema = json!({"type":"object"});
    let error = execute(root.path(), &job, "agy", &schema, &lock_execution_groups(&State::open(&root.path().join("private")).unwrap(), &[], true).unwrap()).await.unwrap();
    assert_eq!(error["agent_error"], "managed_agent_unavailable");
    assert!(crate::cli_agent::supports("agy"));
}

#[tokio::test]
async fn runtime_does_not_launch_cli_without_managed_profile() {
    let (result, tmp) = scenario_with_transport("claude", "positive", false).await;
    assert_eq!(result.unwrap()["agent_error"], "managed_agent_unavailable");
    assert!(!tmp.path().join("home/called").exists());
}

#[tokio::test]
async fn codex_disabled_remote_control_notifications_are_harmless() {
    let (result, tmp) = scenario("codex", "remote-disabled").await;
    assert_eq!(result.unwrap()["text"], r#"{"answer":"fixture"}"#);
    assert!(tmp.path().join("home/called").exists());
}

#[tokio::test]
async fn codex_remote_control_and_unknown_notifications_fail_closed() {
    for case in ["remote-connected", "remote-enrolled", "unknown-notification"] {
        let (result, tmp) = scenario("codex", case).await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(!tmp.path().join("home/called").exists());
        assert!(!message.contains("secret-token") && !message.contains("secret-value")
            && !message.contains("synthetic-enrollment"));
        if case == "unknown-notification" {
            assert!(message.contains("unknown method sha256:"));
        } else {
            assert!(message.contains("remoteControl/status/changed"));
        }
    }
    let (result, tmp) = scenario("codex", "remote-connected-during-turn").await;
    assert!(result.is_err());
    assert!(tmp.path().join("home/called").exists());
}

#[test]
fn native_acceptance_is_exact_profile_model_and_driver() {
    let accepted = json!({"fingerprint":"original","driver":"agy","model":"fixture"});
    assert!(acceptance_matches(&accepted, "original", "agy", "fixture"));
    assert!(!acceptance_matches(&accepted, "updated", "agy", "fixture"));
    assert!(!acceptance_matches(&accepted, "original", "claude", "fixture"));
    assert!(!acceptance_matches(&accepted, "original", "agy", "other"));
}

#[test]
fn explicit_independent_account_groups_can_overlap_but_shared_or_unknown_accounts_cannot() {
    let root = tempfile::tempdir().unwrap();
    let state = State::open(&root.path().join("private")).unwrap();
    let a = lock_execution_groups(&state, &[("codex".into(), Some("account-a".into()))], true).unwrap();
    let b = lock_execution_groups(&state, &[("codex".into(), Some("account-b".into()))], true).unwrap();
    assert!(lock_execution_groups(&state, &[("codex".into(), Some("account-a".into()))], true).is_err());
    assert!(lock_execution_groups(&state, &[("codex".into(), None)], true).is_err());
    assert!(state.lock("cli-subscription").is_err(), "configuration cannot change mid-job");
    drop(a);
    drop(b);
    let unknown = lock_execution_groups(&state, &[("codex".into(), None)], true).unwrap();
    assert!(lock_execution_groups(&state, &[("codex".into(), Some("account-b".into()))], true).is_err());
    drop(unknown);
    assert!(lock_execution_groups(&state, &[("codex".into(), Some("account-b".into()))], true).is_ok());
    assert!(lock_execution_groups(&state, &[("codex".into(), Some("../escape".into()))], true).is_err());
}

#[tokio::test]
async fn isolated_cli_sessions_overlap_and_exclude_mutation() {
    // Same credential-free gateway profile, then six independent native
    // account groups of one driver, sharing the same mutation fence.
    for distinct_accounts in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::open(&tmp.path().join("private")).unwrap();
        let mut jobs = tokio::task::JoinSet::new();
        let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(7));
        for id in 0..6 {
            let state = state.clone();
            let barrier = barrier.clone();
            jobs.spawn(async move {
                let groups = if distinct_accounts { vec![("codex".into(), Some(format!("account-{id}")))] } else { Vec::new() };
                let _permit = lock_execution_groups(&state, &groups, true).unwrap();
                let dir = tempfile::tempdir().unwrap();
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.args(["-ec", "printf '%s' \"$1\" > result; read line; test \"$line\" = release", "fixture", &id.to_string()])
                    .current_dir(dir.path()).stdin(Stdio::piped()).process_group(0).kill_on_drop(true);
                let mut process = Process::start(&mut cmd).unwrap();
                let mut input = process.take_stdin().unwrap();
                tokio::time::timeout(Duration::from_secs(4), async {
                    while !dir.path().join("result").is_file() { tokio::time::sleep(Duration::from_millis(10)).await; }
                }).await.unwrap();
                barrier.wait().await;
                input.write_all(b"release\n").await.unwrap();
                input.shutdown().await.unwrap();
                assert!(process.wait().await.unwrap().success());
                assert_eq!(fs::read_to_string(dir.path().join("result")).unwrap(), id.to_string());
            });
        }
        tokio::time::timeout(Duration::from_secs(6), barrier.wait()).await.unwrap();
        // The root operator mutation cannot run while any child owns a guard.
        // Individual jobs may now begin to exit, so use a second barrier below
        // in the controller fixture for exact observation during execution.
        while let Some(result) = jobs.join_next().await { result.unwrap(); }
        assert!(state.lock("cli-subscription").is_ok());
    }
}

#[test]
fn native_acceptance_supports_multiple_exact_models_and_legacy_receipts() {
    let legacy = json!({"fingerprint":"f","driver":"agy","model":"one"});
    assert!(acceptance_matches(&legacy,"f","agy","one"));
    let many = json!({"fingerprint":"f","driver":"agy","models":["one","two"]});
    assert!(acceptance_matches(&many,"f","agy","one"));
    assert!(acceptance_matches(&many,"f","agy","two"));
    assert!(!acceptance_matches(&many,"changed","agy","two"));
    assert!(!acceptance_matches(&many,"f","agy","other"));
    assert!(!acceptance_matches(&json!({"fingerprint":"f","driver":"agy","models":["*"]}),"f","agy","*"));
}

#[test]
fn bounded_diagnostic_can_reserve_absent_cli_only_as_serial_never_parallel() {
    let tmp = tempfile::tempdir().unwrap();
    let state = State::open(&tmp.path().join("private")).unwrap();
    let p = crate::controller_probe::ProbePolicy { profile:"missing-test-cli", driver:"codex", model:"fixture" };
    assert!(!profile_configured(&state,p.profile,p.driver));
    assert_eq!(execution_group(&state,p.profile,p.driver).unwrap(),Some(("codex".into(),None)));
    let _permit=reserve_profiles(&state,&[p]).unwrap();
    assert!(subscription_lock(&state,"missing-test-cli","codex").is_err());
}

#[tokio::test]
async fn nonzero_cli_exit_is_typed_without_leaking_output() {
    let mut cmd=tokio::process::Command::new("/bin/sh");
    cmd.args(["-c","printf private-output; exit 23"])
        .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null()).process_group(0).kill_on_drop(true);
    let error=super::capture_command(&mut cmd,b"").await.unwrap_err();
    assert_eq!(error.downcast_ref::<crate::managed_jail::ExecutionExit>().and_then(|e|e.code),Some(23));
    assert!(!error.to_string().contains("private-output"));
}

#[tokio::test]
async fn native_stream_process_preserves_terminal_usage_after_large_tool_trace() {
    let dir=tempfile::tempdir().unwrap();
    let script=dir.path().join("native.py");
    fs::write(&script,r#"
import json,sys
def event(value):
    print(json.dumps(value),flush=True)
event({"type":"thread.started","thread_id":"fixture"})
event({"type":"turn.started"})
for n in range(20):
    event({"type":"item.completed","item":{"type":"command_execution","aggregated_output":"x"*100000}})
event({"type":"turn.completed","usage":{"input_tokens":12,"cached_input_tokens":7,"output_tokens":3}})
"#).unwrap();
    let profile=Profile {driver:"codex".into(),executable:script,home:dir.path().into(),version:"fixture".into(),tool_domains:vec![]};
    let invocation=Invocation{profile:&profile,scratch:dir.path(),transport:Transport::Fixture,_agy_config_guard:None};
    let result=codex::native_agent(&invocation,&[]).await.unwrap();
    assert_eq!(result["outcome"],"completed");
    assert_eq!(result["usage"]["cache_read_input_tokens"],7);
    assert!(result.to_string().len()<512,"raw tool trace must not enter result");
}

#[tokio::test]
async fn native_agent_process_uses_no_model_flag_for_native_default() {
    let dir=tempfile::tempdir().unwrap();
    let script=dir.path().join("native.py");
    fs::write(&script,r#"
import json,sys
assert sys.argv[1:] == [], 'an override reached native CLI'
print(json.dumps({"type":"thread.started","thread_id":"fixture"}))
print(json.dumps({"type":"turn.started"}))
print(json.dumps({"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":3}}))
"#).unwrap();
    let profile=Profile {driver:"codex".into(),executable:script,home:dir.path().into(),version:"fixture".into(),tool_domains:vec![]};
    let invocation=Invocation{profile:&profile,scratch:dir.path(),transport:Transport::Fixture,_agy_config_guard:None};
    let job:Job=serde_json::from_value(json!({"provider":"fixture","model":"","input":"test","instructions":""})).unwrap();
    let args:Vec<_>=job.cli_model_args().collect();
    let response=codex::native_agent(&invocation,&args).await.unwrap();
    assert_eq!(response["outcome"],"completed");
    assert!(response.get("meta").is_none());
}

#[tokio::test]
async fn native_process_nonzero_exit_keeps_terminal_json_without_leaking_body() {
    let dir=tempfile::tempdir().unwrap();
    let script=dir.path().join("native.py");
    fs::write(&script,r#"
import json,sys
print(json.dumps({"type":"result","is_error":True,"subtype":"error_during_execution","api_error_status":401,"result":"private upstream body"}))
sys.exit(1)
"#).unwrap();
    let profile=Profile{driver:"claude".into(),executable:script,home:dir.path().into(),version:"fixture".into(),tool_domains:vec![]};
    let invocation=Invocation{profile:&profile,scratch:dir.path(),transport:Transport::Fixture,_agy_config_guard:None};
    let (status,bytes)=invocation.capture_observed(&[],b"").await.unwrap();
    let result=headless::claude_observation(&decode(&bytes).unwrap(),"fixture",status.code().unwrap());
    assert_eq!(result["provider_error"]["category"],"auth");
    assert_eq!(result["exit_code"],1);
    assert!(!result.to_string().contains("private"));
}
