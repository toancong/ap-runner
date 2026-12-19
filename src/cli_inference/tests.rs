use super::*;

async fn scenario(driver: &str, case: &str) -> (Result<Value>, tempfile::TempDir) {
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
    let profile_file = base.path().join("profile.json");
    State::write(
        &profile_file,
        &Profile {
            driver: driver.into(),
            executable,
            home,
            version: "fixture 1".into(),
        },
    )
    .unwrap();
    let root = base.path().join("state");
    configure(&root, "fixture", &profile_file).unwrap();
    let model = if driver == "agy" {
        "gemini-fixture"
    } else {
        "fixture-model"
    };
    let job: Job = serde_json::from_value(json!({"provider":"fixture","model":model,
        "input":"fixture prompt","instructions":"","timeout":15,"max_steps":1,"max_tokens":128}))
    .unwrap();
    let value = execute(&root, &job, driver, &json!({"type":"object"})).await;
    (value, base)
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
