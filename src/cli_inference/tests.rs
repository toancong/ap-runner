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
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let profile = Profile {
        driver: driver.into(),
        executable,
        home,
        version: "fixture 1".into(),
    };
    let root = base.path().join("state");
    let model = if driver == "agy" {
        "gemini-fixture"
    } else {
        "fixture-model"
    };
    let job: Job = serde_json::from_value(json!({"provider":"fixture","model":model,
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
async fn three_restricted_cli_protocols_return_structured_json_and_usage() {
    for driver in ["claude", "agy", "codex"] {
        let (result, tmp) = scenario(driver, "positive").await;
        let result = result.unwrap();
        assert_eq!(result["text"], r#"{"answer":"fixture"}"#);
        assert_eq!(
            result["usage"]["input_tokens"],
            if driver == "claude" { 15 } else { 9 }
        );
        if driver == "agy" {
            assert!(tmp.path().join("home/cleaned").is_file());
        }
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
    for driver in ["agy", "codex"] {
        let (result, tmp) = scenario(driver, "native-event").await;
        assert!(result.is_err());
        if driver == "agy" {
            assert!(tmp.path().join("home/cleaned").is_file());
        }
    }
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
