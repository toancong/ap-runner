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
    process::Command,
};

pub(crate) mod codex;
pub(crate) mod headless;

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
    #[serde(default)]
    pub(crate) tool_domains: Vec<String>,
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
        // Domain patterns are operator policy, not controller input. Vendor
        // sandbox settings accept explicit hosts or subdomain patterns.
        ensure!(self.tool_domains.len() <= 128 && self.tool_domains.iter().all(|entry| {
            let host = entry.strip_prefix("*.").unwrap_or(entry);
            host.len() <= 253 && host.contains('.') && host.split('.').all(|label| {
                !label.is_empty() && label.len() <= 63 && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
        }), "invalid CLI tool network domains");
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
    // The nested read-only AGY workspace configuration mount must outlive
    // every invocation, and is never visible through a writable workspace alias.
    _agy_config_guard: Option<managed_jail::Scratch>,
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
        bridge_dir: Option<&Path>,
        artifact_inputs: bool,
    ) -> Result<Self> {
        jail.bind_workspace(scratch, artifact_inputs)?;
        if let Some(bridge)=bridge_dir {
            jail.bind_ro(&std::env::current_exe()?, "/runner-bin")?;
            jail.bind_ro(bridge, "/runner-bridge")?;
            let retrieved=bridge.join("retrieved");
            if retrieved.is_dir() { jail.bind_ro(&retrieved,"/workspace/retrieved")?; }
        }
        let agy_config_guard = if profile.driver == "agy" {
            fs::create_dir(scratch.join(".agents"))?;
            let empty = managed_jail::private_scratch("runner-empty-configuration-")?;
            if bridge_dir.is_some() {
                State::write(&empty.path().join("mcp_config.json"), &crate::native_mcp::server_config())?;
            }
            jail.bind_ro(empty.path(), "/workspace/.agents")?;
            Some(empty)
        } else { None };
        if let Some((gateway, _)) = jail.gateway() {
            ensure!(profile.home == Path::new("/runner-home"), "gateway requires an ephemeral home without a native account mount");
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
        if profile.driver == "agy" {
            jail.set_env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/home/provider/.runner-keyring/bus")?;
        }
        if profile.driver == "claude" {
            jail.set_env(
                "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
                &job.max_tokens.unwrap_or(8192).to_string(),
            )?;
            jail.set_env("CLAUDE_CODE_SUBPROCESS_ENV_SCRUB", "1")?;
            jail.set_env("DISABLE_AUTOUPDATER", "1")?;
            jail.set_env("CLAUDE_CODE_DISABLE_FILE_MENTIONS", "1")?;
        }
        Ok(Self {
            profile,
            scratch,
            transport: Transport::Managed(jail),
            _agy_config_guard: agy_config_guard,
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

    pub(crate) async fn require_agy_keyring(&self) -> Result<()> {
        let jail = match &self.transport {
            Transport::Managed(jail) => jail,
            #[cfg(test)] Transport::Fixture => return Ok(()),
        };
        let mut command = jail.command(Path::new("/bin/sh"));
        command.args(["-ec", r#"test ! -L /home/provider/.runner-keyring
test ! -L /home/provider/.runner-keyring/bus
test -S /home/provider/.runner-keyring/bus
# Only the dedicated native account's authentication is persistent. Do not
# execute arbitrary preconfigured hooks or connect to custom MCP/plugins.
test ! -e /home/provider/.gemini/config/hooks.json
test ! -e /home/provider/.gemini/config/mcp_config.json
plugins=/home/provider/.gemini/config/plugins
test ! -L "$plugins"
if test -d "$plugins"; then test -z "$(/usr/bin/find "$plugins" -mindepth 1 -maxdepth 1 -print -quit)"; fi"#])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let mut process = Process::start(&mut command)?;
        ensure!(process.wait().await?.success(), "Unavailable: verify the dedicated Secret Service socket and remove custom hooks, MCP and plugins from this managed account; never forward a host session bus.");
        Ok(())
    }

    pub(crate) async fn capture_boundary(&self, args: &[&str], input: &[u8]) -> Result<(String, Vec<u8>)> {
        let jail = match &self.transport {
            Transport::Managed(jail) => jail,
            #[cfg(test)] Transport::Fixture => anyhow::bail!("managed native acceptance required"),
        };
        let mut command = jail.command(Path::new("/bin/sh"));
        command.args(["-ec", r#"test -r /home/provider/runner-isolation-sentinel
outer=$(/usr/bin/readlink /proc/self/ns/pid)
test "$outer" = "$(/usr/bin/readlink /proc/1/ns/pid)"
printf 'RUNNER_OUTER=%s\n' "$outer"
exec "$@""#, "runner-native-boundary"])
            .arg(&self.profile.executable).args(args)
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        let bytes = capture_command(&mut command, input).await?;
        let end = bytes.iter().position(|byte| *byte == b'\n').context("missing trusted outer boundary")?;
        let outer = std::str::from_utf8(&bytes[..end])?.strip_prefix("RUNNER_OUTER=").context("missing trusted outer boundary")?;
        let host = fs::read_link("/proc/self/ns/pid")?;
        ensure!(valid_pid_namespace(outer) && host != Path::new(outer), "outer jail PID isolation unavailable");
        Ok((outer.to_owned(), bytes[end + 1..].to_vec()))
    }

    pub(crate) async fn capture(&self, args: &[&str], input: &[u8]) -> Result<Vec<u8>> {
        capture_command(self.command()?.args(args), input).await
    }

    pub(crate) async fn capture_observed(&self, args:&[&str], input:&[u8]) -> Result<(std::process::ExitStatus,Vec<u8>)> {
        capture_observed(self.command()?.args(args), input).await
    }

    /// Native CLI event streams can exceed the small inference response cap
    /// during legitimate tool work. Bound individual frames and keep only
    /// terminal observations; never retain an entire native trace in RAM.
    pub(crate) async fn observe_lines(&self, args:&[&str], mut observe:impl FnMut(Value)->Result<()> + Send) -> Result<std::process::ExitStatus> {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let mut command=self.command()?;
        command.args(args);
        let mut process=Process::start(&mut command)?;
        drop(process.take_stdin());
        let mut reader=BufReader::new(process.child.stdout.take().context("missing CLI stdout")?);
        loop {
            let mut line=Vec::new();
            let n=(&mut reader).take((4*MAX_WIRE_BYTES+1) as u64).read_until(b'\n',&mut line).await?;
            if n==0 { break; }
            ensure!(n<=4*MAX_WIRE_BYTES && line.last()==Some(&b'\n'),"invalid or oversized native event");
            observe(decode(&line)?)?;
        }
        Ok(process.wait().await?)
    }
}
pub(crate) use crate::managed_jail::Process;

// Vendor credentials can rotate during execution. Unknown accounts of the same
// driver share a conservative fence; explicit independent account groups may
// overlap. Ephemeral gateway homes never use native account credentials.
pub(crate) struct SubscriptionGuard {
    _locks: Vec<crate::state::StateLock>,
}

fn lock_execution_groups(state: &State, groups: &[(String, Option<String>)], cli: bool) -> Result<SubscriptionGuard> {
    use std::collections::{BTreeMap, BTreeSet};
    let mut locks = Vec::new();
    if cli {
        locks.push(state.lock_shared("cli-subscription")?);
    }
    let mut drivers = BTreeMap::<&str, (bool, BTreeSet<&str>)>::new();
    for (driver, group) in groups {
        ensure!(supports(driver), "invalid CLI driver");
        let entry = drivers.entry(driver).or_default();
        if let Some(group) = group {
            State::validate_id(group)?;
            ensure!(group.len() <= 64, "invalid account group");
            entry.1.insert(group);
        } else {
            entry.0 = true;
        }
    }
    for (driver, (unknown, accounts)) in drivers {
        let name = format!("cli-driver-{driver}");
        if unknown {
            locks.push(state.lock(&name)?);
        } else {
            locks.push(state.lock_shared(&name)?);
            for account in accounts {
                locks.push(state.lock(&format!("cli-account-{driver}-{account}"))?);
            }
        }
    }
    Ok(SubscriptionGuard { _locks: locks })
}

fn account_group(profile: &str) -> Result<Option<String>> {
    State::validate_id(profile)?;
    let path = Path::new("/etc/ap-runner/cli-account-groups.json");
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(_) => {}
    }
    ensure!(managed_jail::operator_file(path)? == path, "untrusted account group policy");
    let mut bytes = Vec::new();
    use std::io::Read;
    fs::File::open(path)?.take(65537).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536, "account group policy too large");
    let value = parse_unique(std::str::from_utf8(&bytes)?)?;
    let groups = value.as_object().context("invalid account group policy")?;
    for (name, group) in groups {
        State::validate_id(name)?;
        let group = group.as_str().context("invalid account group")?;
        State::validate_id(group)?;
        ensure!(group.len() <= 64, "invalid account group");
    }
    Ok(groups.get(profile).and_then(Value::as_str).map(str::to_owned))
}

pub(crate) fn subscription_lock(state: &State, profile: &str, driver: &str) -> Result<SubscriptionGuard> {
    lock_execution_groups(state, &[(driver.to_owned(), account_group(profile)?)], true)
}

// Only a locally installed ephemeral gateway profile is eligible for unrestricted
// overlap. Native account rotation is not a controller-provided capability.
fn execution_group(state: &State, profile: &str, driver: &str) -> Result<Option<(String, Option<String>)>> {
    if !supports(driver) { return Ok(None); }
    // Explicit bounded diagnostics must still return a fail-closed receipt
    // when the operator tests an absent profile. Treat an unconfigured CLI
    // as a serial native account, never as an ephemeral parallel gateway.
    // The production daemon separately excludes unavailable profiles.
    if load_profile(state, profile, driver).is_ok_and(|configured| configured.home == Path::new("/runner-home"))
        && crate::managed_network::policy_name(profile).is_ok_and(|policy| policy == "cli_gateway_proxy") {
        return Ok(None);
    }
    Ok(Some((driver.to_owned(), account_group(profile)?)))
}

/// Static admission prerequisites, not proof of login, provider quota or live
/// execution. The process preflight and model-specific acceptance remain final.
pub(crate) fn profile_configured(state: &State, profile: &str, driver: &str) -> bool {
    if !managed_jail::configured(profile) { return false; }
    let Ok(network) = crate::managed_network::policy_name(profile) else { return false; };
    if supports(driver) {
        let Ok(p) = load_profile(state, profile, driver) else { return false; };
        if network == "cli_gateway_proxy" { return p.home == Path::new("/runner-home") && matches!(driver, "codex" | "claude"); }
        if network == "codex_inference_proxy" {
            return driver == "codex" && codex::approved_credential_profile(&p);
        }
        network == "public_internet"
            && (direct_agent_compatible(&p) || (driver == "codex" && codex::approved_credential_profile(&p)))
    } else {
        if !matches!(network, "public_internet" | "provider_proxy") { return false; }
        crate::controller_probe::config_for(state, profile, driver).is_ok()
            || crate::controller_probe::lease_profile(state, profile, driver).is_ok()
    }
}

/// Reuse the existing managed manifests and private provider configs. Do not
/// inspect provider homes, execute installed CLIs, or grant discovered profiles.
pub(crate) fn configured_inventory(state: &State) -> Result<Vec<(String, String)>> {
    let mut found = std::collections::BTreeSet::new();
    for name in state.ids("providers")? {
        if let Ok(p) = State::read::<crate::execution::Provider>(&state.path("providers", &name)?) {
            found.insert((name, p.driver));
        }
    }
    let mut cli = state.ids("cli-providers")?;
    match fs::read_dir("/opt/ap-runner/managed-runtime/providers") {
        Ok(entries) => for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                if let Some(name) = entry.file_name().to_str().filter(|name| State::validate_id(name).is_ok()) {
                    cli.push(name.to_owned());
                }
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {},
        Err(e) => return Err(e.into()),
    }
    for name in cli {
        for driver in ["codex", "claude", "agy"] {
            if load_profile(state, &name, driver).is_ok() {
                found.insert((name.clone(), driver.into()));
                break;
            }
        }
    }
    Ok(found.into_iter().collect())
}

pub(crate) fn reserve_profiles(state: &State, policies: &[crate::controller_probe::ProbePolicy<'_>]) -> Result<SubscriptionGuard> {
    // Hold mutation guard before reading the profile. A successful reservation
    // remains live from before poll until the provider process has settled.
    let cli = policies.iter().any(|p| p.cli_driver());
    let mutation = if cli { Some(state.lock_shared("cli-subscription")?) } else { None };
    let groups = policies.iter().filter_map(|p| execution_group(state, p.profile, p.driver).transpose()).collect::<Result<Vec<_>>>()?;
    let mut guard = lock_execution_groups(state, &groups, false)?;
    guard._locks.extend(mutation);
    Ok(guard)
}

pub(crate) fn execution_capacity(state: &State, policies: &[crate::controller_probe::ProbePolicy<'_>], configured: usize, scoped: bool) -> usize {
    if policies.is_empty() { return 0; }
    let mut groups = std::collections::BTreeMap::<String, (bool, std::collections::BTreeSet<String>)>::new();
    let mut parallel = false;
    for p in policies {
        match execution_group(state, p.profile, p.driver) {
            Ok(None) => parallel = true,
            Ok(Some((driver, group))) => {
                let entry = groups.entry(driver).or_default();
                if let Some(group) = group { entry.1.insert(group); }
                else { entry.0 = true; }
            }
            Err(_) if !scoped => return 0,
            Err(_) => {}
        }
    }
    if !scoped && !groups.is_empty() { return 1; }
    if parallel { return configured; }
    groups.values().map(|(unknown, accounts)| if *unknown { 1.max(accounts.len()) } else { accounts.len() }).sum::<usize>().min(configured)
}

pub(crate) fn available_capacity(state: &State, policies: &[crate::controller_probe::ProbePolicy<'_>], ceiling: usize, active: usize, scoped: bool) -> usize {
    if ceiling == 0 { return 0; }
    if !scoped {
        return if reserve_profiles(state, policies).is_ok() { ceiling } else { active.min(ceiling) };
    }
    // Retain the successful non-blocking reservations while counting to avoid
    // counting the same account twice through aliases of a profile.
    let mut acquired = Vec::new();
    for p in policies {
        let candidate = crate::controller_probe::ProbePolicy { profile:p.profile, driver:p.driver, model:p.model };
        if let Ok(permit) = reserve_profiles(state, &[candidate]) {
            if execution_group(state, p.profile, p.driver).is_ok_and(|group| group.is_none()) {
                return ceiling;
            }
            acquired.push(permit);
        }
    }
    (active + acquired.len()).min(ceiling)
}

fn profile_path(root: &State, name: &str) -> Result<PathBuf> {
    root.path("cli-providers", name)
}

pub(crate) fn configure(root: &Path, name: &str, file: &Path) -> Result<()> {
    State::validate_id(name)?;
    let root = State::open(root)?;
    let p: Profile = State::read(file).map_err(|_| anyhow::anyhow!("invalid CLI profile"))?;
    p.validate(&p.driver)?;
    // Serialize operator profile changes with execution and account lifecycle.
    let _guard = root.lock("cli-subscription")?;
    State::write(&profile_path(&root, name)?, &p)
}

async fn capture_command(cmd: &mut Command, input: &[u8]) -> Result<Vec<u8>> {
    let (status, bytes) = capture_observed(cmd, input).await?;
    if !status.success() { return Err(managed_jail::ExecutionExit { code: status.code() }.into()); }
    Ok(bytes)
}

async fn capture_observed(cmd: &mut Command, input: &[u8]) -> Result<(std::process::ExitStatus, Vec<u8>)> {
    let mut process = Process::start(cmd)?;
    let mut stdin = process.take_stdin().context("missing CLI stdin")?;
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
    let status=process.wait().await?;
    Ok((status,bytes))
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

pub(crate) fn direct_agent_compatible(profile: &Profile) -> bool {
    profile.home == Path::new("/home/provider") && match profile.driver.as_str() {
        "codex" => codex::approved_agent(profile),
        "claude" => crate::cli_agent::claude_direct_compatible(&profile.version),
        "agy" => true, // validate official headless controls via --help before proceeding.
        _ => false,
    }
}

pub(crate) struct NativePreflight {
    pub(crate) version: String,
    pub(crate) authenticated: bool,
    pub(crate) local_boundary: bool,
}

pub(crate) async fn doctor_native(root: &Path, job: &Job, driver: &str) -> Result<NativePreflight> {
    let state = State::open(root).context("Use a private --state owned by the Runner user.")?;
    let _guard = subscription_lock(&state, &job.provider, driver).context("Account is busy; retry when idle.")?;
    let profile = load_profile(&state, &job.provider, driver)
        .context("Unavailable: integrate the installed CLI using managed_setup.py apply --cli first.")?;
    let jail = managed_jail::prepare(&job.provider, 15, WORKSPACE, crate::managed_network::Route::NativeCli)
        .await?.context("Unavailable: check the native jail and network policy.")?;
    let direct = jail.public_internet();
    let gateway_tool_network = jail.gateway().map(|(_, tool_network)| tool_network);
    let scratch = managed_jail::private_scratch("runner-verify-")?;
    let invocation = Invocation::with_jail(jail, &profile, scratch.path(), job, None, false)?;
    check_version(&invocation).await.context("Unavailable: check runtime libraries and revalidate the installed CLI version.")?;
    if !direct {
        let tool_network = gateway_tool_network.context("Unavailable: missing native CLI gateway policy.")?;
        crate::cli_agent::gateway_preflight(&invocation, driver, &profile.version, tool_network)
            .await.context("Unavailable: check the gateway driver, native sandbox and tool-network policy.")?;
        return Ok(NativePreflight {version: profile.version.clone(), authenticated: false, local_boundary: driver == "codex"});
    }
    ensure!(direct_agent_compatible(&profile), "Unavailable: validate the installed native CLI version and dedicated managed account directory.");
    preflight(&invocation, true).await?;
    // This check intentionally does not claim a successful nested workspace
    // tool turn for providers without a quota-free native sandbox canary.
    Ok(NativePreflight { version: profile.version.clone(), authenticated: true, local_boundary: driver == "codex" })
}

async fn check_codex_session(p: &Invocation<'_>) -> Result<()> {
    p.capture(&["-c", r#"cli_auth_credentials_store="file""#, "login", "status"], b"").await
        .context("Unavailable: run codex-auth --action login for this profile in a private terminal.")?;
    Ok(())
}

pub(crate) async fn preflight(p: &Invocation<'_>, native_agent: bool) -> Result<()> {
    check_version(p).await?;
    // Gateway authentication is verified by the actual provider request.
    if matches!(&p.transport, Transport::Managed(jail) if jail.gateway().is_some()) {
        return Ok(());
    }
    let ok = match p.profile.driver.as_str() {
        "claude" => {
            let data = decode(&p.capture(&["auth", "status"], b"").await?)?;
            data["loggedIn"] == true && data["authMethod"] == "claude.ai"
        }
        "codex" => {
            if p.is_managed() {
                codex::prove_credential_boundary(p, native_agent).await?;
                if codex::approved_agent(p.profile) {
                    check_codex_session(p).await?;
                }
            }
            // app-server's account/read is checked after initialization.
            true
        }
        "agy" => {
            headless::agy_preflight(p).await?;
            p.capture(&["--no-server", "login", "--status"], b"").await.is_ok()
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
        text.len() <= crate::resources::output_limit(MAX_VALUE_BYTES)?,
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

/// Readiness is a local operator acceptance record for an exact staged binary,
/// not a controller-supplied capability flag. Never read provider home data.
pub(crate) fn valid_pid_namespace(value: &str) -> bool {
    value.strip_prefix("pid:[").and_then(|v|v.strip_suffix(']'))
        .is_some_and(|v|v.parse::<u64>().is_ok_and(|id| id > 0 && id.to_string() == v))
}

pub(crate) fn native_fingerprint(name: &str, driver: &str) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    State::validate_id(name)?;
    ensure!(matches!(driver, "claude" | "agy"), "unsupported native acceptance");
    let stage = Path::new("/opt/ap-runner/managed-runtime/providers").join(name);
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let configs = [
        stage.join("profile.json"),
        Path::new("/etc/ap-runner/cli-agents").join(format!("{name}.cfg")),
        Path::new("/etc/ap-runner/network-profiles").join(format!("{name}.json")),
        PathBuf::from("/opt/ap-runner/managed-runtime/rootfs/.runner-managed-image"),
    ];
    for path in configs {
        let trusted = managed_jail::operator_file(&path)?;
        ensure!(fs::metadata(&trusted)?.len() <= 64 * 1024, "native profile policy too large");
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(&fs::read(trusted)?);
        hash.update(&[0]);
    }
    let binaries = [
        stage.join(driver),
        PathBuf::from("/usr/bin/nsjail"),
        PathBuf::from("/opt/ap-runner/managed-runtime/rootfs/usr/bin/bwrap"),
        PathBuf::from("/opt/ap-runner/managed-runtime/rootfs/var/lib/dpkg/status"),
    ];
    // Setup pins the staged vendor binary's exact digest when integrating.
    // These executables are trusted root-owned files. Include inode, size and
    // nanosecond ctime/mtime: any operator update invalidates acceptance without
    // rereading hundreds of MB of CLI executable for every remote request.
    let metadata_identity = |meta: fs::Metadata| {
        format!("{}:{}:{}:{}:{}:{}:{}", meta.dev(), meta.ino(), meta.len(), meta.ctime(), meta.ctime_nsec(), meta.mtime(), meta.mtime_nsec())
    };
    for path in binaries {
        let trusted = managed_jail::operator_file(&path)?;
        hash.update(path.as_os_str().as_encoded_bytes());
        hash.update(metadata_identity(fs::metadata(trusted)?).as_bytes());
        hash.update(&[0]);
    }
    // Actual launcher's identity also changes if this policy implementation is
    // replaced; never carry an old acceptance across Runner binary upgrades.
    hash.update(metadata_identity(fs::metadata("/proc/self/exe")?).as_bytes());
    hash.update(&fs::read("/proc/sys/kernel/osrelease")?);
    Ok(hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

fn acceptance_path(state: &State, name: &str) -> Result<PathBuf> {
    State::validate_id(name)?;
    Ok(state.root().join("cli-providers").join(format!("{name}.native-verified.json")))
}

fn acceptance_models(actual: &Value, fingerprint: &str, driver: &str) -> Vec<String> {
    if actual["fingerprint"] != fingerprint || actual["driver"] != driver { return Vec::new(); }
    let valid = |model: &str| !model.is_empty() && model.len() <= 256 && model != "*" && !model.chars().any(char::is_control);
    if let Some(model) = actual["model"].as_str() {
        if actual.as_object().is_some_and(|o| o.len() == 3) && valid(model) { return vec![model.to_owned()]; }
        return Vec::new();
    }
    let Some(models) = actual["models"].as_array() else { return Vec::new(); };
    if !actual.as_object().is_some_and(|o| o.len() == 3) || models.len() > 64
        || !models.iter().all(|m| m.as_str().is_some_and(valid)) { return Vec::new(); }
    models.iter().filter_map(Value::as_str).map(str::to_owned).collect()
}

fn acceptance_matches(actual: &Value, fingerprint: &str, driver: &str, model: &str) -> bool {
    acceptance_models(actual, fingerprint, driver).iter().any(|m| m == model)
}

pub(crate) fn verified_models(state: &State, name: &str, driver: &str) -> Vec<String> {
    let Ok(fingerprint) = native_fingerprint(name, driver) else { return Vec::new(); };
    acceptance_path(state, name).ok().and_then(|p| State::read::<Value>(&p).ok())
        .map_or_else(Vec::new, |v| acceptance_models(&v, &fingerprint, driver))
}

pub(crate) fn native_accepted(state: &State, name: &str, driver: &str, model: &str) -> bool {
    native_fingerprint(name, driver).ok().is_some_and(|fingerprint| {
        acceptance_path(state, name).ok().and_then(|p| State::read::<Value>(&p).ok())
            .is_some_and(|v| acceptance_matches(&v, &fingerprint, driver, model))
    })
}

pub(crate) fn record_native_acceptance(state: &State, name: &str, driver: &str, model: &str, fingerprint: &str) -> Result<()> {
    ensure!(native_fingerprint(name, driver)? == fingerprint, "Managed profile changed during native acceptance; retry.");
    let path = acceptance_path(state, name)?;
    let mut models = State::read::<Value>(&path).ok().map_or_else(Vec::new, |v| acceptance_models(&v, fingerprint, driver));
    if !models.iter().any(|m| m == model) {
        ensure!(models.len() < 64, "too many locally accepted models");
        models.push(model.to_owned());
    }
    State::write(&path, &json!({"fingerprint":fingerprint,"driver":driver,"models":models}))
}

pub(crate) fn missing_managed() -> Value {
    json!({"outcome":"failed","agent_error":"managed_agent_unavailable"})
}

/// Operator-only actions. No controller mode, token input, or host fallback.
/// The vendor CLI itself performs authentication directly against its own
/// service; never read, forward or export native account credentials.
pub(crate) async fn codex_auth(root: &Path, name: &str, action: &str) -> Result<()> {
    cli_auth(root, name, "codex", action).await
}

pub(crate) async fn cli_auth(root: &Path, name: &str, driver: &str, action: &str) -> Result<()> {
    use std::io::IsTerminal;
    use crate::managed_network::Route;
    let args: &[&str] = match (driver, action) {
        ("codex", "login") => &["login", "--device-auth"],
        ("codex", "logout") => &["logout"],
        ("codex", "status") => &["login", "status"],
        ("claude", "login") => &["auth", "login"],
        ("claude", "logout") => &["auth", "logout"],
        ("claude", "status") => &["auth", "status"],
        ("agy", "login") => &["--no-server", "login", "--no-browser"],
        ("agy", "logout") => &["--no-server", "logout"],
        ("agy", "status") => &["--no-server", "login", "--status"],
        _ if !supports(driver) => anyhow::bail!("Choose a supported CLI driver."),
        _ => anyhow::bail!("Choose login, logout, or status."),
    };
    if action == "login" {
        ensure!(std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            "CLI login requires a private interactive terminal.");
    }
    const TIMEOUT: u64 = 120;
    let state = State::open(root).context("Configure the dedicated Runner state first.")?;
    let _subscription = subscription_lock(&state, name, driver)
        .context("The CLI account is busy or the Runner state is not writable; drain its jobs before authentication.")?;
    let profile = load_profile(&state, name, driver)
        .context("Integrate the installed CLI into its dedicated managed runtime first.")?;
    if action != "status" {
        match fs::remove_file(acceptance_path(&state, name)?) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    ensure!(direct_agent_compatible(&profile) || (driver == "codex" && codex::approved_credential_profile(&profile)),
        "CLI profile is not approved for managed authentication.");
    let scratch = managed_jail::private_scratch("runner-cli-auth-")?;
    let route = if driver == "codex" { Route::CodexInference } else { Route::NativeCli };
    let mut jail = managed_jail::prepare(name, TIMEOUT, WORKSPACE, route).await?
        .context("Managed CLI jail unavailable; check the profile's runtime and network policy.")?;
    ensure!(jail.gateway().is_none(), "Gateway profiles do not have native subscription login.");
    jail.bind_rw(scratch.path(), WORKSPACE)?;
    configure_jail_env(&mut jail, &profile.home)?;
    if driver == "agy" {
        jail.set_env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/home/provider/.runner-keyring/bus")?;
    } else if driver == "claude" {
        jail.set_env("DISABLE_AUTOUPDATER", "1")?;
    }
    let invocation = Invocation { profile: &profile, scratch: scratch.path(), transport: Transport::Managed(jail), _agy_config_guard: None };
    tokio::time::timeout(Duration::from_secs(10), check_version(&invocation))
        .await.context("CLI version check timed out.")??;
    if driver == "agy" {
        tokio::time::timeout(Duration::from_secs(10), headless::agy_preflight(&invocation))
            .await.context("AGY local configuration check timed out.")??;
    }

    let mut command = invocation.command()?;
    if driver == "codex" {
        command.args(if codex::approved_agent(&profile) { codex::AGENT_ARGS } else { codex::ISOLATION_ARGS });
    }
    command.args(args);
    if action == "login" {
        command.stdin(Stdio::inherit()).stdout(Stdio::inherit()).stderr(Stdio::inherit());
    } else {
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    }
    let mut process = Process::start(&mut command)?;
    let outcome = tokio::time::timeout(Duration::from_secs(TIMEOUT), process.wait()).await;
    ensure!(matches!(outcome, Ok(Ok(status)) if status.success()),
        "Vendor authentication action did not complete in the managed jail.");
    Ok(())
}

pub(crate) async fn execute(root: &Path, job: &Job, driver: &str, schema: &Value, _reservation: &SubscriptionGuard) -> Result<Value> {
    execute_inputs(root, job, driver, schema, _reservation, None).await
}

pub(crate) async fn execute_inputs(root: &Path, job: &Job, driver: &str, schema: &Value, _reservation: &SubscriptionGuard,
    attachments:Option<(&Path,&[crate::artifact_transfer::Manifest])>) -> Result<Value> {
    use crate::managed_network::Route;
    let route = match driver {
        "codex" => Route::CodexInference,
        "claude" => Route::NativeCli,
        // AGY's strict headless mode cannot disable all tools. Do not silently
        // promote a tool-free inference request to a workspace agent.
        "agy" => return Ok(missing_managed()),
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
    // The vendor owns each local subscription's login and refresh.
    if jail.gateway().is_none() && driver == "claude"
        && (!direct_agent_compatible(&profile) || !native_accepted(&state, &job.provider, driver, &job.model)) {
        return Ok(missing_managed());
    }
    let scratch = managed_jail::private_scratch("runner-cli-")?;
    let (path, manifests) = attachments.unwrap_or((scratch.path(), &[]));
    let invocation = Invocation::with_jail(jail, &profile, path, job, None, !manifests.is_empty())?;
    crate::resources::guard_workspace(path, Box::pin(execute_with_inputs(&invocation, job, driver, schema, manifests))).await
}

#[cfg(test)]
async fn execute_with(
    invocation: &Invocation<'_>,
    job: &Job,
    driver: &str,
    schema: &Value,
) -> Result<Value> {
    execute_with_inputs(invocation, job, driver, schema, &[]).await
}

async fn execute_with_inputs(invocation:&Invocation<'_>, job:&Job,driver:&str,schema:&Value,
    manifests:&[crate::artifact_transfer::Manifest]) -> Result<Value> {
    let start = Instant::now();
    ensure!(
        job.model.is_empty() || (job.model.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            && !job.model.chars().any(char::is_control)),
        "invalid CLI model"
    );
    if !matches!(
        tokio::time::timeout(Duration::from_secs(15), preflight(invocation, false)).await,
        Ok(Ok(()))
    ) {
        return Ok(json!({"outcome":"failed","meta":{"model":(!job.model.is_empty()).then_some(&job.model)}}));
    }
    let mut prompt = format!(
        "{}\n\n{}\n\nKeep the JSON response within approximately {} output tokens.",
        job.instructions,
        job.input,
        job.max_tokens.unwrap_or(8192)
    );
    let (text, media) = match crate::attachment_input::prepare(&invocation.scratch.join("input"), manifests, driver) {
        Ok(inputs) => inputs,
        Err(code) => return Ok(json!({"outcome":"failed","agent_error":code})),
    };
    prompt.push_str(&text);
    let mut result = match driver {
        "claude" => headless::claude(invocation, job, schema, &prompt, &media).await,
        "codex" => codex::codex(invocation, job, schema, &prompt, &media).await,
        _ => anyhow::bail!("unsupported CLI"),
    }?;
    result["duration_ms"] = json!(start.elapsed().as_millis() as u64);
    Ok(result)
}

#[cfg(test)]
mod tests;
