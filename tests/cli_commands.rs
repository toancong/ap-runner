use std::process::Command;

#[test]
fn binary_registers_execution_commands() {
    let dir = tempfile::tempdir().unwrap();
    for command in ["setup", "register", "configure", "unregister", "start", "stop", "restart", "status", "logs", "doctor", "codex-auth", "cli-auth", "discover", "summary", "daemon", "worker", "execute-job", "controller-enroll", "controller-refresh", "controller-heartbeat", "controller-probe", "controller-json-once", "controller-json-loop"] {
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


#[test]
fn registration_without_controller_on_noninteractive_default_fails_without_consuming_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("private-state");
    // Alias explicitly requested: never silently perform the legacy local-only registration.
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["register", "--alias", "controller-a", "--state"])
        .arg(&state).output().unwrap();
    assert!(!output.status.success());
    let text = String::from_utf8_lossy(&[output.stdout, output.stderr].concat()).into_owned();
    assert!(text.contains("Controller URL"));
    assert!(!state.join("identity.json").exists());
}

#[test]
fn status_reports_empty_private_state_without_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("private-state");
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["status", "--state"]).arg(&state).output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("Runner: Stopped"));
    assert!(text.contains("Total active jobs: 0"));
    assert!(text.contains("Total configured capacity: 0"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_binary_daemon_loads_new_aliases_and_drains() {
    use serde_json::{Value, json};
    use std::{collections::HashMap, process::Stdio, sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}}, time::{Duration, SystemTime, UNIX_EPOCH}};
    use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::TcpListener, process::Command as AsyncCommand};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/runner/v1/", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
    let records = seen.clone();
    let beta_failure_phase = Arc::new(AtomicUsize::new(0));
    let beta_failure_server = beta_failure_phase.clone();
    let server = tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let records = records.clone();
            let beta_failure = beta_failure_server.clone();
            tokio::spawn(async move {
                let mut bytes = Vec::new();
                while !bytes.ends_with(b"\r\n\r\n") {
                    let mut b = [0; 1];
                    socket.read_exact(&mut b).await.unwrap();
                    bytes.push(b[0]);
                    assert!(bytes.len() < 16384);
                }
                let header = String::from_utf8(bytes).unwrap();
                let endpoint = header.split_whitespace().nth(1).unwrap().rsplit('/').next().unwrap();
                let len: usize = header.lines().find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ").map(str::to_owned)).unwrap().parse().unwrap();
                let mut body = vec![0;len];
                socket.read_exact(&mut body).await.unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
                let session = |id: &str, generation: u64| json!({
                    "version":1, "registration_id":id, "credential_generation":generation, "token_type":"Bearer",
                    "access_token":format!("access-{id}-{generation}"), "refresh_token":format!("refresh-{id}-{generation}"),
                    "access_expires_at":now+600, "refresh_expires_at":now+3600
                });
                let (status, response) = match endpoint {
                    "enroll" => {
                        let token = request["enrollment_token"].as_str().unwrap();
                        if token == "deny" { (403,json!({})) }
                        else { (200, session(token.strip_prefix("fixture-").unwrap(),1)) }
                    }
                    "session" => {
                        let id = request["registration_id"].as_str().unwrap();
                        let token = request["refresh_token"].as_str().unwrap();
                        assert!(token.starts_with(&format!("refresh-{id}-")));
                        let generation: u64 = token.rsplit('-').next().unwrap().parse().unwrap();
                        if id == "beta" && beta_failure.load(Ordering::Acquire) == 0 {
                            (503, json!({"error":"private-response-body"}))
                        } else {
                            (200, session(id,generation+1))
                        }
                    }
                    "heartbeat" => {
                        let id = request["registration_id"].as_str().unwrap();
                        assert!(header.to_ascii_lowercase().contains(&format!("authorization: bearer access-{id}-")));
                        assert_eq!(request["capacity"],0); // no operator-approved execution profile
                        if id == "beta" && beta_failure.load(Ordering::Acquire) == 1 {
                            (503, json!({"error":"private-response-body"}))
                        } else {
                            *records.lock().unwrap().entry(id.to_owned()).or_default() += 1;
                            (200,json!({"version":1,"registration_id":id,"poll_after_seconds":1}))
                        }
                    }
                    _ => panic!("Registration-only aliases must not poll jobs"),
                };
                let body=response.to_string();
                socket.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            });
        }
    });
    let dir=tempfile::tempdir().unwrap();
    let state=dir.path().join("state");
    let command = |action: &str| {
        let mut cmd=AsyncCommand::new(env!("CARGO_BIN_EXE_ap-runner"));
        cmd.env_clear().current_dir(dir.path()).arg(action).arg("--state").arg(&state);
        cmd
    };
    async fn enrollment(mut cmd: AsyncCommand, token: &str) -> std::process::Output {
        let mut child=cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut input=child.stdin.take().unwrap();
        input.write_all(token.as_bytes()).await.unwrap();
        drop(input);
        child.wait_with_output().await.unwrap()
    }
    let mut first=command("register");first.args(["--alias","alpha","--capacity","4","--url",&url]);
    let out=enrollment(first,"fixture-alpha").await;
    assert!(out.status.success(),"{:?}",out);
    let mut second=command("register");second.args(["--alias","beta","--capacity","2","--url",&url]);
    assert!(enrollment(second,"fixture-beta").await.status.success());
    assert!(!state.join("identity.json").exists());
    let daemon=command("daemon").stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    async fn wait_for(seen:&Arc<Mutex<HashMap<String,usize>>>, id:&str) {
        tokio::time::timeout(Duration::from_secs(15),async {
            while !seen.lock().unwrap().contains_key(id) { tokio::time::sleep(Duration::from_millis(50)).await; }
        }).await.unwrap();
    }
    wait_for(&seen,"alpha").await;
    // A controller error must be actionable, but response bodies and secrets
    // must never appear in operator observations. Other aliases stay healthy.
    for (phase, expected_stage) in ["session", "heartbeat"].into_iter().enumerate() {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let output = command("status").arg("--json").output().await.unwrap();
                assert!(output.status.success());
                let snapshot: Value = serde_json::from_slice(&output.stdout).unwrap();
                if let Some(beta) = snapshot["controllers"].as_array().unwrap().iter()
                    .find(|v| v["alias"] == "beta" && v["connection"] == "reconnecting"
                        && v["connection_failure"]["stage"] == expected_stage) {
                    assert_eq!(beta["connection_failure"]["reason"], "http_rejected");
                    assert_eq!(beta["connection_failure"]["http_status"], 503);
                    assert!(beta["advertised_capacity"].is_null());
                    assert!(!String::from_utf8_lossy(&output.stdout).contains("private-response-body"));
                    assert!(snapshot["controllers"].as_array().unwrap().iter().any(|v|
                        v["alias"] == "alpha" && v["connection"] == "needs_configuration"));
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }).await.unwrap();
        beta_failure_phase.store(phase + 1, Ordering::Release);
    }
    wait_for(&seen,"beta").await;
    // Heartbeat success is observed only after the status snapshot is persisted.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = command("status").arg("--json").output().await.unwrap();
            let value: Value = serde_json::from_slice(&snapshot.stdout).unwrap();
            if value["controllers"].as_array().unwrap().iter().all(|v|
                v["connection"] == "needs_configuration" && v["connection_failure"].is_null()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }).await.unwrap();
    let status=command("status").output().await.unwrap();
    let text=String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("Runner: Running") && text.contains("Total configured capacity: 6"));
    assert!(!text.contains("fixture-") && !text.contains("refresh-") && !text.contains("access-"));
    let snapshot=command("status").arg("--json").output().await.unwrap();
    assert!(snapshot.status.success());
    let json:Value=serde_json::from_slice(&snapshot.stdout).expect("status JSON");
    assert_eq!(json["daemon_running"],true);
    assert!(json["uptime_seconds"].is_u64());
    assert!(json["host_resources"]["state_disk"]["available_bytes"].is_u64());
    for alias in json["controllers"].as_array().unwrap() {
        assert_eq!(alias["registration"],"enrolled");
        assert!(alias["last_heartbeat_at"].is_u64());
        assert_eq!(alias["pending"]["pending_receipts"],0);
        assert_eq!(alias["active_artifact_transfers"],0);
        assert_eq!(alias["capacity_limitation"],"no_approved_profiles");
    }
    let data=String::from_utf8_lossy(&snapshot.stdout);
    assert!(!data.contains("fixture-")&&!data.contains("refresh-")&&!data.contains("access-"));
    let changed=command("configure").args(["--alias","alpha","--capacity","3"]).output().await.unwrap();
    assert!(changed.status.success());
    let mut denied=command("register");denied.args(["--alias","alpha","--replace"]);
    assert!(!enrollment(denied,"deny").await.status.success());
    let store=ap_runner::controller::Store::open(&state).unwrap();
    assert_eq!(store.alias_info("alpha").unwrap().registration_id,"alpha");
    let old_scope=serde_json::to_value(store.job_scope("alpha").unwrap()).unwrap();
    let mut replace=command("register");replace.args(["--alias","alpha","--replace"]);
    assert!(enrollment(replace,"fixture-alpha2").await.status.success());
    wait_for(&seen,"alpha2").await;
    assert_eq!(store.alias_config("alpha").unwrap().capacity,3);
    let new_scope=serde_json::to_value(store.job_scope("alpha").unwrap()).unwrap();
    assert_eq!(new_scope["alias"],"alpha");
    assert_ne!(old_scope["incarnation"],new_scope["incarnation"]);
    let mut third=command("register");third.args(["--alias","gamma","--url",&url,"--capacity","1"]);
    assert!(enrollment(third,"fixture-gamma").await.status.success());
    wait_for(&seen,"gamma").await;
    assert!(command("unregister").args(["--alias","beta","--yes"]).output().await.unwrap().status.success());
    assert_eq!(store.aliases().unwrap(),vec!["alpha","gamma"]);
    let pid=daemon.id().unwrap() as libc::pid_t;
    assert_eq!(unsafe { libc::kill(pid,libc::SIGTERM) },0);
    let output=tokio::time::timeout(Duration::from_secs(20), daemon.wait_with_output()).await.unwrap().unwrap();
    assert!(output.status.success(),"{:?}",output);
    assert!(String::from_utf8_lossy(&output.stdout).contains("Runner drained."));
    let diagnostics = String::from_utf8_lossy(&output.stderr);
    assert!(!diagnostics.contains("private-response-body"));
    assert!(!diagnostics.contains("refresh-") && !diagnostics.contains("access-"));

    // Restart the actual daemon over the same state and controller sessions,
    // without re-enrolling either alias or restoring a removed alias.
    let prior = seen.lock().unwrap().clone();
    let restarted = command("daemon").stdout(Stdio::piped()).stderr(Stdio::piped())
        .kill_on_drop(true).spawn().unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let connected = {
                let records = seen.lock().unwrap();
                ["alpha2", "gamma"].iter().all(|id|
                    records.get(*id).copied().unwrap_or(0) > prior.get(*id).copied().unwrap_or(0))
            };
            if connected { break; }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    assert_eq!(store.aliases().unwrap(), vec!["alpha", "gamma"]);
    assert_eq!(store.alias_info("alpha").unwrap().registration_id, "alpha2");
    assert_eq!(store.alias_info("alpha").unwrap().config.capacity, 3);
    assert_eq!(seen.lock().unwrap().get("beta"), prior.get("beta"));
    assert_eq!(unsafe { libc::kill(restarted.id().unwrap() as libc::pid_t,libc::SIGTERM) },0);
    let restarted_output = tokio::time::timeout(Duration::from_secs(20),restarted.wait_with_output())
        .await.unwrap().unwrap();
    assert!(restarted_output.status.success());
    assert!(String::from_utf8_lossy(&restarted_output.stdout).contains("Runner drained."));
    server.abort();
}

