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
    let job: Job = serde_json::from_value(json!({"provider":"fixture","model":"fixture-model",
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
        execute_with(&invocation, &job, driver, &schema).await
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
        execute(&root, &job, driver, &schema).await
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
    let error = execute(root.path(), &job, "agy", &schema).await.unwrap();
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
    let a = lock_subscription_group(&state, Some("account-a")).unwrap();
    let b = lock_subscription_group(&state, Some("account-b")).unwrap();
    assert!(lock_subscription_group(&state, Some("account-a")).is_err());
    assert!(lock_subscription_group(&state, None).is_err());
    assert!(state.lock("cli-subscription").is_err(), "configuration cannot change mid-job");
    drop(a);
    drop(b);
    let unknown = lock_subscription_group(&state, None).unwrap();
    assert!(lock_subscription_group(&state, Some("account-b")).is_err());
    drop(unknown);
    assert!(lock_subscription_group(&state, Some("account-b")).is_ok());
    assert!(lock_subscription_group(&state, Some("../escape")).is_err());
}
