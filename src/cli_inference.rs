//! Single-step JSON inference using a trusted, operator-installed CLI and a
//! dedicated local subscription profile. This is not workspace agent mode.
use crate::{controller_jobs::parse_unique, execution::Job, state::State};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

mod codex;
mod headless;

const MAX_WIRE_BYTES: usize = 1024 * 1024;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_TOKENS: u64 = 100_000_000;

pub(crate) fn supports(driver: &str) -> bool {
    matches!(driver, "claude" | "agy" | "codex")
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    driver: String,
    executable: PathBuf,
    home: PathBuf,
    // Exact output from the operator-approved executable's --version.
    version: String,
}

impl Profile {
    fn validate(&self, root: &Path, driver: &str) -> Result<()> {
        ensure!(
            supports(driver) && self.driver == driver,
            "CLI driver not configured"
        );
        ensure!(
            self.version.len() <= 256 && !self.version.trim().is_empty(),
            "missing pinned CLI version"
        );
        ensure!(
            self.executable.is_absolute() && self.home.is_absolute(),
            "CLI profile requires absolute paths"
        );
        let home = self.home.canonicalize()?;
        ensure!(
            self.home == home && !root.starts_with(&home) && !home.starts_with(root),
            "CLI home must be dedicated and separate from runner state"
        );
        let meta = fs::symlink_metadata(&home)?;
        // SAFETY: geteuid has no arguments or memory requirements.
        ensure!(
            meta.is_dir()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.permissions().mode() & 0o077 == 0,
            "CLI home is not private"
        );
        let executable = fs::metadata(&self.executable)?;
        ensure!(
            executable.is_file()
                && executable.permissions().mode() & 0o111 != 0
                && executable.permissions().mode() & 0o022 == 0,
            "CLI binary is not a trusted executable"
        );
        Ok(())
    }

    fn command(&self, scratch: &Path) -> Result<Command> {
        let mut cmd = Command::new(&self.executable);
        let bin = self.executable.parent().context("CLI path has no parent")?;
        let path = std::env::join_paths([bin, Path::new("/usr/bin"), Path::new("/bin")])?;
        cmd.env_clear()
            .env("PATH", path)
            .env("HOME", &self.home)
            .env("CODEX_HOME", self.home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", self.home.join(".claude"))
            .env("XDG_CONFIG_HOME", self.home.join(".config"))
            .env("XDG_DATA_HOME", self.home.join(".local/share"))
            .env("XDG_CACHE_HOME", self.home.join(".cache"))
            .env("LANG", "C.UTF-8")
            .env("TMPDIR", scratch)
            .current_dir(scratch)
            .process_group(0)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        Ok(cmd)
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
    p.validate(root.root(), &p.driver)?;
    // Use the lock covering the atomic write only; jobs read a pinned snapshot.
    let _guard = root.lock("cli-profile-configure")?;
    State::write(&profile_path(&root, name)?, &p)
}

async fn capture(p: &Profile, cwd: &Path, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
    let mut cmd = p.command(cwd)?;
    capture_command(cmd.args(args), input).await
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
        process.child.wait().await?.success(),
        "CLI returned nonzero status"
    );
    Ok(bytes)
}

fn decode(bytes: &[u8]) -> Result<Value> {
    parse_unique(std::str::from_utf8(bytes)?).map_err(|_| anyhow::anyhow!("invalid CLI JSON"))
}

async fn preflight(p: &Profile, cwd: &Path) -> Result<()> {
    let version = capture(p, cwd, &["--version"], b"").await?;
    ensure!(
        std::str::from_utf8(&version)?.trim() == p.version.trim(),
        "CLI version not approved"
    );
    let ok = match p.driver.as_str() {
        "claude" => {
            let data = decode(&capture(p, cwd, &["auth", "status", "--json"], b"").await?)?;
            data["loggedIn"] == true && data["authMethod"] == "claude.ai"
        }
        "agy" => {
            let data = decode(&capture(p, cwd, &["usage", "--json"], b"").await?)?;
            data["status"] == "SUCCESS"
                && data["command"]["name"] == "usage"
                && data["command"]["data"]["groups"].is_array()
        }
        "codex" => {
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

pub(crate) async fn execute(root: &Path, job: &Job, driver: &str, schema: &Value) -> Result<Value> {
    let start = Instant::now();
    let state = State::open(root)?;
    let path = profile_path(&state, &job.provider)?;
    let metadata = fs::symlink_metadata(&path)?;
    ensure!(
        metadata.permissions().mode() & 0o077 == 0,
        "CLI profile must be private"
    );
    let profile: Profile = State::read(&path)?;
    profile.validate(state.root(), driver)?;
    ensure!(
        job.model
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && !job.model.chars().any(char::is_control),
        "invalid CLI model"
    );
    let scratch = tempfile::Builder::new()
        .prefix("runner-cli-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(state.root())?;
    let mut result = tokio::time::timeout(Duration::from_secs(job.timeout), async {
        if !matches!(
            tokio::time::timeout(Duration::from_secs(15), preflight(&profile, scratch.path()))
                .await,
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
            "claude" => headless::claude(&profile, scratch.path(), job, schema, &prompt).await,
            "agy" => headless::agy(&profile, scratch.path(), job, schema, &prompt).await,
            "codex" => codex::codex(&profile, scratch.path(), job, schema, &prompt).await,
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
