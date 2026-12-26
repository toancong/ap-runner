//! A root-provisioned, per-profile NsJail boundary for remote execution.
//! A controller can never choose an executable, host mount, or jail flags.
use crate::{managed_network::Route, state::State};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt, DirBuilderExt},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

// Stop the entire owned process group if the timeout/lease guard drops the
// future. NsJail provides isolation; this guard manages the owned launcher.
pub(crate) struct Process {
    pub(crate) child: tokio::process::Child,
    group: i32,
}
#[derive(Debug)]
pub(crate) struct ExecutionExit { pub code:Option<i32> }
impl std::fmt::Display for ExecutionExit {
    fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result {
        match self.code { Some(code)=>write!(f,"Managed process exit {code}"), None=>f.write_str("Managed process terminated without exit code") }
    }
}
impl std::error::Error for ExecutionExit {}
impl Process {
    pub(crate) fn start(command: &mut Command) -> Result<Self> {
        let child = command.process_group(0).kill_on_drop(true).spawn()?;
        let group = i32::try_from(child.id().context("missing CLI pid")?)?;
        Ok(Self { child, group })
    }
    pub(crate) fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        // Observe exit without reaping the leader. Its reserved PID still
        // identifies our group while terminating any leftover descendants.
        // Never signal a group number after releasing that PID to the kernel.
        if self.group > 1 {
            loop {
                {
                let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
                let rc = unsafe { libc::waitid(libc::P_PID, self.group as libc::id_t,
                    info.as_mut_ptr(), libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
                if rc == 0 {
                    if unsafe { info.assume_init().si_pid() } != 0 {
                        unsafe { libc::kill(-self.group, libc::SIGKILL); }
                        self.group = 0;
                        break;
                    }
                } else {
                    let error = std::io::Error::last_os_error();
                    if error.raw_os_error() == Some(libc::ECHILD) {
                        // Already reaped: never signal the old group.
                        self.group = 0;
                        break;
                    }
                    if error.kind() != std::io::ErrorKind::Interrupted { return Err(error); }
                }
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }
        self.child.wait().await
    }
    pub(crate) async fn require_success(&mut self)->Result<()> {
        let status=self.wait().await?;
        if !status.success(){return Err(ExecutionExit{code:status.code()}.into());}
        Ok(())
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        if self.group > 1 {
            // SAFETY: negative PID addresses the newly-created child process group.
            unsafe {
                libc::kill(-self.group, libc::SIGKILL);
            }
        }
    }
}


const JAIL: &str = "/usr/bin/nsjail";
const PROFILES: &str = "/etc/ap-runner/cli-agents";

pub(crate) struct ManagedJail {
    jail: PathBuf,
    config: PathBuf,
    cwd: String,
    timeout: u64,
    options: Vec<(OsString, OsString)>,
    network: Option<crate::managed_network::NetworkSession>,
}

pub(crate) fn operator_file(path: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let meta = fs::metadata(&canonical)?;
    ensure!(
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o6022 == 0,
        "not an administrator-owned unprivileged file"
    );
    for ancestor in canonical.ancestors().skip(1) {
        let meta = fs::metadata(ancestor)?;
        ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "untrusted administrator directory"
        );
    }
    Ok(canonical)
}

fn operator_config(profile: &str) -> Result<(PathBuf, PathBuf)> {
    State::validate_id(profile).map_err(|_| anyhow::anyhow!("Invalid managed profile identifier."))?;
    // SAFETY: geteuid has no arguments or memory requirements.
    ensure!(unsafe { libc::geteuid() } != 0, "Run doctor as the dedicated non-root Runner user.");
    let jail = operator_file(Path::new(JAIL))
        .map_err(|_| anyhow::anyhow!("NsJail is missing or untrusted; run the host setup check."))?;
    let profile = Path::new(PROFILES).join(format!("{profile}.cfg"));
    let config = operator_file(&profile)
        .map_err(|_| anyhow::anyhow!("Jail profile is missing or untrusted; run the host setup check."))?;
    ensure!(config == profile, "Jail profile must be an administrator-owned regular file at its configured path.");
    Ok((jail, config))
}

pub(crate) fn configured(profile: &str) -> bool { operator_config(profile).is_ok() }

async fn build_jail(profile: &str, timeout: u64, cwd: &str, route: Route) -> Result<ManagedJail> {
    let (jail, config) = operator_config(profile)?;
    let network = crate::managed_network::NetworkSession::start(profile, route, timeout).await?;
    Ok(ManagedJail {
        jail,
        config,
        cwd: cwd.to_owned(),
        timeout,
        options: vec![],
        network: Some(network),
    })
}

pub(crate) async fn prepare(profile: &str, timeout: u64, cwd: &str, route: Route) -> Result<Option<ManagedJail>> {
    State::validate_id(profile)?;
    ensure!(
        matches!(cwd, "/runner-output" | "/workspace"),
        "unknown jail cwd"
    );
    ensure!((1..=crate::execution::MAX_JOB_SECONDS).contains(&timeout), "invalid jail deadline");
    Ok(build_jail(profile, timeout, cwd, route).await.ok())
}

/// The lifetime lock is outside the directory exposed to the sandbox, so a
/// job cannot unlink it, rename it, or keep another workspace alive.
const SCRATCH_PREFIX: &str = "ar-private-scratch-";
pub(crate) struct Scratch {
    root: Option<tempfile::TempDir>,
    _lease: crate::state::StateLock,
    work: PathBuf,
    retain_on_drop: bool,
}
impl Scratch {
    pub(crate) fn path(&self) -> &Path { &self.work }
    /// Preserve a failed transfer's private output for time-bounded operator
    /// diagnosis. No execution is replayed or promoted from retained files.
    pub(crate) fn preserve_interrupted_transfer(&mut self) { self.retain_on_drop = true; }
    pub(crate) fn delivered(&mut self) { self.retain_on_drop = false; }
    pub(crate) fn retain(&mut self) {
        if let Some(root) = self.root.take() {
            let _ = State::write(&root.path().join("retained.json"), &serde_json::json!({"reason":"artifact_transfer_failed"}));
            let _ = root.keep();
        }
    }
}
impl Drop for Scratch {
    fn drop(&mut self) {
        if self.retain_on_drop { self.retain(); }
    }
}

pub(crate) fn private_scratch(_purpose: &str) -> Result<Scratch> {
    let root = tempfile::Builder::new().prefix(SCRATCH_PREFIX)
        .permissions(fs::Permissions::from_mode(0o700)).tempdir_in("/tmp")?;
    let lock = crate::state::open_private_lock(&root.path().join("lease.lock"))?;
    fs2::FileExt::try_lock_exclusive(&lock)?;
    let work = root.path().join("work");
    fs::DirBuilder::new().mode(0o700).create(&work)?;
    Ok(Scratch { root: Some(root), _lease: crate::state::StateLock(lock), work, retain_on_drop: false })
}

/// Scan only our own, private, aged scratch roots. The lock excludes active
/// attempts including transfers. A crash releases it when the last launcher
/// exits; unacknowledged/unknown receipts remain independently durable.
pub(crate) fn cleanup_scratch(entry: fs::DirEntry, retention: std::time::Duration) -> Result<bool> {
    let name = entry.file_name();
    if !name.to_str().is_some_and(|name| name.starts_with(SCRATCH_PREFIX)) { return Ok(false); }
    let path = entry.path();
    let m = fs::symlink_metadata(&path)?;
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0
        || !m.modified()?.elapsed().is_ok_and(|age| age >= retention) { return Ok(false); }
    let lock = crate::state::open_private_lock(&path.join("lease.lock"))?;
    if fs2::FileExt::try_lock_exclusive(&lock).is_err() { return Ok(false); }
    let _lock = crate::state::StateLock(lock);
    // std's Linux remove_dir_all uses fd-relative traversal without following
    // symlinks; the sandbox was only ever given the inner work directory.
    fs::remove_dir_all(&path)?;
    Ok(true)
}

async fn doctor_mounts(jail: &mut ManagedJail) -> Result<Scratch> {
    let scratch = private_scratch("runner-doctor-")
        .context("Cannot create private scratch space; check /tmp permissions.")?;
    let (input, output, in_jail, out_jail) = if jail.cwd == "/runner-output" {
        let input = scratch.path().join("input");
        let output = scratch.path().join("output");
        fs::create_dir(&input)?;
        fs::create_dir(&output)?;
        jail.bind_ro(&input, "/runner-input")?;
        jail.bind_rw(&output, "/runner-output")?;
        (input, output, "/runner-input", "/runner-output")
    } else {
        jail.bind_rw(scratch.path(), "/workspace")?;
        let workspace = scratch.path().to_path_buf();
        (workspace.clone(), workspace, "/workspace", "/workspace")
    };
    fs::write(input.join("doctor-input"), b"runner-doctor")?;
    let host_only = private_scratch("runner-host-only-")?;
    let mut command = jail.command(Path::new("/bin/sh"));
    command.args([
        "-ec",
        r#"test "$(pwd -P)" = "$2"
           test ! -e "$4"
           test ! -e /run/docker.sock
           test ! -e /var/lib/ap-runner
           if test "$3" = gateway; then printf smoke > /runner-home/.doctor; fi
           /bin/cat "$1/doctor-input" > "$2/doctor-output""#,
        "runner-doctor",
        in_jail,
        out_jail,
        if jail.gateway().is_some() { "gateway" } else { "offline" },
    ]).arg(host_only.path());
    let status = tokio::time::timeout(std::time::Duration::from_secs(jail.timeout), command.status()).await;
    ensure!(
        matches!(status, Ok(Ok(exit)) if exit.success())
            && read_result(&output.join("doctor-output"), 64).is_ok_and(|text| text == "runner-doctor"),
        "NsJail workspace smoke failed; check user namespaces, the profile's mounts and the installed runtime."
    );
    Ok(scratch)
}

fn doctor_endpoint(online: bool, public: bool, configured: Option<&str>) -> Result<Option<&str>> {
    if !online {
        return Ok(None);
    }
    if public {
        return Ok(Some("https://example.com/"));
    }
    Ok(Some(configured.context("This policy has no HTTPS probe origin. Use Doctor without --online for local checks.")?))
}

/// Exercise the managed launch path with synthetic data. An HTTPS request
/// through the configured route is made only on explicit opt-in.
pub(crate) async fn doctor(profile: &str, route: Route, online: bool) -> Result<()> {
    const TIMEOUT: u64 = 10;
    let cwd = if matches!(route, Route::Api) { "/runner-output" } else { "/workspace" };
    let mut jail = build_jail(profile, TIMEOUT, cwd, route).await?;
    let endpoint = doctor_endpoint(online, jail.public_internet(), jail.gateway().map(|(url, _)| url))?
        .map(str::to_owned);
    let _scratch = doctor_mounts(&mut jail).await?;
    if let Some(endpoint) = endpoint {
        let mut curl = jail.command(Path::new("/usr/bin/curl"));
        curl.args(["--disable", "--silent", "--head", "--max-time", "8", "--", &endpoint]);
        let status = tokio::time::timeout(std::time::Duration::from_secs(TIMEOUT), curl.status()).await;
        ensure!(matches!(status, Ok(Ok(exit)) if exit.success()),
            "HTTPS probe failed; check DNS, allowed destinations and runtime CA certificates.");
    }
    Ok(())
}

impl ManagedJail {
    fn bind(&mut self, source: &Path, dest: &str, read_only: bool) -> Result<()> {
        ensure!(
            matches!(
                dest,
                "/workspace" | "/workspace/input" | "/workspace/retrieved" | "/workspace/.agents" | "/runner-bin" | "/runner-input" | "/runner-output" | "/runner-bridge"
            ),
            "unexpected jail binding"
        );
        ensure!(!matches!(dest, "/workspace/input" | "/workspace/retrieved" | "/workspace/.agents" | "/runner-bridge") || read_only, "native input/configuration/bridge boundary must be read-only");
        let source = source.canonicalize()?;
        let source = source.to_str().context("unsupported mount path encoding")?;
        ensure!(
            !source.contains(':') && !source.chars().any(char::is_control),
            "invalid mount path"
        );
        let flag = if read_only {
            "--bindmount_ro"
        } else {
            "--bindmount"
        };
        self.options
            .push((flag.into(), format!("{source}:{dest}").into()));
        Ok(())
    }

    /// Native artifact jobs preserve the existing writable scratch directory
    /// but overlay the verified input tree after its parent mount. No writable
    /// alias to this tree is exposed to the process.
    pub(crate) fn bind_workspace(&mut self, scratch: &Path, artifact_inputs: bool) -> Result<()> {
        self.bind_rw(scratch, "/workspace")?;
        if artifact_inputs {
            let input = scratch.join("input");
            ensure!(fs::symlink_metadata(&input)?.is_dir(), "artifact input is not a real directory");
            self.bind_ro(&input, "/workspace/input")?;
        }
        Ok(())
    }

    pub(crate) fn bind_ro(&mut self, source: &Path, dest: &str) -> Result<()> {
        self.bind(source, dest, true)
    }

    pub(crate) fn bind_rw(&mut self, source: &Path, dest: &str) -> Result<()> {
        self.bind(source, dest, false)
    }

    pub(crate) fn public_internet(&self) -> bool {
        self.network.as_ref().is_some_and(|network| network.public_internet())
    }

    pub(crate) fn gateway(&self) -> Option<(&str, bool)> {
        self.network.as_ref()?.gateway()
    }

    pub(crate) fn set_env(&mut self, name: &str, value: &str) -> Result<()> {
        ensure!(
            matches!(
                name,
                "RUNNER_PROVIDER_STDIN"
                    | "RUNNER_CONTROLLER_SOCKET"
                    | "RUNNER_ATTACHMENTS"
                    | "RUNNER_ATTACHMENT_ROOT"
                    | "RUNNER_RETRIEVED_ROOT"
                    | "RUNNER_ATTACHMENT_DRIVER"
                    | "PATH"
                    | "HOME"
                    | "CODEX_HOME"
                    | "CLAUDE_CONFIG_DIR"
                    | "XDG_CONFIG_HOME"
                    | "XDG_DATA_HOME"
                    | "XDG_CACHE_HOME"
                    | "LANG"
                    | "TMPDIR"
                    | "ANTHROPIC_BASE_URL"
                    | "ANTHROPIC_API_KEY"
                    | "DISABLE_AUTOUPDATER"
                    | "CLAUDE_CODE_MAX_OUTPUT_TOKENS"
                    | "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"
                    | "CLAUDE_CODE_DISABLE_FILE_MENTIONS"
                    | "DBUS_SESSION_BUS_ADDRESS"
            ),
            "environment is not an approved non-secret setting"
        );
        ensure!(
            match name {
                "ANTHROPIC_API_KEY" => value == "ap-runner-gateway",
                "RUNNER_CONTROLLER_SOCKET" => value == "/runner-bridge/control.sock",
                "RUNNER_ATTACHMENTS" => value == "/runner-input/attachments.json",
                "RUNNER_ATTACHMENT_ROOT" => value == "/workspace/input",
                "RUNNER_RETRIEVED_ROOT" => value == "/workspace/retrieved",
                "RUNNER_ATTACHMENT_DRIVER" => matches!(value, "openai"|"azure"|"anthropic"|"gemini"|"xai"|"bedrock"|"mistral"|"openrouter"|"groq"|"deepseek"|"ollama"|"cohere"|"openai-compatible"),
                "DBUS_SESSION_BUS_ADDRESS" => value == "unix:path=/home/provider/.runner-keyring/bus",
                "CLAUDE_CODE_DISABLE_FILE_MENTIONS" => value == "1",
                _ => true,
            }, "unapproved managed environment value"
        );
        ensure!(
            value.len() <= 4096 && !value.chars().any(char::is_control),
            "invalid jail environment"
        );
        self.options
            .push(("--env".into(), format!("{name}={value}").into()));
        Ok(())
    }

    pub(crate) fn command(&self, executable: &Path) -> Command {
        let mut child = if let Some(network) = &self.network {
            let mut child = network.enter_command();
            child.arg(&self.jail);
            child
        } else {
            // Only the command construction unit fixture has no session.
            assert!(cfg!(test), "managed network session required");
            Command::new(&self.jail)
        };
        child.env_clear().arg("--config").arg(&self.config).args([
            "--mode",
            "o",
            "--cwd",
            &self.cwd,
            "--time_limit",
            &self.timeout.to_string(),
        ]);
        if self.network.is_some() {
            child.arg("--disable_clone_newnet");
        }
        if let Some(proxy) = self.network.as_ref().and_then(|network| network.proxy()) {
            // No user/controller-provided proxy variables or proxy credentials.
            child.arg("--env").arg(format!("HTTPS_PROXY={proxy}"));
            child.arg("--env").arg(format!("HTTP_PROXY={proxy}"));
            child.arg("--env").arg(format!("https_proxy={proxy}"));
            child.arg("--env").arg(format!("http_proxy={proxy}"));
        }
        for (option, value) in &self.options {
            child.arg(option).arg(value);
        }
        // The native service also owns the whole cgroup. A parent-death signal
        // covers the direct launcher on abrupt exit; NsJail owns its PID namespace.
        // SAFETY: the pre-exec hook uses only Linux async-signal-safe syscalls.
        let parent = unsafe { libc::getpid() };
        unsafe {
            child.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
        child
            .arg("--exec_file")
            .arg(executable)
            .arg("--")
            .arg(executable)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        child
    }
}

pub(crate) fn read_result(path: &Path, limit: usize) -> Result<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= limit as u64,
        "result is not a bounded regular file"
    );
    let mut bytes = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "result exceeds bound");
    Ok(String::from_utf8(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_makes_no_https_request_without_opt_in() {
        let gateway = "https://models.example.net/";
        assert_eq!(doctor_endpoint(false, true, None).unwrap(), None);
        assert_eq!(doctor_endpoint(false, false, Some(gateway)).unwrap(), None);
        assert_eq!(doctor_endpoint(true, true, None).unwrap(), Some("https://example.com/"));
        assert_eq!(doctor_endpoint(true, false, Some(gateway)).unwrap(), Some(gateway));
        assert!(doctor_endpoint(true, false, None).is_err());
    }

    #[tokio::test]
    #[ignore = "requires trusted NsJail, static BusyBox and non-root Linux user namespaces"]
    async fn real_nsjail_workspace_and_host_boundary() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let root = fixture.path().join("rootfs");
        for dir in ["bin", "dev", "proc", "tmp", "workspace", "runner-home", "runner-input", "runner-output", "root-write-test"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::set_permissions(root.join("root-write-test"), fs::Permissions::from_mode(0o777)).unwrap();
        let busybox = root.join("bin/busybox");
        fs::copy("/usr/bin/busybox", &busybox).unwrap();
        fs::set_permissions(busybox, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["sh", "cat"] {
            std::os::unix::fs::symlink("busybox", root.join("bin").join(name)).unwrap();
        }
        let workspace = fixture.path().join("workspace");
        fs::create_dir(&workspace).unwrap();
        fs::write(workspace.join("request.json"), b"fixture").unwrap();
        fs::create_dir(workspace.join("input")).unwrap();
        fs::create_dir(workspace.join("output")).unwrap();
        fs::write(workspace.join("input/known.txt"), b"verified input").unwrap();
        let marker = fixture.path().join("host-only");
        fs::write(&marker, b"host").unwrap();

        let config = fixture.path().join("jail.cfg");
        let generated = std::process::Command::new("/usr/bin/python3")
            .env_clear()
            .args(["-I", "-c", r#"
import os, pathlib, sys
sys.dont_write_bytecode = True
sys.path.insert(0, "deploy")
import managed_setup
managed_setup.RUNTIME = pathlib.Path(sys.argv[1])
sys.stdout.buffer.write(managed_setup.jail_policy(os.geteuid(), os.getegid()))
"#])
            .arg(fixture.path())
            .output().unwrap();
        assert!(generated.status.success(), "{}", String::from_utf8_lossy(&generated.stderr));
        fs::write(&config, generated.stdout).unwrap();
        let mut jail = ManagedJail {
            jail: operator_file(Path::new(JAIL)).unwrap(),
            config,
            cwd: "/workspace".to_owned(),
            timeout: 10,
            options: vec![],
            network: Some(crate::managed_network::NetworkSession::start(
                "runner-test-fixture-never-provision", Route::Api, 10
            ).await.unwrap()),
        };
        for cwd in ["/runner-output", "/workspace"] {
            jail.cwd = cwd.into();
            doctor_mounts(&mut jail).await.unwrap();
            jail.options.clear();
        }
        jail.bind_workspace(&workspace, true).unwrap();
        let output = jail.command(Path::new("/bin/busybox"))
            .args(["sh", "-ec", r#"
                test ! -e "$1"
                test ! -e /run/docker.sock
                test -z "${AP_RUNNER_TEST_HOST_MARKER:-}"
                if (echo denied > /root-write-test/value) 2>/dev/null; then exit 1; fi
                echo ephemeral > /runner-home/jail-state
                /bin/busybox cat /workspace/request.json > /workspace/result.json
                test "$(/bin/busybox cat /workspace/input/known.txt)" = "verified input"
                if (echo denied > /workspace/input/known.txt) 2>/dev/null; then exit 2; fi
                if (echo denied > /workspace/input/new.txt) 2>/dev/null; then exit 3; fi
                if /bin/busybox rm /workspace/input/known.txt 2>/dev/null; then exit 4; fi
                if /bin/busybox ln /workspace/input/known.txt /workspace/output/alias.txt 2>/dev/null; then exit 6; fi
                /bin/busybox cat /workspace/input/known.txt > /workspace/output/copy.txt
                /bin/busybox readlink /proc/self/ns/pid
                /bin/busybox readlink /proc/self/ns/net
            "#, "smoke"])
            .arg(&marker)
            .env("AP_RUNNER_TEST_HOST_MARKER", "must-not-cross-boundary")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output().await.unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let stdout = String::from_utf8(output.stdout).unwrap();
        for (actual, name) in stdout.lines().zip(["pid", "net"]) {
            assert!(actual.starts_with(&format!("{name}:[")));
            assert_ne!(Path::new(actual), fs::read_link(format!("/proc/self/ns/{name}")).unwrap());
        }
        assert_eq!(stdout.lines().count(), 2);
        assert_eq!(read_result(&workspace.join("result.json"), 64).unwrap(), "fixture");
        assert_eq!(fs::read(&marker).unwrap(), b"host");
        assert_eq!(fs::read(workspace.join("input/known.txt")).unwrap(), b"verified input");
        assert_eq!(fs::read_dir(workspace.join("input")).unwrap().count(), 1);
        assert_eq!(fs::read(workspace.join("output/copy.txt")).unwrap(), b"verified input");
        assert!(!workspace.join("output/alias.txt").exists());
        assert!(!root.join("runner-home/jail-state").exists());
        // API inference has no writable parent workspace, only a read-only
        // attachment tree, sealed job descriptor/manifest, and output mount.
        jail.options.clear();
        jail.cwd="/runner-output".into();
        jail.bind_ro(&workspace.join("input"), "/workspace/input").unwrap();
        jail.bind_ro(&workspace.join("input"), "/workspace/retrieved").unwrap();
        jail.bind_ro(&workspace.join("input"), "/runner-input").unwrap();
        jail.set_env("RUNNER_RETRIEVED_ROOT", "/workspace/retrieved").unwrap();
        jail.bind_rw(&workspace.join("output"), "/runner-output").unwrap();
        jail.set_env("RUNNER_ATTACHMENTS", "/runner-input/attachments.json").unwrap();
        jail.set_env("RUNNER_ATTACHMENT_ROOT", "/workspace/input").unwrap();
        jail.set_env("RUNNER_ATTACHMENT_DRIVER", "openai").unwrap();
        let api=jail.command(Path::new("/bin/busybox")).args(["sh","-ec",r#"
            test "$RUNNER_ATTACHMENTS" = /runner-input/attachments.json
            test "$RUNNER_ATTACHMENT_ROOT" = /workspace/input
            test "$RUNNER_ATTACHMENT_DRIVER" = openai
            test "$RUNNER_RETRIEVED_ROOT" = /workspace/retrieved
            test "$(cat /workspace/retrieved/known.txt)" = "verified input"
            if (echo denied > /workspace/retrieved/known.txt) 2>/dev/null; then exit 4; fi
            test "$(cat /workspace/input/known.txt)" = "verified input"
            if (echo denied > /workspace/input/known.txt) 2>/dev/null; then exit 2; fi
            if (echo denied > /runner-input/known.txt) 2>/dev/null; then exit 3; fi
            cat /workspace/input/known.txt > /runner-output/api-copy.txt
        "#]).output().await.unwrap();
        assert!(api.status.success(),"{}",String::from_utf8_lossy(&api.stderr));
        assert_eq!(fs::read(workspace.join("output/api-copy.txt")).unwrap(),b"verified input");
    }

    #[test]
    fn artifact_workspace_mount_order_and_permissions() {
        let scratch = private_scratch("runner-artifact-test-").unwrap();
        let input = scratch.path().join("input");
        let mut jail = ManagedJail {
            jail: PathBuf::from(JAIL),
            config: "/operator.cfg".into(),
            cwd: "/workspace".into(),
            timeout: 12,
            options: vec![],
            network: None,
        };

        // Non-artifact work does not require an input directory.
        jail.bind_workspace(scratch.path(), false).unwrap();
        assert_eq!(jail.options.len(), 1);
        jail.options.clear();
        assert!(jail.bind_workspace(scratch.path(), true).is_err());
        jail.options.clear();

        // Do not canonicalize a symlink into a different host tree.
        let other = private_scratch("runner-other-test-").unwrap();
        std::os::unix::fs::symlink(other.path(), &input).unwrap();
        assert!(jail.bind_workspace(scratch.path(), true).is_err());
        fs::remove_file(&input).unwrap();
        jail.options.clear();

        fs::create_dir(&input).unwrap();
        assert!(jail.bind_rw(&input, "/workspace/input").is_err());
        jail.bind_workspace(scratch.path(), true).unwrap();
        let workspace_mount = format!("{}:/workspace", scratch.path().canonicalize().unwrap().display());
        let input_mount = format!("{}:/workspace/input", input.canonicalize().unwrap().display());
        let command = jail.command(Path::new("/bin/sh"));
        let args: Vec<_> = command.as_std().get_args().collect();
        let parent = args.iter().position(|arg| *arg == std::ffi::OsStr::new(&workspace_mount)).unwrap();
        let child = args.iter().position(|arg| *arg == std::ffi::OsStr::new(&input_mount)).unwrap();
        assert_eq!(args[parent - 1], "--bindmount");
        assert_eq!(args[child - 1], "--bindmount_ro");
        assert_eq!(child, parent + 2);
    }

    #[test]
    fn scratch_created_under_host_tmp_is_private() {
        let scratch = private_scratch("runner-test-").unwrap();
        assert_eq!(fs::metadata(scratch.path()).unwrap().mode() & 0o077, 0);
    }

    #[test]
    fn builds_only_jail_command_with_scoped_bindings_and_non_secret_env() {
        let root = tempfile::tempdir().unwrap();
        let mut jail = ManagedJail {
            jail: PathBuf::from(JAIL),
            config: "/operator.cfg".into(),
            cwd: "/runner-output".into(),
            timeout: 12,
            options: vec![],
            network: None,
        };
        jail.bind_ro(root.path(), "/runner-input").unwrap();
        assert!(jail.bind_rw(root.path(), "/etc").is_err());
        assert!(jail.set_env("OPENAI_API_KEY", "fixture-key").is_err());
        assert!(jail.set_env("ANTHROPIC_API_KEY", "fixture-key").is_err());
        assert!(jail.set_env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/run/user/1000/bus").is_err());
        assert!(jail.set_env("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "0").is_err());
        jail.set_env("RUNNER_PROVIDER_STDIN", "1").unwrap();
        jail.bind_ro(root.path(), "/workspace/input").unwrap();
        jail.bind_ro(root.path(), "/workspace/retrieved").unwrap();
        assert!(jail.bind_rw(root.path(), "/workspace/input").is_err());
        assert!(jail.bind_rw(root.path(), "/workspace/retrieved").is_err());
        jail.set_env("RUNNER_RETRIEVED_ROOT", "/workspace/retrieved").unwrap();
        assert!(jail.set_env("RUNNER_RETRIEVED_ROOT", "/home/provider").is_err());
        jail.set_env("RUNNER_ATTACHMENTS", "/runner-input/attachments.json").unwrap();
        jail.set_env("RUNNER_ATTACHMENT_ROOT", "/workspace/input").unwrap();
        jail.set_env("RUNNER_ATTACHMENT_DRIVER", "openai").unwrap();
        assert!(jail.set_env("RUNNER_ATTACHMENTS", "/etc/shadow").is_err());
        assert!(jail.set_env("RUNNER_ATTACHMENT_ROOT", "/home/provider").is_err());
        assert!(jail.set_env("RUNNER_ATTACHMENT_DRIVER", "codex").is_err());
        let command = jail.command(Path::new("/runner-bin"));
        assert_eq!(command.as_std().get_program(), JAIL);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(args.contains(&std::ffi::OsStr::new("--bindmount_ro")));
        assert_eq!(
            &args[args.len() - 4..],
            &["--exec_file", "/runner-bin", "--", "/runner-bin"]
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_string_lossy().contains("fixture-key"))
        );
    }
}

#[cfg(test)]
#[path = "../tests/runtime/managed_lifecycle.rs"]
mod lifecycle_runtime;

#[cfg(test)]
#[tokio::test]
async fn owned_group_is_terminated_before_reaping_successful_leader() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("descendant-ran");
    let mut command = Command::new("/bin/sh");
    command.args(["-c", r#"(sleep 0.3; echo leaked > "$1") </dev/null >/dev/null 2>&1 & exit 0"#, "fixture"]).arg(&marker);
    command.process_group(0).kill_on_drop(true);
    let mut process = Process::start(&mut command).unwrap();
    assert!(process.wait().await.unwrap().success());
    // After the leader was reaped, Drop must not signal a reused PID.
    assert_eq!(process.group, 0);
    tokio::time::sleep(std::time::Duration::from_millis(450)).await;
    assert!(!marker.exists());
}

#[cfg(test)]
#[test]
fn retained_scratch_excludes_active_work_and_never_follows_links() {
    let target = tempfile::tempdir().unwrap();
    let keep = target.path().join("keep");
    fs::write(&keep, b"outside").unwrap();
    let mut scratch = private_scratch("fixture").unwrap();
    let parent = scratch.path().parent().unwrap().to_owned();
    std::os::unix::fs::symlink(target.path(), scratch.path().join("link")).unwrap();
    let entry = || fs::read_dir("/tmp").unwrap().filter_map(|entry| entry.ok()).find(|e| e.path() == parent).unwrap();
    assert!(!cleanup_scratch(entry(), std::time::Duration::ZERO).unwrap());
    scratch.preserve_interrupted_transfer();
    drop(scratch);
    assert!(parent.exists());
    assert!(cleanup_scratch(entry(), std::time::Duration::ZERO).unwrap());
    assert_eq!(fs::read(keep).unwrap(), b"outside");
}
