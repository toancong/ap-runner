use std::process::Command;

#[test]
fn binary_registers_execution_commands() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["register", "doctor", "discover", "summary", "daemon", "worker", "execute-job", "controller-enroll", "controller-refresh", "controller-heartbeat", "controller-probe", "controller-json-once", "controller-json-loop"] {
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
fn doctor_cannot_enable_workspace_agents() {
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear()
        .args(["doctor", "--mode", "cli_agent"])
        .output()
        .expect("start doctor");
    assert!(!output.status.success());
    let diagnostics = [output.stdout, output.stderr].concat();
    assert!(String::from_utf8_lossy(&diagnostics).contains("no provider was started"));
}
