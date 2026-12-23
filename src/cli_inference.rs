//! Single-step JSON inference using a trusted, operator-installed CLI and a
//! dedicated local subscription profile. This is not workspace agent mode.
use crate::{
    controller_jobs::parse_unique,
    execution::Job,
    managed_jail::{self, ManagedJail},
    state::State,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

pub(crate) mod codex;
mod headless;

const MAX_WIRE_BYTES: usize = 1024 * 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_TOKENS: u64 = 100_000_000;

pub(crate) fn supports(driver: &str) -> bool {
    matches!(driver, "claude" | "agy" | "codex")
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Profile {
    driver: String,
    executable: PathBuf,
    home: PathBuf,
    // Exact output from the operator-approved executable's --version.
    pub(crate) version: String,
}

impl Profile {
    fn validate(&self, driver: &str) -> Result<()> {
        ensure!(
            supports(driver) && self.driver == driver,
            "CLI driver not configured"
        );
        ensure!(
            self.version.len() <= 256
                && !self.version.trim().is_empty()
                && !self.version.chars().any(char::is_control),
            "missing pinned CLI version"
        );
        for path in [&self.executable, &self.home] {
            ensure!(
                path.is_absolute()
                    && path.file_name().is_some()
                    && path
                        .components()
                        .all(|part| matches!(part, Component::RootDir | Component::Normal(_)))
                    && path
                        .to_str()
                        .is_some_and(|s| !s.chars().any(char::is_control)),
                "CLI executable and home must be absolute paths inside the managed jail"
            );
        }
        ensure!(
            !self.home.starts_with("/workspace") && !self.home.starts_with("/tmp"),
            "CLI home must be separate from the job workspace and temporary files"
        );
        Ok(())
    }
}

pub(crate) const WORKSPACE: &str = "/workspace";

enum Transport {
    Managed(ManagedJail),
    // Protocol fixtures use an explicitly separate path which is not compiled
    // into the executable. Never select this transport from runtime input.
    #[cfg(test)]
    Fixture,
}

pub(crate) struct Invocation<'a> {
    profile: &'a Profile,
    scratch: &'a Path,
    transport: Transport,
}

fn configure_jail_env(jail: &mut ManagedJail, home: &Path) -> Result<()> {
    let home_text = home.to_str().context("invalid jail home")?;
    jail.set_env("PATH", "/usr/bin:/bin")?;
    jail.set_env("HOME", home_text)?;
    for (key, suffix) in [
        ("CODEX_HOME", ".codex"),
        ("CLAUDE_CONFIG_DIR", ".claude"),
        ("XDG_CONFIG_HOME", ".config"),
        ("XDG_DATA_HOME", ".local/share"),
        ("XDG_CACHE_HOME", ".cache"),
    ] {
        let p = home.join(suffix);
        jail.set_env(key, p.to_str().context("invalid jail config path")?)?;
    }
    jail.set_env("LANG", "C.UTF-8")?;
    jail.set_env("TMPDIR", "/tmp")?;
    Ok(())
}

impl<'a> Invocation<'a> {
    pub(crate) fn with_jail(
        mut jail: ManagedJail,
        profile: &'a Profile,
        scratch: &'a Path,
        job: &Job,
    ) -> Result<Self> {
        jail.bind_rw(scratch, WORKSPACE)?;
        if let Some((gateway, _)) = jail.gateway() {
            let gateway = gateway.to_owned();
            configure_jail_env(&mut jail, Path::new("/runner-home"))?;
            jail.set_env("DISABLE_AUTOUPDATER", "1")?;
            if profile.driver == "claude" {
                jail.set_env("ANTHROPIC_BASE_URL", &gateway)?;
                // Fixed client-side marker. The operator gateway owns upstream authentication.
                jail.set_env("ANTHROPIC_API_KEY", "ap-runner-gateway")?;
            }
        } else {
            configure_jail_env(&mut jail, &profile.home)?;
        }
        if profile.driver == "claude" {
            jail.set_env(
                "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                &job.max_tokens.unwrap_or(8192).to_string(),
            )?;
            jail.set_env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1")?;
        }
        Ok(Self {
            profile,
            scratch,
            transport: Transport::Managed(jail),
        })
    }

    pub(crate) fn command(&self) -> Result<Command> {
        let cmd = match &self.transport {
            Transport::Managed(jail) => jail.command(&self.profile.executable),
            #[cfg(test)]
            Transport::Fixture => {
                let mut cmd = Command::new("/usr/bin/python3");
                cmd.arg(&self.profile.executable).env_clear()
                    .env("PATH", "/usr/bin:/bin")
                    .env("HOME", &self.profile.home)
                    .env("CLAUDE_CODE_MAX_OUTPUT_TOKENS", "128")
                    .current_dir(self.scratch)
                    .process_group(0)
                    .kill_on_drop(true);
                cmd
            }
        };
        let mut cmd = cmd;
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Ok(cmd)
    }

    fn is_managed(&self) -> bool {
        matches!(&self.transport, Transport::Managed(_))
    }

    fn cwd(&self) -> &Path {
        match &self.transport {
            Transport::Managed(_) => Path::new(WORKSPACE),
            #[cfg(test)]
            Transport::Fixture => self.scratch,
        }
    }

    pub(crate) async fn capture(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        capture_command(self.command()?.args(args), input).await
    }
}
// Stop the entire owned process group if the timeout/lease guard drops the
// future. This is cancellation, not OS-level confinement. Do not advertise
// support for workspaces or for untrusted CLI installations/profiles.
pub(crate) struct Process {
    child: Child,
    group: i32,
}
impl Process {
    pub(crate) fn start(command: &mut Command) -> Result<Self> {
        let child = command.spawn()?;
        let group = i32::try_from(child.id().context("missing CLI pid")?)?;
        Ok(Self { child, group })
    }
    pub(crate) fn take_stdin(&mut self) -> Option<tokio::process::ChildStdin> {
        self.child.stdin.take()
    }

    pub(crate) async fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
        self.child.wait().await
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

fn profile_path(root: &State, name: &str) -> Result<PathBuf> {
    root.path("cli-providers", name)
}

pub(crate) fn configure(root: &Path, name: &str, file: &Path) -> Result<()> {
    State::validate_id(name)?;
    let root = State::open(root)?;
    let p: Profile = State::read(file).map_err(|_| anyhow::anyhow!("invalid CLI profile"))?;
    p.validate(&p.driver)?;
    // Use the lock covering the atomic write only; jobs read a pinned snapshot.
    let _guard = root.lock("cli-profile-configure")?;
    State::write(&profile_path(&root, name)?, &p)
}

async fn capture_command(cmd: &mut Command, input: &[u8]) -> Result<Vec<u8>> {
    let mut process = Process::start(cmd)?;
    let mut stdin = process.child.stdin.take().context("missing CLI stdin")?;
    let stdout = process.child.stdout.take().context("missing CLI stdout")?;
    let write = async move {
        stdin.write_all(input).await?;
        stdin.shutdown().await
    };
    let read = async {
        let mut result = Vec::new();
        stdout
            .take((MAX_WIRE_BYTES + 1) as u64)
            .read_to_end(&mut result)
            .await?;
        anyhow::ensure!(result.len() <= MAX_WIRE_BYTES, "CLI output limit exceeded");
        Ok::<_, anyhow::Error>(result)
    };
    let (_, bytes) = tokio::try_join!(async { write.await.map_err(anyhow::Error::from) }, read)?;
    ensure!(
        process.wait().await?.success(),
        "CLI returned nonzero status"
    );
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Value> {
    parse_unique(std::str::from_utf8(bytes)?).map_err(|_| anyhow::anyhow!("invalid CLI JSON"))
}

async fn check_version(p: &Invocation<'_>) -> Result<()> {
    let version = p.capture(&["--version"], b"").await?;
    ensure!(
        std::str::from_utf8(&version)?.trim() == p.profile.version.trim(),
        "CLI version not approved"
    );
    Ok(())
}

pub(crate) async fn doctor_native(root: &Path, job: &Job, driver: &str) -> Result<bool> {
    let state = State::open(root).context("Use a private --state owned by the Runner user.")?;
    let profile = load_profile(&state, &job.provider, driver)
        .context("Unavailable: integrate the installed CLI using managed_setup.py apply --cli first.")?;
    let _guard = state.lock("cli-subscription").context("Account is busy; retry when idle.")?;
    let jail = managed_jail::prepare(&job.provider, 15, WORKSPACE, crate::managed_network::Route::NativeCli)
        .await?.context("Unavailable: check the native jail and network policy.")?;
    let direct = jail.public_internet();
    let scratch = managed_jail::private_scratch("runner-verify-")?;
    let invocation = Invocation::with_jail(jail, &profile, scratch.path(), job)?;
    check_version(&invocation).await.context("Unavailable: check runtime libraries and revalidate the installed CLI version.")?;
    if !direct {
        ensure!(crate::cli_agent::supports(driver), "Unavailable: unsupported gateway driver.");
        return Ok(false);
    }
    match driver {
        "codex" => {
            ensure!(codex::approved_agent(&profile), "Unavailable: native Codex requires codex-cli 0.180.0 and the managed account home.");
            codex::prove_credential_boundary(&invocation).await
                .context("Unavailable: check bubblewrap, nested PID namespaces, workspace writes and the credential sentinel.")?;
            check_codex_session(&invocation).await?;
            Ok(true)
        }
        "agy" | "claude" => {
            let (authenticated, blocker) = if driver == "agy" {
                (invocation.capture(&["login", "--status"], b"").await.is_ok(),
                 "AGY needs an isolated keyring and verified tool boundary. Do not forward the host bus.")
            } else {
                let status = invocation.capture(&["auth", "status", "--json"], b"").await;
                (status.and_then(|bytes| decode(&bytes)).is_ok_and(|data| data["loggedIn"] == true),
                 "Subscription home isolation is unverified. Configure cli_gateway_proxy for Claude.")
            };
            let session = if authenticated { "Authenticated locally" } else { "No verified session" };
            anyhow::bail!("Installed and configured. {session}. Unavailable. {blocker}")
        }
        _ => anyhow::bail!("Unavailable: unsupported driver."),
    }
}

async fn check_codex_session(p: &Invocation<'_>) -> Result<()> {
    p.capture(&["-c", r#"cli_auth_credentials_store="file""#, "login", "status"], b"").await
        .context("Unavailable: run codex-auth --action login for this profile in a private terminal.")?;
    Ok(())
}

pub(crate) async fn preflight(p: &Invocation<'_>) -> Result<()> {
    check_version(p).await?;
    // Gateway authentication is verified by the actual provider request.
    if matches!(&p.transport, Transport::Managed(jail) if jail.gateway().is_some()) {
        return Ok(());
    }
    let ok = match p.profile.driver.as_str() {
        "claude" => {
            let data = decode(&p.capture(&["auth", "status", "--json"], b"").await?)?;
            data["loggedIn"] == true && data["authMethod"] == "claude.ai"
        }
        "agy" => {
            let data = decode(&p.capture(&["usage", "--json"], b"").await?)?;
            data["status"] == "SUCCESS"
                && data["command"]["name"] == "usage"
                && data["command"]["data"]["groups"].is_array()
        }
        "codex" => {
            if p.is_managed() {
                codex::prove_credential_boundary(p).await?;
                if codex::approved_agent(p.profile) {
                    check_codex_session(p).await?;
                }
            }
            // app-server's account/read is checked after initialization.
            true
        }
        _ => false,
    };
    ensure!(ok, "CLI does not have the required account session");
    Ok(())
}

fn count(value: &Value) -> Result<u64> {
    value
        .as_u64()
        .filter(|n| *n <= MAX_TOKENS)
        .context("invalid provider usage")
}

fn optional_count(value: &Value) -> Result<Option<u64>> {
    if value.is_null() {
        Ok(None)
    } else {
        count(value).map(Some)
    }
}

fn completion(candidate: &Value, usage: Value, model: &str) -> Result<Value> {
    ensure!(candidate.is_object(), "CLI result is not a JSON object");
    let text = serde_json::to_string(candidate)?;
    ensure!(
        text.len() <= MAX_VALUE_BYTES,
        "CLI result exceeded the JSON bound"
    );
    Ok(json!({"outcome":"completed","text":text,"usage":usage,"meta":{"model":model}}))
}

pub(crate) fn load_profile(state: &State, name: &str, driver: &str) -> Result<Profile> {
    let path = profile_path(state, name)?;
    let staged = Path::new("/opt/ap-runner/managed-runtime/providers").join(name).join("profile.json");
    if staged.try_exists()? {
        ensure!(managed_jail::operator_file(&staged)? == staged, "untrusted provider manifest");
        let profile: Profile = State::read(&staged)?;
        profile.validate(driver)?;
        return Ok(profile);
    }
    let metadata = fs::symlink_metadata(&path)?;
    ensure!(
        metadata.permissions().mode() & 0o077 == 0,
        "CLI profile must be private"
    );
    let profile: Profile = State::read(&path)?;
    profile.validate(driver)?;
    Ok(profile)
}

pub(crate) fn missing_managed() -> Value {
    json!({"outcome":"failed","agent_error":"managed_agent_unavailable"})
}

/// Operator-only actions. No controller mode, token input, or host fallback.
pub(crate) async fn codex_auth(root: &Path, name: &str, action: &str) -> Result<()> {
    use std::io::IsTerminal;
    let args: &[&str] = match action {
        "login" => {
            ensure!(std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
                "Codex login requires a private interactive terminal.");
            &["login", "--device-auth"]
        }
        "logout" => &["logout"],
        "status" => &["login", "status"],
        _ => anyhow::bail!("Choose login, logout, or status."),
    };
    const TIMEOUT: u64 = 120;
    let state = State::open(root)
        .map_err(|_| anyhow::anyhow!("Configure the dedicated Runner state before using codex-auth."))?;
    let _subscription = state.lock("cli-subscription")
        .map_err(|_| anyhow::anyhow!("The Codex account is in use or the Runner state is not writable."))?;
    let profile = load_profile(&state, name, "codex")
        .map_err(|_| anyhow::anyhow!("Configure an approved local Codex profile first."))?;
    ensure!(codex::approved_credential_profile(&profile) || codex::approved_agent(&profile), "Codex profile is not approved for managed authentication.");
    let scratch = managed_jail::private_scratch("runner-cli-auth-")
        .map_err(|_| anyhow::anyhow!("Private scratch space is unavailable."))?;
    let mut jail = managed_jail::prepare(name, TIMEOUT, WORKSPACE,
        crate::managed_network::Route::CodexInference).await
        .map_err(|_| anyhow::anyhow!("Invalid Codex jail profile."))?
        .context("Codex jail unavailable; run doctor with the same profile and cli_inference mode.")?;
    jail.bind_rw(scratch.path(), WORKSPACE)
        .and_then(|()| configure_jail_env(&mut jail, &profile.home))
        .map_err(|_| anyhow::anyhow!("Cannot prepare the managed Codex environment."))?;
    let invocation = Invocation { profile: &profile, scratch: scratch.path(), transport: Transport::Managed(jail) };
    let version = tokio::time::timeout(Duration::from_secs(10), invocation.capture(&["--version"], b"")).await;
    ensure!(matches!(version, Ok(Ok(ref output))
        if std::str::from_utf8(output).is_ok_and(|text| text.trim() == profile.version.trim())),
        "Installed Codex version does not match the approved profile.");

    let mut command = invocation.command()
        .map_err(|_| anyhow::anyhow!("Managed Codex launch failed."))?;
    command.args(if codex::approved_agent(&profile) { codex::AGENT_ARGS } else { codex::ISOLATION_ARGS }).args(args)
        .stdin(Stdio::null());
    if action == "login" {
        command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut process = Process::start(&mut command)
        .map_err(|_| anyhow::anyhow!("Managed Codex launch failed."))?;
    let outcome = tokio::time::timeout(Duration::from_secs(TIMEOUT), process.wait()).await;
    ensure!(matches!(outcome, Ok(Ok(status)) if status.success()),
        "Codex authentication did not complete in the managed jail.");
    Ok(())
}

pub(crate) async fn execute(root: &Path, job: &Job, driver: &str, schema: &Value) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(job.timeout), execute_attempt(root, job, driver, schema))
        .await
        .context("managed execution deadline")?
}

async fn execute_attempt(root: &Path, job: &Job, driver: &str, schema: &Value) -> Result<Value> {
    use crate::managed_network::Route;
    // AGY requires an independently reviewed credential path inside the jail.
    let route = match driver {
        "codex" => Route::CodexInference,
        "claude" => Route::CliGateway,
        _ => return Ok(missing_managed()),
    };
    let state = State::open(root)?;
    let Some(jail) = managed_jail::prepare(&job.provider, job.timeout, WORKSPACE, route).await? else {
        return Ok(missing_managed());
    };
    let profile = load_profile(&state, &job.provider, driver)?;
    if driver == "codex" && !codex::approved_credential_profile(&profile) {
        return Ok(missing_managed());
    }
    // Codex owns its subscription login and refresh.
    let _subscription = (driver == "codex")
        .then(|| state.lock("cli-subscription"))
        .transpose()?;
    let scratch = managed_jail::private_scratch("runner-cli-")?;
    let invocation = Invocation::with_jail(jail, &profile, scratch.path(), job)?;
    execute_with(&invocation, job, driver, schema).await
}

async fn execute_with(
    invocation: &Invocation<'_>,
    job: &Job,
    driver: &str,
    schema: &Value,
) -> Result<Value> {
    let start = Instant::now();
    ensure!(
        job.model
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && !job.model.chars().any(char::is_control),
        "invalid CLI model"
    );
    let mut result = tokio::time::timeout(Duration::from_secs(job.timeout), async {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(15), preflight(invocation)).await,
            Ok(Ok(()))
        ) {
            return Ok(json!({"outcome":"failed","meta":{"model":job.model}}));
        }
        let prompt = format!(
            "{}\n\n{}\n\nKeep the JSON response within approximately {} output tokens.",
            job.instructions,
            job.input,
            job.max_tokens.unwrap_or(8192)
        );
        match driver {
            "claude" => headless::claude(invocation, job, schema, &prompt).await,
            "agy" => headless::agy(invocation, job, schema, &prompt).await,
            "codex" => codex::codex(invocation, job, schema, &prompt).await,
            _ => anyhow::bail!("unsupported CLI"),
        }
    })
    .await
    .context("CLI timed out")??;
    result["duration_ms"] = json!(start.elapsed().as_millis() as u64);
    Ok(result)
}

#[cfg(test)]
mod tests;