#[test]
fn shared_profile_approval_reuses_existing_config_and_never_implies_readiness() {
    let tmp = tempfile::tempdir().unwrap();
    let state = tmp.path().join("private-state");
    let store = ap_runner::controller::Store::open(&state).unwrap();
    let profile = tmp.path().join("provider.json");
    std::fs::write(&profile, serde_json::json!({"driver":"openai-compatible","url":"https://example.test","key":"fixture-only"}).to_string()).unwrap();
    let configured = Command::new(env!("CARGO_BIN_EXE_ap-runner")).env_clear()
        .args(["configure-provider","--state"]).arg(&state)
        .args(["--name","shared-api","--file"]).arg(&profile).output().unwrap();
    assert!(configured.status.success(), "{:?}", configured.stderr);
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["configure","--state"]).arg(&state)
        .args(["--shared","--profile","shared-api"]).output().unwrap();
    assert!(output.status.success(), "{:?}", output.stderr);
    let policy = store.shared_profiles().unwrap();
    assert_eq!(policy.len(),1);
    assert_eq!(policy[0].driver,"openai-compatible");
    assert_eq!(policy[0].model,"*");
    let status = std::process::Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["status","--state"]).arg(&state).output().unwrap();
    assert!(status.status.success());
    let output = String::from_utf8(status.stdout).unwrap();
    assert!(output.contains("shared-api") && output.contains("not_inferred"));
    assert!(!output.contains("fixture-only"));
}

