//! Opt-in live acceptance; no vendor calls occur in ordinary cargo test.
//! Execute as dedicated runner identity with provisioned, authenticated profiles.
//! The supplied model is operator-selected and may incur charges.
use ap_runner::{controller::Store, controller_jobs::JobLedger};
use std::{env, path::{Path, PathBuf}, process::{Command, Stdio}};

fn runner() -> PathBuf {
    env::var_os("RUNNER_ACCEPTANCE_BINARY").map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_BIN_EXE_ap-runner")))
}

fn required(name: &str) -> String {
    let value = env::var(name).unwrap_or_else(|_| panic!("Set {name} for this explicit acceptance test"));
    assert!(!value.trim().is_empty(), "Empty {name}");
    value
}

fn state() -> PathBuf {
    PathBuf::from(env::var_os("RUNNER_ACCEPTANCE_STATE").unwrap_or_else(|| "/var/lib/ap-runner".into()))
}

fn native(driver: &str, live: bool) {
    let prefix = format!("RUNNER_ACCEPTANCE_{}", driver.to_uppercase());
    let profile = env::var(format!("{prefix}_PROFILE")).unwrap_or_else(|_| driver.into());
    assert!(!profile.is_empty() && profile.len() <= 64
        && profile.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid acceptance profile");
    // Reject gateways: a successful gateway response is not direct
    // subscription acceptance. Do not inspect the provider credential home.
    let path = Path::new("/etc/ap-runner/network-profiles").join(format!("{profile}.json"));
    let policy: serde_json::Value = serde_json::from_slice(
        &std::fs::read(path).expect("Provision native public Internet policy")
    ).unwrap();
    assert_eq!(policy["mode"], "public_internet", "not a direct native profile");
    let mut command = Command::new(runner());
    command.args(["doctor", "--mode", "cli_agent", "--driver", driver, "--profile", &profile])
        .arg("--state").arg(state())
        .stdin(Stdio::null());
    if live {
        command.arg("--live-model").arg(required(&format!("{prefix}_MODEL")));
    }
    let output = command.output().expect("invoke production Doctor");
    // Do not echo vendor diagnostics in test failures or CI logs.
    assert!(output.status.success(), "{driver} Doctor failed: run it privately on the configured host");
    let text = String::from_utf8(output.stdout).unwrap();
    if live {
        assert!(text.contains("Live workspace challenge passed."),
                "Doctor did not verify the random challenge with native file tools");
    } else {
        assert!(text.contains("Authenticated locally"), "native local authentication not verified");
        if driver == "codex" {
            assert!(text.contains("Native sandbox canary passed"), "nested sandbox canary not verified");
        } else {
            assert!(text.contains("Nested native boundary requires explicit live acceptance; no readiness claim."),
                    "local diagnostics must not misrepresent live nested sandbox evidence");
            assert!(!text.contains("Native sandbox canary passed"));
        }
        assert!(!text.contains("Live workspace challenge passed."), "unexpected billable verification");
    }
}

#[test]
#[ignore = "requires operator-installed/authenticated Codex and real managed Linux runtime"]
fn real_codex_native_sandbox() { native("codex", false); }
#[test]
#[ignore = "requires operator-installed/authenticated Claude and real outer NsJail; nested tool proof is live-only"]
fn real_claude_local_readiness() { native("claude", false); }
#[test]
#[ignore = "requires operator-installed/authenticated AGY and real outer NsJail; nested tool proof is live-only"]
fn real_agy_local_readiness() { native("agy", false); }
#[test]
#[ignore = "billable explicit Codex subscription acceptance; requires configured model"]
fn live_codex_subscription() { native("codex", true); }
#[test]
#[ignore = "billable explicit Claude subscription acceptance; requires configured model"]
fn live_claude_subscription() { native("claude", true); }
#[test]
#[ignore = "billable explicit AGY subscription acceptance; requires configured model"]
fn live_agy_subscription() { native("agy", true); }

#[test]
#[ignore = "billable API acceptance; requires dedicated enrolled test registration and one queued JSON job"]
fn live_api_controller_job() {
    let alias = required("RUNNER_ACCEPTANCE_API_ALIAS");
    let registration = required("RUNNER_ACCEPTANCE_API_REGISTRATION");
    let key = required("RUNNER_ACCEPTANCE_API_JOB_KEY");
    let profile = required("RUNNER_ACCEPTANCE_API_PROFILE");
    let driver = required("RUNNER_ACCEPTANCE_API_DRIVER");
    let model = required("RUNNER_ACCEPTANCE_API_MODEL");
    let challenge = required("RUNNER_ACCEPTANCE_API_CHALLENGE");
    let root = state();
    let store = Store::open(&root).unwrap();
    assert_eq!(store.alias_info(&alias).unwrap().registration_id, registration);
    let scope = store.job_scope(&alias).unwrap();
    let ledger = JobLedger::open(&root).unwrap();
    assert!(ledger.get(&scope, &key).unwrap().is_none(), "require a fresh job; not a prior receipt");
    let status = Command::new(runner())
        .args(["controller-json-once", "--alias", &alias, "--profile", &profile, "--driver", &driver, "--model", &model])
        .arg("--state").arg(&root)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .status().expect("invoke production controller dispatch");
    assert!(status.success());
    let record = ledger.get(&scope, &key).unwrap().expect("controller did not offer the exact expected job");
    let receipt = record.receipt().expect("missing durable receipt");
    assert_eq!(receipt["outcome"], "completed");
    assert_eq!(receipt["provider_driver"], driver);
    // Providers may resolve a requested alias to a specific model revision.
    let receipt_model = env::var("RUNNER_ACCEPTANCE_API_RECEIPT_MODEL").unwrap_or(model);
    assert_eq!(receipt["model"], receipt_model);
    // The fixture requests {"proof":"<fresh random challenge>"}.
    // Compare the actual returned JSON, rather than trusting command exit.
    let expected = serde_json::json!({"proof":challenge});
    let value = &receipt["result"]["json_value"];
    assert_eq!(value, &expected, "wrong provider proof");
}

/// Run this observer before starting two dedicated controller canaries. It
/// never creates or mutates jobs and does not launch provider work by itself.
#[test]
#[ignore = "explicit live test: two isolated aliases and six fresh queued provider jobs"]
fn live_concurrent_controller_jobs() {
    use serde_json::Value;
    use std::time::{Duration, Instant};
    let cases: Vec<Value> = serde_json::from_str(&required("RUNNER_ACCEPTANCE_CONCURRENT_JOBS")).unwrap();
    assert_eq!(cases.len(),2);
    assert_eq!(cases[0]["jobs"].as_array().unwrap().len(),4);
    assert_eq!(cases[1]["jobs"].as_array().unwrap().len(),2);
    let root=state();
    let store=Store::open(&root).unwrap();
    let ledger=JobLedger::open(&root).unwrap();
    let aliases=cases.iter().map(|c|c["alias"].as_str().unwrap()).collect::<Vec<_>>();
    assert_ne!(aliases[0],aliases[1]);
    let scopes=aliases.iter().map(|alias|store.job_scope(alias).unwrap()).collect::<Vec<_>>();
    let mut keys=std::collections::HashSet::new();
    for (index,case) in cases.iter().enumerate() {
        assert_eq!(store.alias_info(aliases[index]).unwrap().config.capacity,if index==0 {4} else {2});
        for job in case["jobs"].as_array().unwrap() {
            let key=job["job_key"].as_str().unwrap();
            assert!(keys.insert((aliases[index],key)),"duplicate expected job");
            assert!(job["proof"].as_str().is_some_and(|p|!p.is_empty()));
            assert!(ledger.get(&scopes[index],key).unwrap().is_none(),"require fresh canary jobs");
        }
    }
    let deadline=Instant::now()+Duration::from_secs(300);
    let mut overlapped=false;
    loop {
        let a=store.alias_info(aliases[0]).unwrap();
        let b=store.alias_info(aliases[1]).unwrap();
        if a.executing==4 && b.executing==2 { overlapped=true; }
        assert!(a.executing<=4 && b.executing<=2,"alias executing count exceeds its capacity");
        let mut completed=0;
        for (index,case) in cases.iter().enumerate() {
            for job in case["jobs"].as_array().unwrap() {
                let Some(record)=ledger.get(&scopes[index],job["job_key"].as_str().unwrap()).unwrap() else {continue;};
                let Some(receipt)=record.receipt() else {continue;};
                assert_eq!(receipt["outcome"],"completed","provider attempt did not complete");
                assert_eq!(receipt["result"]["json_value"]["proof"],job["proof"]);
                completed+=1;
            }
        }
        if completed==6 {break;}
        assert!(Instant::now()<deadline,"provider acceptance timed out");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(overlapped,"six provider executions were never observed simultaneously");
}

/// Observe a fresh operator-authorized controller job, not a previously stored
/// receipt. Run the observer before allowing the dedicated daemon to poll.
fn observe_remote_receipt(alias:&str, key:&str, timeout:u64)->serde_json::Value {
    let root=state();
    let store=Store::open(&root).unwrap();
    let scope=store.job_scope(alias).unwrap();
    let ledger=JobLedger::open(&root).unwrap();
    assert!(ledger.get(&scope,key).unwrap().is_none(),"require a fresh controller job");
    let deadline=std::time::Instant::now()+std::time::Duration::from_secs(timeout);
    loop {
        if let Some(record)=ledger.get(&scope,key).unwrap() {
            if let Some(receipt)=record.receipt() { return receipt.clone(); }
        }
        assert!(std::time::Instant::now()<deadline,"fresh remote attempt timed out");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

fn remote_tool_check(native:bool) {
    let alias=required("RUNNER_ACCEPTANCE_TOOL_ALIAS");
    let key=required("RUNNER_ACCEPTANCE_TOOL_JOB");
    let driver=required("RUNNER_ACCEPTANCE_TOOL_DRIVER");
    let expected=required("RUNNER_ACCEPTANCE_TOOL_PROOF");
    if native { assert!(matches!(driver.as_str(),"codex"|"claude"|"agy")); }
    else { assert!(!matches!(driver.as_str(),"codex"|"claude"|"agy")); }
    // The controller fixture must only disclose the fresh random proof via
    // the authorized tool itself, never in input, schema, or instructions.
    let receipt=observe_remote_receipt(&alias,&key,300);
    assert_eq!(receipt["outcome"],"completed");
    assert_eq!(receipt["provider_driver"],driver);
    assert_eq!(receipt["result"]["json_value"]["proof"],expected);
    // Controller-side action ledger/receipt acceptance is checked separately.
}

#[test]
#[ignore="explicit live remote API tool acceptance; fresh controller challenge job"]
fn live_remote_api_tool() { remote_tool_check(false); }
#[test]
#[ignore="explicit live native CLI MCP acceptance; fresh controller challenge job"]
fn live_native_cli_mcp() { remote_tool_check(true); }

#[test]
#[ignore="explicit controller approval pause acceptance; verify action was not executed in controller ledger"]
fn live_remote_tool_approval_pause() {
    let receipt=observe_remote_receipt(&required("RUNNER_ACCEPTANCE_TOOL_ALIAS"),&required("RUNNER_ACCEPTANCE_TOOL_JOB"),300);
    assert_eq!(receipt["outcome"],"approval_required");
    assert_eq!(receipt["approval_ref"],required("RUNNER_ACCEPTANCE_APPROVAL_REF"));
    assert!(receipt.get("result").is_none());
}

#[test]
#[ignore="explicit live native artifact upload; verify fresh file downloaded from the authorized controller"]
fn live_remote_artifact_receipt() {
    use std::io::Read;
    let file=PathBuf::from(required("RUNNER_ACCEPTANCE_ARTIFACT_FILE"));
    let path=required("RUNNER_ACCEPTANCE_ARTIFACT_PATH");
    assert!(!file.exists(),"require a fresh file downloaded only after controller settlement");
    let receipt=observe_remote_receipt(&required("RUNNER_ACCEPTANCE_ARTIFACT_ALIAS"),&required("RUNNER_ACCEPTANCE_ARTIFACT_JOB"),600);
    assert_eq!(receipt["outcome"],"completed");
    let manifest=receipt["result"]["artifacts"].as_array().unwrap().iter().find(|v|v["path"]==path).expect("missing expected artifact");
    let deadline=std::time::Instant::now()+std::time::Duration::from_secs(180);
    while !file.is_file() {
        assert!(std::time::Instant::now()<deadline,"controller artifact was not delivered");
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // Operator supplies the final downloaded file, not a partially written path.
    let mut f=std::fs::File::open(file).unwrap();
    let mut bytes=0u64;
    let mut ctx=ring::digest::Context::new(&ring::digest::SHA256);
    let mut buffer=[0u8;65536];
    loop {
        let n=f.read(&mut buffer).unwrap(); if n==0 {break;}
        bytes+=n as u64;ctx.update(&buffer[..n]);
    }
    let hash=ctx.finish().as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>();
    assert_eq!(manifest["bytes"],bytes);
    assert_eq!(manifest["sha256"],hash);
}
