use std::process::Command;

#[test]
fn binary_registers_execution_commands() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["register", "discover", "summary", "daemon", "worker", "execute-job", "controller-enroll", "controller-refresh", "controller-heartbeat", "controller-probe", "controller-json-once", "controller-json-loop"] {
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
