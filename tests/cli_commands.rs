use std::process::Command;

#[test]
fn binary_registers_execution_commands() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["register", "doctor", "codex-auth", "cli-auth", "discover", "summary", "daemon", "worker", "execute-job", "controller-enroll", "controller-refresh", "controller-heartbeat", "controller-probe", "controller-json-once", "controller-json-loop"] {
        let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
            .env_clear()
            .current_dir(dir.path())
            .arg(command)
            .arg("--help")
            .output()
            .expect("start binary");
        assert!(output.status.success(), "command {command}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains(command), "missing command {command}: {stdout}");
    }
}

#[test]
fn doctor_rejects_invalid_profile_without_echoing_input() {
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear()
        .args(["doctor", "--profile", "../private-placeholder"])
        .output()
        .expect("start doctor");
    assert!(!output.status.success());
    let diagnostics = [output.stdout, output.stderr].concat();
    let diagnostics = String::from_utf8_lossy(&diagnostics);
    assert!(diagnostics.contains("Invalid managed profile identifier."));
    assert!(!diagnostics.contains("private-placeholder"));
}

#[test]
fn doctor_reports_missing_workspace_policy_without_starting_a_provider() {
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear()
        .args(["doctor", "--mode", "cli_agent", "--profile", "absent-test-policy"])
        .output()
        .expect("start doctor");
    assert!(!output.status.success());
    let diagnostics = [output.stdout, output.stderr].concat();
    let diagnostics = String::from_utf8_lossy(&diagnostics);
    assert!(diagnostics.contains("run the host setup check") || diagnostics.contains("dedicated non-root Runner user"));
}

#[test]
fn codex_auth_login_refuses_noninteractive_invocation_before_opening_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("uncreated-state");
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear()
        .args(["codex-auth", "--profile", "codex", "--action", "login", "--state"])
        .arg(&state)
        .output()
        .expect("start codex-auth");
    assert!(!output.status.success());
    let diagnostics = [output.stdout, output.stderr].concat();
    assert!(String::from_utf8_lossy(&diagnostics).contains("requires a private interactive terminal"));
    assert!(!state.exists());
}

#[test]
fn codex_auth_rejects_unknown_actions_without_opening_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("uncreated-state");
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear()
        .args(["codex-auth", "--profile", "codex", "--action", "exec", "--state"])
        .arg(&state)
        .output()
        .expect("start codex-auth");
    assert!(!output.status.success());
    let diagnostics = [output.stdout, output.stderr].concat();
    assert!(String::from_utf8_lossy(&diagnostics).contains("Choose login, logout, or status."));
    assert!(!state.exists());
}

#[test]
fn live_doctor_needs_an_explicit_workspace_mode() {
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["doctor", "--live-model", "unused"]).output().unwrap();
    assert!(!output.status.success());
    let bytes = [output.stdout, output.stderr].concat();
    let diagnostics = String::from_utf8_lossy(&bytes);
    assert!(diagnostics.contains("--mode cli_agent"));
    assert!(!diagnostics.contains("Ready"));
}

#[test]
fn discovery_does_not_execute_a_path_candidate() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("executed");
    for name in ["codex", "agy", "claude"] {
        let file = dir.path().join(name);
        std::fs::write(&file, format!("#!/bin/sh\n: > {}\n", marker.display())).unwrap();
        std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().env("PATH", dir.path()).arg("discover").output().unwrap();
    assert!(output.status.success());
    let found: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    for name in ["codex", "agy", "claude"] {
        let record = found.as_array().unwrap().iter().find(|v| v["name"] == name).unwrap();
        assert_eq!(record["installed"], true);
        assert_eq!(record["executable"], dir.path().join(name).to_str().unwrap());
        assert!(record["instructions"].as_str().unwrap().starts_with("https://"));
    }
    assert!(!marker.exists());
}
