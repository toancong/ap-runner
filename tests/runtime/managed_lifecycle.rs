//! Real Linux lifecycle checks using the same jail/session and process wrappers
//! as remote execution. This module is included by managed_jail.rs only in tests.
use super::*;
use crate::controller_guard::{GuardState, LeaseUpdate, supervise};
use crate::controller_probe::{RestartState, reserve_probe};
use std::time::Duration;

const PROFILE: &str = "default";
const START_LIMIT: Duration = Duration::from_secs(8);

async fn offline_jail(workspace: &Path, seconds: u64) -> ManagedJail {
    // Require the operator's offline profile, rather than altering a deployed
    // profile or silently accepting an online configuration for this test.
    let policy = Path::new("/etc/ap-runner/network-profiles/default.json");
    let value: serde_json::Value = serde_json::from_slice(
        &fs::read(operator_file(policy).expect("provision the default offline test profile")).unwrap(),
    ).unwrap();
    assert_eq!(value, serde_json::json!({"mode":"offline"}));
    let mut jail = build_jail(PROFILE, seconds, "/workspace", Route::Api).await
        .expect("run as the dedicated non-root service user on a provisioned Linux host");
    jail.bind_rw(workspace, "/workspace").unwrap();
    jail
}

fn heartbeat_command(jail: &ManagedJail) -> Command {
    let mut command = jail.command(Path::new("/bin/sh"));
    // A background descendant must stop, not merely the primary shell.
    command.args(["-ec", r#"
        (
            while :; do
                printf x >> /workspace/heartbeat
                /bin/sleep 0.10
            done
        ) &
        wait
    "#]);
    command
}

async fn wait_for_heartbeat(path: &Path) {
    tokio::time::timeout(START_LIMIT, async {
        while !fs::metadata(path).is_ok_and(|m| m.len() >= 2) {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await.expect("managed background child did not start");
}

async fn assert_heartbeat_stopped(path: &Path) {
    // Account for asynchronous process reaping before checking that no
    // descendant continues to mutate output after cancellation.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let before = fs::metadata(path).unwrap().len();
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(fs::metadata(path).unwrap().len(), before, "jail descendant still running");
}

#[tokio::test]
#[ignore = "requires provisioned default offline policy, service identity, NsJail and user namespaces"]
async fn real_managed_deadline_stops_descendants() {
    let scratch = private_scratch("runner-deadline-test-").unwrap();
    let path = scratch.path().join("heartbeat");
    let jail = offline_jail(scratch.path(), 12).await;
    let mut process = Process::start(&mut heartbeat_command(&jail)).unwrap();
    wait_for_heartbeat(&path).await;
    // Exercise the same future-drop behavior as the managed attempt deadline.
    let result = tokio::time::timeout(Duration::from_millis(250), async move {
        process.wait().await.unwrap()
    }).await;
    assert!(result.is_err(), "workload completed before the attempt deadline");
    drop(jail);
    assert_heartbeat_stopped(&path).await;
    let root = scratch.path().to_owned();
    drop(scratch);
    assert!(!root.exists(), "private scratch was not removed");
}

#[tokio::test]
#[ignore = "requires provisioned default offline policy, service identity, NsJail and user namespaces"]
async fn real_managed_lease_stop_cancels_descendants() {
    let scratch = private_scratch("runner-cancel-test-").unwrap();
    let path = scratch.path().join("heartbeat");
    let jail = offline_jail(scratch.path(), 12).await;
    let mut process = Process::start(&mut heartbeat_command(&jail)).unwrap();
    wait_for_heartbeat(&path).await;
    let state = supervise(
        async move { process.wait().await.unwrap() },
        1, Duration::from_secs(3), Duration::from_millis(50),
        |_| async { LeaseUpdate::Stop },
    ).await;
    assert!(matches!(state, GuardState::Stopped));
    drop(jail);
    assert_heartbeat_stopped(&path).await;
    let root = scratch.path().to_owned();
    drop(scratch);
    assert!(!root.exists(), "private scratch was not removed");
}

#[tokio::test]
#[ignore = "requires provisioned default offline policy, service identity, NsJail and user namespaces"]
async fn real_managed_shell_failure_and_kernel_deadline() {
    let scratch = private_scratch("runner-exit-test-").unwrap();
    let path = scratch.path().join("heartbeat");
    let jail = offline_jail(scratch.path(), 3).await;
    let mut command = heartbeat_command(&jail);
    let started = std::time::Instant::now();
    let mut process = Process::start(&mut command).unwrap();
    wait_for_heartbeat(&path).await;
    // A real NsJail time_limit must stop the infinite process even without
    // cancellation from the Rust call site. Outer timeout is only test safety.
    let status = tokio::time::timeout(Duration::from_secs(7), process.wait()).await
        .expect("NsJail failed to enforce its deadline").unwrap();
    assert!(!status.success(), "deadline was reported as a successful exit");
    assert!(started.elapsed() < Duration::from_secs(7));
    drop(process);
    drop(jail);
    assert_heartbeat_stopped(&path).await;

    let jail = offline_jail(scratch.path(), 10).await;
    let mut command = jail.command(Path::new("/bin/sh"));
    command.args(["-ec", "printf normal > /workspace/result; exit 17"]);
    let mut process = Process::start(&mut command).unwrap();
    let status = tokio::time::timeout(START_LIMIT, process.wait()).await.unwrap().unwrap();
    assert!(!status.success(), "non-zero workload exit was ignored");
    assert_eq!(fs::read(scratch.path().join("result")).unwrap(), b"normal");
}

// Observe actual Linux processes without relying on PID uniqueness after a
// crash. The start-time guards against mistaking unrelated PID reuse for a
// leaked helper. A zombie has already relinquished execution and namespaces.
fn process_identity(pid: u32) -> Option<(char, u64)> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields = stat.rsplit_once(')')?.1.split_whitespace().collect::<Vec<_>>();
    let state = fields.first()?.chars().next()?;
    let started = fields.get(19)?.parse().ok()?;
    Some((state, started))
}

fn managed_children(pid: u32) -> Vec<(u32, u64)> {
    let mut children = std::collections::BTreeSet::new();
    for thread in fs::read_dir(format!("/proc/{pid}/task")).unwrap() {
        let Ok(thread) = thread else { continue };
        let Ok(list) = fs::read_to_string(thread.path().join("children")) else { continue };
        for value in list.split_whitespace() {
            if let Ok(child) = value.parse::<u32>() {
                if let Some((_, started)) = process_identity(child) {
                    children.insert((child, started));
                }
            }
        }
    }
    children.into_iter().collect()
}

async fn assert_children_stopped(children: &[(u32, u64)]) {
    tokio::time::timeout(Duration::from_secs(3), async {
        while children.iter().any(|(pid, started)| process_identity(*pid)
            .is_some_and(|(state, current)| current == *started && state != 'Z'))
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.expect("a managed launcher or namespace keeper survived runner crash");
}

// This ignored test is only the subprocess launched by the crash test below.
// It is deliberately not selected by the documented acceptance command.
#[tokio::test]
#[ignore = "crash-test subprocess; invoke real_managed_runner_crash_recovery instead"]
async fn crash_test_child() {
    let parent = std::env::var_os("RUNNER_TEST_CRASH_WORKSPACE")
        .map(PathBuf::from).expect("run the parent crash test");
    let state = parent.join("state");
    let id = std::env::var("RUNNER_TEST_CRASH_ID").expect("missing synthetic test ID");
    assert_eq!(reserve_probe(&state, &id).unwrap(), RestartState::New);
    let workspace = parent.join("workspace");
    let jail = offline_jail(&workspace, 20).await;
    let mut process = Process::start(&mut heartbeat_command(&jail)).unwrap();
    let _ = process.wait().await;
}

#[tokio::test]
#[ignore = "requires provisioned default offline policy, service identity, NsJail and user namespaces"]
async fn real_managed_runner_crash_recovery() {
    let scratch = private_scratch("runner-crash-test-").unwrap();
    let workspace = scratch.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let heartbeat = workspace.join("heartbeat");
    let id = uuid::Uuid::new_v4().to_string();
    // A separate OS process is essential: dropping a Tokio future is not
    // equivalent to SIGKILL, where destructors cannot run.
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "managed_jail::lifecycle_runtime::crash_test_child"])
        .env_clear()
        .env("RUNNER_TEST_CRASH_WORKSPACE", scratch.path())
        .env("RUNNER_TEST_CRASH_ID", &id)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
        .kill_on_drop(true).spawn().unwrap();
    wait_for_heartbeat(&heartbeat).await;
    assert!(child.try_wait().unwrap().is_none());
    let children = managed_children(child.id().unwrap());
    assert!(children.len() >= 2, "expected a real launcher and network keeper");
    // Explicitly kill only our child test process. The 20-second NsJail
    // deadline limits any orphaned test workload if the invariant fails.
    child.kill().await.unwrap();
    assert_children_stopped(&children).await;
    assert_heartbeat_stopped(&heartbeat).await;
    // Restart must never resubmit a started attempt based on missing receipt.
    assert_eq!(reserve_probe(&scratch.path().join("state"), &id).unwrap(), RestartState::Uncertain);
    // A fresh attempt uses an isolated network and workspace.
    let new = private_scratch("runner-restart-test-").unwrap();
    let jail = offline_jail(new.path(), 10).await;
    let mut command = jail.command(Path::new("/bin/sh"));
    command.args(["-ec", "test ! -e /workspace/heartbeat; printf fresh > /workspace/result"]);
    let mut process = Process::start(&mut command).unwrap();
    let status = tokio::time::timeout(START_LIMIT, process.wait()).await.unwrap().unwrap();
    assert!(status.success());
    assert_eq!(fs::read(new.path().join("result")).unwrap(), b"fresh");
}