#[test]
fn state_format_reports_reader_and_writer_compatibility() {
    let output = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().arg("state-format").output().unwrap();
    assert!(output.status.success());
    let format: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(format, serde_json::json!({"minimum_read":1,"maximum_read":2,"write":2}));
}

#[test]
fn partial_observation_never_reports_unknown_active_jobs_as_zero() {
    use fs2::FileExt;
    use std::{fs::OpenOptions, os::unix::fs::OpenOptionsExt, time::{SystemTime, UNIX_EPOCH}};
    use ap_runner::controller::{Store, Session};
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let store = Store::open(&state).unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    store.enroll("alpha", "http://127.0.0.1:27010/runner/v1/", &Session {
        version: 1, registration_id: "alpha".into(), credential_generation: 1,
        token_type: "Bearer".into(), access_token: "private-access".into(),
        refresh_token: "private-refresh".into(), access_expires_at: now+600,
        refresh_expires_at: now+3600,
    }).unwrap();
    // Deterministically exercise the supervisor-start window before an
    // alias has published its first observation.
    let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true)
        .mode(0o600).open(state.join("daemon.lock")).unwrap();
    lock.lock_exclusive().unwrap();
    let status = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["status", "--json", "--state"]).arg(&state).output().unwrap();
    assert!(status.status.success());
    let value: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(value["daemon_running"], true);
    assert_eq!(value["partial"], true);
    assert!(value["controllers"][0]["claimed"].is_null());
    assert!(value["total_claimed"].is_null());
    let text = Command::new(env!("CARGO_BIN_EXE_ap-runner"))
        .env_clear().args(["status", "--state"]).arg(&state).output().unwrap();
    assert!(String::from_utf8_lossy(&text.stdout).contains("Total active jobs: unknown"));
}
