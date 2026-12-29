use anyhow::{Result, ensure};
use laravel::console::{command, Console};
use serde_json::{Value, json};
use std::{path::PathBuf, collections::HashMap, time::Duration};
use tokio::process::{Child, Command};
use crate::{execution::{Job, Provider}, state::State};

fn failure(error: anyhow::Error) -> laravel::Error {
    // Only explicitly typed, sanitized controller diagnostics are public.
    if let Some(reason) = error.downcast_ref::<crate::controller::ControllerError>() {
        return laravel::Error::msg(reason.to_string());
    }
    laravel::Error::msg("Runner operation failed; inspect private state and configuration.")
}
fn open(path: &str) -> Result<State> { State::open(&PathBuf::from(path)) }

const DEFAULT_STATE: &str = "/var/lib/ap-runner";
const SERVICE: &str = "ap-runner-native.service";

fn state_path(state: Option<String>) -> PathBuf {
    PathBuf::from(state.unwrap_or_else(|| DEFAULT_STATE.to_owned()))
}

fn manager_running(state: &State) -> Result<bool> {
    match state.lock("daemon") {
        Ok(lock) => { drop(lock); Ok(false) }
        Err(error) if error.downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) => Ok(true),
        Err(error) => Err(error),
    }
}

fn standalone_diagnostic(root: &std::path::Path) -> Result<crate::state::StateLock> {
    State::open(root)?.lock("manager")
}

fn update_config(
    state: &State, config: &mut crate::controller::AliasConfig, capacity: Option<usize>,
    profile: Option<String>, driver: Option<String>, model: Option<String>, profiles_file: Option<String>,
) -> Result<()> {
    if let Some(capacity) = capacity {
        ensure!((1..=256).contains(&capacity), "invalid capacity");
        config.capacity = capacity;
    }
    match (profile, driver, model, profiles_file) {
        (None, None, None, None) => {}
        (Some(profile), driver, model, None) => {
            config.inherit_shared = false;
            let driver = if let Some(driver) = driver { driver } else {
                let candidates = crate::cli_inference::configured_inventory(state)?.into_iter()
                    .filter(|(name,_)| name == &profile).map(|(_,driver)| driver).collect::<Vec<_>>();
                ensure!(candidates.len() == 1, "Profile not uniquely configured; specify its driver.");
                candidates.into_iter().next().unwrap()
            };
            let model = model.unwrap_or_else(|| "*".into());
            let policy = crate::controller::OwnedPolicy { profile, driver, model };
            if !config.profiles.iter().any(|p| p.profile == policy.profile && p.driver == policy.driver && p.model == policy.model) {
                config.profiles.push(policy);
            }
        }
        (None, None, None, Some(file)) => {
            let file = PathBuf::from(file);
            ensure!(std::fs::metadata(&file)?.len() <= 65536, "profile allowlist is too large");
            config.inherit_shared = false;
            config.profiles = State::read(&file)?;
        }
        _ => anyhow::bail!("Specify an approved profile (driver and model optional), or a profiles file."),
    }
    config.validate()
}

fn local_identity(root: &std::path::Path) -> Result<()> {
    let state = State::open(root)?;
    let _guard = state.lock("manager")?;
    let path = state.root().join("identity.json");
    if !path.exists() {
        State::write(&path, &json!({"id":uuid::Uuid::new_v4().to_string()}))?;
    }
    Ok(())
}

async fn registration_token(console: &mut Console, interactive: bool) -> laravel::Result<String> {
    use std::io::Read;
    let token = if interactive {
        console.password("Registration token?").required(true).await?
    } else {
        let mut token = String::new();
        std::io::stdin().take(4099).read_to_string(&mut token).map_err(|_| laravel::Error::msg("Invalid enrollment input."))?;
        if token.len() > 4098 { return Err(laravel::Error::msg("Enrollment input is too long.")); }
        token
    };
    Ok(token.trim_end_matches(['\n','\r']).to_owned())
}

/// Register an independent controller; the token is read from a masked prompt or stdin.
/// An explicit --replace permits atomic replacement of an existing alias.
#[command("register")]
#[allow(clippy::too_many_arguments)]
async fn register(
    #[arg(long)] state: Option<String>, #[arg(long)] alias: Option<String>,
    #[arg(long)] url: Option<String>, #[arg(long)] capacity: Option<usize>,
    #[arg(long)] replace: bool, #[arg(long)] profile: Option<String>,
    #[arg(long)] driver: Option<String>, #[arg(long)] model: Option<String>,
    #[arg(long)] profiles_file: Option<String>, console: &mut Console,
) -> laravel::Result<()> {
    use std::io::IsTerminal;
    let interactive = std::io::stdin().is_terminal();
    // Thin compatibility for older local queue clients that used register --state.
    // The controller onboarding path never requires this local identity.
    let legacy = !interactive && state.is_some() && alias.is_none() && url.is_none() && capacity.is_none()
        && !replace && profile.is_none() && driver.is_none() && model.is_none() && profiles_file.is_none();
    let root = state_path(state);
    if legacy {
        local_identity(&root).map_err(failure)?;
        console.line("Local identity initialized (legacy local queue).");
        return Ok(());
    }
    let alias = match alias {
        Some(value) => value,
        None if interactive => console.ask("Controller alias?").required(true).await?,
        None => return Err(laravel::Error::msg("Supply --alias for non-interactive registration.")),
    };
    State::validate_id(&alias).map_err(failure)?;
    if alias.len() > 64 { return Err(laravel::Error::msg("Invalid controller alias.")); }
    let local = State::open(&root).map_err(failure)?;
    let _operator = local.lock(&format!("operator-{alias}")).map_err(failure)?;
    let store = crate::controller::Store::open(&root).map_err(failure)?;
    let exists = store.aliases().map_err(failure)?.contains(&alias);
    let old = if exists { Some(store.alias_info(&alias).map_err(failure)?) } else { None };
    if let Some(info) = &old {
        console.line(format!("Current registration: {} ({}) capacity {}", info.alias, info.registration_id, info.config.capacity));
        console.line(format!("Controller URL: {}", info.controller_url));
        if !replace && (!interactive || !console.confirm("Replace this controller registration?").default(false).await?) {
            return Err(laravel::Error::msg("Registration replacement not confirmed; use --replace for automation."));
        }
    } else if replace {
        return Err(laravel::Error::msg("Cannot replace a registration that does not exist."));
    }
    let url = match url {
        Some(value) => value,
        None if interactive => {
            let default = old.as_ref().map(|info| info.controller_url.as_str()).unwrap_or("");
            console.ask("Controller URL ending /runner/v1/?").default(default).required(true).await?
        }
        None => old.as_ref().map(|info| info.controller_url.clone()).ok_or_else(|| laravel::Error::msg("Controller URL is required via --url."))?,
    };
    let mut config = old.as_ref().map(|info| info.config.clone()).unwrap_or_default();
    let capacity = if capacity.is_none() && interactive && old.is_none() {
        let value = console.ask("Worker capacity?").default(config.capacity.to_string()).await?;
        Some(value.parse::<usize>().map_err(|_| laravel::Error::msg("Invalid capacity."))?)
    } else { capacity };
    update_config(&local, &mut config, capacity, profile, driver, model, profiles_file).map_err(failure)?;
    let token = registration_token(console, interactive).await?;
    let client = crate::controller::Client::new().map_err(failure)?;
    client.enroll_configured(&store, &alias, &url, &token, config, exists).await.map_err(failure)?;
    console.line(format!("Controller {alias} registered. The daemon will connect automatically."));
    Ok(())
}

/// Compatibility alias for noninteractive initial enrollment; use register instead.
#[command("controller-enroll")]
async fn controller_enroll(
    #[arg(long)] state: String, #[arg(long)] alias: String, #[arg(long)] url: String,
    console: &mut Console,
) -> laravel::Result<()> {
    use std::io::IsTerminal;
    if std::io::stdin().is_terminal() {
        return Err(laravel::Error::msg("Supply the one-time token on stdin, or use register for an interactive prompt."));
    }
    let token = registration_token(console, false).await?;
    let store = crate::controller::Store::open(PathBuf::from(state).as_path()).map_err(failure)?;
    crate::controller::Client::new().map_err(failure)?.enroll(&store, &alias, &url, &token).await.map_err(failure)?;
    console.line("Controller enrolled; heartbeat and execution readiness are not yet checked.");
    Ok(())
}

/// Change an existing alias capacity or approved profile allowlist without re-enrollment.
#[command("configure")]
#[allow(clippy::too_many_arguments)]
async fn configure(
    #[arg(long)] state: Option<String>, #[arg(long)] alias: Option<String>,
    #[arg(long)] shared: bool, #[arg(long)] inherit_shared: bool,
    #[arg(long)] interval_seconds: Option<u64>,
    #[arg(long)] capacity: Option<usize>, #[arg(long)] profile: Option<String>,
    #[arg(long)] driver: Option<String>, #[arg(long)] model: Option<String>,
    #[arg(long)] profiles_file: Option<String>, console: &mut Console,
) -> laravel::Result<()> {
    let root = state_path(state);
    let store = crate::controller::Store::open(&root).map_err(failure)?;
    if shared {
        if alias.is_some() || capacity.is_some() || inherit_shared || interval_seconds.is_some() {
            return Err(laravel::Error::msg("Shared provider policy cannot set alias capacity or polling interval."));
        }
        let local = State::open(&root).map_err(failure)?;
        let _operator = local.lock("operator-shared-policy").map_err(failure)?;
        let mut config = crate::controller::AliasConfig { profiles: store.shared_profiles().map_err(failure)?, ..Default::default() };
        update_config(&local, &mut config, None, profile, driver, model, profiles_file).map_err(failure)?;
        store.configure_shared_profiles(config.profiles).map_err(failure)?;
        console.line("Shared operator-approved profiles saved; inheriting aliases reload automatically.");
        return Ok(());
    }
    let alias = alias.ok_or_else(|| laravel::Error::msg("Supply --alias or --shared."))?;
    State::validate_id(&alias).map_err(failure)?;
    let local = State::open(&root).map_err(failure)?;
    let _operator = local.lock(&format!("operator-{alias}")).map_err(failure)?;
    let store = crate::controller::Store::open(&root).map_err(failure)?;
    let mut config = store.alias_config(&alias).map_err(failure)?;
    if let Some(seconds) = interval_seconds {
        if !(1..=120).contains(&seconds) {
            return Err(laravel::Error::msg("Polling interval must be 1–120 seconds."));
        }
        config.interval_seconds = seconds;
    }
    if inherit_shared {
        if profile.is_some() || driver.is_some() || model.is_some() || profiles_file.is_some() { return Err(laravel::Error::msg("Choose shared inheritance or explicit profiles.")); }
        config.profiles.clear();
        config.inherit_shared = true;
    }
    update_config(&local, &mut config, capacity, profile, driver, model, profiles_file).map_err(failure)?;
    store.configure_alias(&alias, config).map_err(failure)?;
    console.line("Controller configuration saved; active jobs will drain naturally if capacity decreases.");
    Ok(())
}

/// Drain and forget only the chosen local registration. Revoke it at the controller separately.
#[command("unregister")]
async fn unregister(
    #[arg(long)] state: Option<String>, #[arg(long)] alias: String,
    #[arg(long)] yes: bool, console: &mut Console,
) -> laravel::Result<()> {
    use std::io::IsTerminal;
    let root = state_path(state);
    State::validate_id(&alias).map_err(failure)?;
    let local = State::open(&root).map_err(failure)?;
    let _operator = local.lock(&format!("operator-{alias}")).map_err(failure)?;
    let store = crate::controller::Store::open(&root).map_err(failure)?;
    let info = store.alias_info(&alias).map_err(failure)?;
    console.line(format!("Remove local registration {} ({})?", info.alias, info.registration_id));
    if !yes && (!std::io::stdin().is_terminal() || !console.confirm("Drain and remove this alias?").default(false).await?) {
        return Err(laravel::Error::msg("Unregister not confirmed; use --yes for automation."));
    }
    store.forget_drained(&alias).await.map_err(failure)?;
    console.line("Local alias unregistered; revoke its credentials at the controller if not already revoked.");
    Ok(())
}

/// Prepare the host and install one systemd unit without starting or enabling it.
#[command("setup")]
async fn setup(#[arg(long)] runner_binary: Option<String>,
    #[arg(long)] job_cpu_seconds: Option<u64>, #[arg(long)] job_address_space_mib: Option<u64>,
    #[arg(long)] job_file_mib: Option<u64>, #[arg(long)] job_max_cpus: Option<u64>,
    #[arg(long)] job_cgroup_parent: Option<String>, #[arg(long)] job_cgroup_pids: Option<u64>,
    #[arg(long)] job_cgroup_memory_mib: Option<u64>, #[arg(long)] job_cgroup_cpu_ms: Option<u64>,
    console: &mut Console) -> laravel::Result<()> {
    use tokio::io::AsyncWriteExt;
    let current = std::env::current_exe().map_err(|_| laravel::Error::msg("Cannot resolve Runner binary."))?;
    let binary = runner_binary.map(PathBuf::from).unwrap_or_else(|| {
        if current.starts_with("/opt/ap-runner/releases") { PathBuf::from("/opt/ap-runner/current/ap-runner") } else { current }
    });
    let mut command = Command::new("/usr/bin/python3");
    command.args(["-I","-","apply","--install-service","--runner-binary"]).arg(binary);
    if let Some(parent)=job_cgroup_parent { command.arg("--job-cgroup-parent").arg(parent); }
    for (option,value) in [("--job-cpu-seconds",job_cpu_seconds),("--job-address-space-mib",job_address_space_mib),
        ("--job-file-mib",job_file_mib),("--job-max-cpus",job_max_cpus),("--job-cgroup-pids",job_cgroup_pids),
        ("--job-cgroup-memory-mib",job_cgroup_memory_mib),("--job-cgroup-cpu-ms",job_cgroup_cpu_ms)] {
        if let Some(value)=value {command.arg(option).arg(value.to_string());}
    }
    let mut child = command.stdin(std::process::Stdio::piped()).spawn()
        .map_err(|_| laravel::Error::msg("Setup requires Python 3 and a supported Linux host."))?;
    let mut stdin = child.stdin.take().ok_or_else(|| laravel::Error::msg("Cannot open setup input."))?;
    stdin.write_all(include_bytes!("../deploy/managed_setup.py")).await.map_err(|_| laravel::Error::msg("Cannot send setup program."))?;
    drop(stdin);
    let status = child.wait().await.map_err(|_| laravel::Error::msg("Setup did not finish."))?;
    if !status.success() { return Err(laravel::Error::msg("Host setup failed; review the diagnostics above.")); }
    console.line("Setup complete. Register controllers, then use start.");
    Ok(())
}

async fn service_action(action: &str) -> laravel::Result<()> {
    let status = Command::new("/usr/bin/systemctl").args([action, SERVICE]).status().await
        .map_err(|_| laravel::Error::msg("Systemd operation unavailable."))?;
    if !status.success() { return Err(laravel::Error::msg("Systemd operation failed. Check service permissions and logs.")); }
    Ok(())
}

#[command("start")]
async fn start() -> laravel::Result<()> { service_action("start").await }
#[command("stop")]
async fn stop() -> laravel::Result<()> { service_action("stop").await }
#[command("restart")]
async fn restart() -> laravel::Result<()> { service_action("restart").await }

/// Machine-readable compatibility contract for the root-owned release updater.
/// Format 2 adds optional acknowledged/compacted job records; it reads legacy
/// format 1 but old binaries cannot be assumed to read new format-2 records.
#[command("state-format")]
async fn state_format(console:&mut Console)->laravel::Result<()> {
    console.line(json!({"minimum_read":1,"maximum_read":2,"write":2}).to_string());
    Ok(())
}

/// Display sanitized current daemon and per-controller capacity/status.
#[command("status")]
async fn status(#[arg(long)] state: Option<String>, #[arg(long)] json: bool, console: &mut Console) -> laravel::Result<()> {
    let root = state_path(state);
    let local = State::open(&root).map_err(failure)?;
    let running = manager_running(&local).map_err(failure)?;
    let store = crate::controller::Store::open(&root).map_err(failure)?;
    let (pid,uptime)=crate::observability::daemon_uptime(&local,running);
    let service=if root==PathBuf::from(DEFAULT_STATE) {crate::observability::service_status().await} else {Value::Null};
    let now=std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0,|d|d.as_secs());
    let resources=crate::resources::status_snapshot(&root).await;
    let mut controllers=Vec::new();
    let mut total_active=0usize;
    let mut total_capacity=0usize;
    let mut incomplete=false;
    let mut counts_complete=true;
    let mut config_complete=true;
    for alias in store.aliases().map_err(failure)? {
        let info=match store.alias_info(&alias) {
            Ok(info)=>info,
            Err(_)=>{controllers.push(json!({"alias":alias,"registration":"invalid_local_state","connection":"unknown"}));incomplete=true;counts_complete=false;config_complete=false;continue;}
        };
        let observed=running && info.status!="not_running";
        let active=observed.then_some(info.active);
        let effective=observed.then_some(info.effective_capacity);
        let advertised=if observed {info.advertised_capacity} else {None};
        if running && !observed { incomplete=true; counts_complete=false; }
        let state=if running {info.status.as_str()} else {"daemon_stopped"};
        let limitation=match state {
            "resource_unavailable"=>"host_resource_pressure",
            "recovery_unavailable"=>"durable_recovery_unavailable",
            "provider_unavailable"=>"local_provider_prerequisites",
            "needs_configuration"=>"no_approved_profiles",
            "connected_legacy"=>"legacy_controller_single_claim",
            "registration_revoked_or_invalid"|"credential_expired"=>"registration_credentials",
            "draining"|"daemon_stopped"=>"not_admitting",
            "connecting"|"reconnecting"|"not_running"=>"connection_unverified",
            _ if effective.is_some_and(|n|n<info.config.capacity)=>"provider_or_account_limit",
            _ if advertised.zip(effective).is_some_and(|(a,e)|a<e)=>"temporary_profile_availability",
            _=>"none_observed"
        };
        let policies=store.resolved_profiles(&info.config).ok();
        let providers:Option<Vec<Value>>=policies.as_ref().map(|profiles|profiles.iter().map(|p|{
            let prerequisites=crate::cli_inference::profile_configured(&local,&p.profile,&p.driver);
            let network=crate::managed_network::policy_name(&p.profile).ok();
            let verified=crate::cli_inference::verified_models(&local,&p.profile,&p.driver);
            json!({"profile":p.profile,"driver":p.driver,"model_policy":p.model,
                "authorized":true,"local_prerequisites":prerequisites,
                "sandbox_policy_present":crate::managed_jail::configured(&p.profile),
                "network_policy":network,"recorded_native_verified_models":verified,
                "live_readiness":"not_inferred_from_configuration"})
        }).collect());
        let pending=store.pending_status(&alias).ok();
        if pending.is_none() || policies.is_none(){incomplete=true;}
        controllers.push(json!({"alias":alias,"registration":"enrolled","registration_id":info.registration_id,
            "connection":state,"credential_state":if now==0{"unknown"}else if info.refresh_expires_at<=now{"expired"}else if state=="registration_revoked_or_invalid"{"rejected"}else{"refresh_not_expired"},
            "credential_generation":info.credential_generation,"refresh_expires_at":info.refresh_expires_at,
            "last_heartbeat_at":info.last_heartbeat_at,"configured_capacity":info.config.capacity,
            "connection_failure":if observed { info.connection_failure.as_ref() } else { None },
            "effective_capacity":effective,"advertised_capacity":advertised,"claimed":active,
            "executing":observed.then_some(info.executing),"active_artifact_transfers":observed.then_some(info.active_artifact_transfers),
            "capacity_limitation":limitation,"pending":pending,"providers":providers}));
        total_active+=active.unwrap_or(0);
        total_capacity+=info.config.capacity;
    }
    let shared=store.shared_profiles().map_err(failure)?;
    let inventory:Vec<_>=crate::cli_inference::configured_inventory(&local).map_err(failure)?.into_iter().map(|(profile,driver)|{
        let approved=shared.iter().any(|p|p.profile==profile && p.driver==driver);
        let prerequisites=crate::cli_inference::profile_configured(&local,&profile,&driver);
        json!({"profile":profile,"driver":driver,"shared_allowed":approved,"local_prerequisites":prerequisites,"live_readiness":"not_inferred"})
    }).collect();
    let total_claimed=(running && counts_complete).then_some(total_active);
    let total_configured=config_complete.then_some(total_capacity);
    let observation=json!({"runner_version":env!("CARGO_PKG_VERSION"),"build_commit":option_env!("RUNNER_BUILD_COMMIT"),
        "daemon_running":running,"daemon_pid":pid,"uptime_seconds":uptime,"service":service,
        "controllers":controllers,"total_claimed":total_claimed,
        "total_configured_capacity":total_configured,"partial":incomplete,"host_resources":resources,
        "integrated_profiles":inventory});
    if json {console.line(serde_json::to_string_pretty(&observation)?);}
    else {
        console.line(format!("Runner: {}  Version: {}  Uptime: {}",if running{"Running"}else{"Stopped"},env!("CARGO_PKG_VERSION"),
            uptime.map(|v|format!("{v}s")).unwrap_or_else(||"unknown".into())));
        console.line(format!("Service: {}",observation["service"]));
        console.line("Controllers: Alias | State | Claimed / Executing | Config / Effective / Advertised");
        for c in observation["controllers"].as_array().unwrap() {
            let field=|key:&str|c[key].as_str().map(str::to_owned).unwrap_or_else(||if c[key].is_null(){"unknown".into()}else{c[key].to_string()});
            console.line(format!("{}  {}  {}/{}  {}/{}/{}",field("alias"),field("connection"),field("claimed"),field("executing"),
                field("configured_capacity"),field("effective_capacity"),field("advertised_capacity")));
            console.line(format!("  Registration: {}  Credential: {}  Heartbeat epoch: {}  Limit: {}",
                field("registration"),field("credential_state"),field("last_heartbeat_at"),field("capacity_limitation")));
            if !c["connection_failure"].is_null() {
                console.line(format!("  Connection failure: {} (inspect controller configuration/logs)", c["connection_failure"]));
            }
            console.line(format!("  Pending: {}  Active transfers: {}",field("pending"),field("active_artifact_transfers")));
            console.line(format!("  Providers: {}",field("providers")));
        }
        let active_text = if running { total_claimed.map(|n|n.to_string()).unwrap_or_else(||"unknown".into()) } else { "0".into() };
        console.line(format!("Total active jobs: {active_text}"));
        console.line(format!("Total configured capacity: {}",total_configured.map(|n|n.to_string()).unwrap_or_else(||"unknown".into())));
        console.line(format!("Host resources: {}",observation["host_resources"]));
        console.line("Integrated provider profiles (discovery does not grant access):");
        for profile in inventory {console.line(profile.to_string());}
        if incomplete {console.line("Some local observations are incomplete; unknown values are not zero.");}
    }
    Ok(())
}

/// View one service journal, optionally filtered by a validated alias.
#[command("logs")]
async fn logs(#[arg(long)] alias: Option<String>, #[arg(long)] follow: bool) -> laravel::Result<()> {
    let mut cmd = Command::new("/usr/bin/journalctl");
    cmd.args(["--unit", SERVICE, "--no-pager", "--lines", "100"]);
    if let Some(alias) = alias {
        State::validate_id(&alias).map_err(failure)?;
        cmd.args(["--grep", &format!(r"\[alias:{alias}\]")]);
    }
    if follow { cmd.arg("--follow"); }
    if !cmd.status().await.map_err(|_| laravel::Error::msg("Journal unavailable."))?.success() {
        return Err(laravel::Error::msg("Unable to read Runner logs. Check journal permissions."));
    }
    Ok(())
}

/// Refresh one application controller session without printing credentials.
#[command("controller-refresh")]
async fn controller_refresh(
    #[arg(long)] state: String, #[arg(long)] alias: String, console: &mut Console,
) -> laravel::Result<()> {
    let _diagnostic = standalone_diagnostic(&PathBuf::from(&state)).map_err(|_| laravel::Error::msg("Stop the daemon before standalone controller diagnostics."))?;
    let store = crate::controller::Store::open(PathBuf::from(state).as_path()).map_err(failure)?;
    let client = crate::controller::Client::new().map_err(failure)?;
    client.refresh(&store, &alias).await.map_err(failure)?;
    console.line("Controller session rotated.");
    Ok(())
}

/// Verify one controller connection without advertising work or provider readiness.
#[command("controller-heartbeat")]
async fn controller_heartbeat(
    #[arg(long)] state: String, #[arg(long)] alias: String, console: &mut Console,
) -> laravel::Result<()> {
    let _diagnostic = standalone_diagnostic(&PathBuf::from(&state)).map_err(|_| laravel::Error::msg("Stop the daemon before standalone controller diagnostics."))?;
    let store = crate::controller::Store::open(PathBuf::from(state).as_path()).map_err(failure)?;
    let client = crate::controller::Client::new().map_err(failure)?;
    client.registration_heartbeat(&store, &alias).await.map_err(failure)?;
    console.line("Controller heartbeat acknowledged; no work capacity or provider readiness advertised.");
    Ok(())
}

/// Run one explicitly scoped API text probe; not a production worker.
#[command("controller-probe")]
async fn controller_probe(
    #[arg(long)] state: String, #[arg(long)] alias: String, #[arg(long)] profile: String,
    #[arg(long)] driver: String, #[arg(long)] model: String, console: &mut Console,
) -> laravel::Result<()> {
    let _diagnostic = standalone_diagnostic(&PathBuf::from(&state)).map_err(|_| laravel::Error::msg("Stop the daemon before standalone controller diagnostics."))?;
    let store = crate::controller::Store::open(PathBuf::from(state).as_path()).map_err(failure)?;
    let client = crate::controller::Client::new().map_err(failure)?;
    let policy = crate::controller_probe::ProbePolicy { profile: &profile, driver: &driver, model: &model };
    let sent = client.run_text_probe(&store, &alias, &policy).await.map_err(failure)?;
    if sent { console.line("One probe receipt acknowledged by controller; inspect its outcome there."); }
    else { console.line("No probe job was available."); }
    Ok(())
}

/// Execute one scoped API job returning a JSON object for controller validation.
#[command("controller-json-once")]
async fn controller_json_once(
    #[arg(long)] state: String, #[arg(long)] alias: String, #[arg(long)] profile: String,
    #[arg(long)] driver: String, #[arg(long)] model: String, #[arg(long)] max_timeout_seconds: Option<u64>, console: &mut Console,
) -> laravel::Result<()> {
    let _diagnostic = standalone_diagnostic(&PathBuf::from(&state)).map_err(|_| laravel::Error::msg("Stop the daemon before standalone controller diagnostics."))?;
    let store = crate::controller::Store::open(PathBuf::from(state).as_path()).map_err(failure)?;
    let client = crate::controller::Client::new().map_err(failure)?;
    let policy = crate::controller_probe::ProbePolicy { profile: &profile, driver: &driver, model: &model };
    let sent = client.run_json_job_with_limit(&store, &alias, &policy, max_timeout_seconds.unwrap_or(crate::execution::MAX_JOB_SECONDS)).await.map_err(failure)?;
    if sent { console.line("One JSON-job receipt acknowledged; inspect its outcome at the controller."); }
    else { console.line("No job was available."); }
    Ok(())
}

/// Poll one controller over a bounded number of JSON jobs with graceful drain.
#[command("controller-json-loop")]
async fn controller_json_loop(
    #[arg(long)] state: String, #[arg(long)] alias: String, #[arg(long)] profile: String,
    #[arg(long)] driver: String, #[arg(long)] model: String, #[arg(long)] max_jobs: Option<u16>,
    #[arg(long)] idle_polls: Option<u16>, #[arg(long)] interval_seconds: Option<u64>,
    #[arg(long)] continuous: bool, #[arg(long)] additional_profiles: Option<String>,
    #[arg(long)] max_timeout_seconds: Option<u64>, console: &mut Console,
) -> laravel::Result<()> {
    async fn run(
        state: String, alias: &str, policies: &[crate::controller_probe::ProbePolicy<'_>],
        max_jobs: u16, idle_polls: u16, interval_seconds: u64, max_timeout_seconds: u64,
    ) -> Result<crate::controller_guard::LoopSummary> {
        ensure!(((max_jobs == 0 && idle_polls == 0) || ((1..=64).contains(&max_jobs) && (1..=20).contains(&idle_polls)))
            && (5..=120).contains(&interval_seconds)
            && (1..=crate::execution::MAX_JOB_SECONDS).contains(&max_timeout_seconds), "invalid controller loop bounds");
        let _diagnostic = standalone_diagnostic(&PathBuf::from(&state))?;
        let store = crate::controller::Store::open(PathBuf::from(state).as_path())?;
        let client = crate::controller::Client::new()?;
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        let draining = std::sync::atomic::AtomicBool::new(false);
        let shutdown = async {
            tokio::select! { _ = term.recv() => {}, _ = interrupt.recv() => {} }
            draining.store(true, std::sync::atomic::Ordering::Release);
        };
        crate::controller_guard::bounded_work_loop(shutdown,max_jobs,idle_polls,
            Duration::from_secs(interval_seconds), || client.run_json_job_until_drain(&store, alias, policies, max_timeout_seconds, &draining)).await
    }
    let policy=crate::controller_probe::ProbePolicy{profile:&profile,driver:&driver,model:&model};
    let mut policies = vec![policy];
    // The optional file is an operator-owned allowlist of exact tuples, not a
    // controller-supplied workspace, credential or capability registry.
    let additional = match additional_profiles {
        Some(path) => {
            use std::io::Read;
            let mut text = String::new();
            std::fs::File::open(path).and_then(|file| file.take(65537).read_to_string(&mut text)).map_err(|_| laravel::Error::msg("Cannot read additional profile allowlist."))?;
            if text.len() > 65536 { return Err(laravel::Error::msg("Profile allowlist is too large.")); }
            text
        }
        None => "[]".to_owned(),
    };
    let extra: Vec<crate::controller_probe::ProbePolicy<'_>> = serde_json::from_str(&additional).map_err(|_| laravel::Error::msg("Invalid additional profile allowlist."))?;
    if extra.len() > 63 { return Err(laravel::Error::msg("Too many additional profiles.")); }
    policies.extend(extra);
    for item in &policies {
        State::validate_id(item.profile).map_err(failure)?;
        if item.driver.trim().is_empty() || item.model.trim().is_empty() || item.driver.len() > 128 || item.model.len() > 256 {
            return Err(laravel::Error::msg("Invalid profile driver or model."));
        }
    }
    if continuous && (max_jobs.is_some() || idle_polls.is_some()) {
        return Err(laravel::Error::msg("--continuous cannot be combined with job or idle caps."));
    }
    // A bounded command cannot request the internal zero-cap sentinel.
    if !continuous && (max_jobs == Some(0) || idle_polls == Some(0)) {
        return Err(laravel::Error::msg("Controller loop caps must be positive."));
    }
    if continuous {
        // Deprecated production entry point: save this alias's explicit operator
        // allowlist and use the same daemon as the new service.
        let root = PathBuf::from(state);
        let store = crate::controller::Store::open(&root).map_err(failure)?;
        let mut config = store.alias_config(&alias).map_err(failure)?;
        config.profiles = policies.iter().map(|p| crate::controller::OwnedPolicy {
            profile: p.profile.to_owned(), driver: p.driver.to_owned(), model: p.model.to_owned()
        }).collect();
        config.interval_seconds = interval_seconds.unwrap_or(15);
        config.max_timeout_seconds = max_timeout_seconds.unwrap_or(crate::execution::MAX_JOB_SECONDS);
        store.configure_alias(&alias, config).map_err(failure)?;
        console.line("Using unified Runner daemon; prefer configure and start.");
        return run_daemon(root, None).await.map_err(failure);
    }
    let summary=run(state,&alias,&policies,max_jobs.unwrap_or(8),idle_polls.unwrap_or(3),
        interval_seconds.unwrap_or(15),max_timeout_seconds.unwrap_or(crate::execution::MAX_JOB_SECONDS)).await.map_err(failure)?;
    console.line(format!("Acknowledged receipts: {}; drained: {}.",summary.completed,summary.drained));
    Ok(())
}

/// Pin an operator-installed CLI executable and version.
#[command("configure-cli-provider")]
async fn configure_cli_provider(
    #[arg(long)] state: String, #[arg(long)] profile: String, #[arg(long)] file: String,
    console: &mut Console,
) -> laravel::Result<()> {
    crate::cli_inference::configure(PathBuf::from(state).as_path(), &profile, PathBuf::from(file).as_path())
        .map_err(failure)?;
    console.line("CLI profile saved; authentication and provider execution are not yet verified.");
    Ok(())
}

/// Manage the dedicated Codex login inside its existing managed jail.
#[command("codex-auth")]
async fn codex_auth(
    #[arg(long)] state: String, #[arg(long)] profile: String, #[arg(long)] action: String,
    console: &mut Console,
) -> laravel::Result<()> {
    crate::cli_inference::codex_auth(PathBuf::from(state).as_path(), &profile, &action).await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    console.line("Codex auth action completed inside the managed jail; inference was not tested.");
    Ok(())
}

/// Use the vendor's official auth command in the dedicated managed profile.
#[command("cli-auth")]
async fn cli_auth(
    #[arg(long)] state: String, #[arg(long)] profile: String, #[arg(long)] driver: String,
    #[arg(long)] action: String, console: &mut Console,
) -> laravel::Result<()> {
    crate::cli_inference::cli_auth(PathBuf::from(state).as_path(), &profile, &driver, &action).await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    console.line("Official CLI auth action completed; live execution was not tested.");
    Ok(())
}

/// Verify the jail, optional controller and native profile. Only --live-model spends quota.
#[command("doctor")]
async fn doctor(
    #[arg(long)] profile: Option<String>,
    #[arg(long)] mode: Option<String>,
    #[arg(long)] online: bool,
    #[arg(long)] state: Option<String>,
    #[arg(long)] alias: Option<String>,
    #[arg(long)] driver: Option<String>,
    #[arg(long)] live_model: Option<String>,
    console: &mut Console,
) -> laravel::Result<()> {
    use crate::managed_network::Route;
    let route = match mode.as_deref().unwrap_or("api_inference") {
        "api_inference" => Route::Api,
        "cli_inference" => Route::CodexInference,
        "cli_gateway" => Route::CliGateway,
        "cli_agent" => Route::NativeCli,
        _ => return Err(laravel::Error::msg("Unknown managed execution mode.")),
    };
    if live_model.is_some() && (mode.is_none() || !matches!(route, Route::NativeCli|Route::Api)) {
        return Err(laravel::Error::msg("Use --mode cli_agent or api_inference for --live-model."));
    }
    if driver.is_some() && !matches!(route,Route::NativeCli|Route::Api) {
        return Err(laravel::Error::msg("Use --mode cli_agent or api_inference for --driver."));
    }
    let profile = profile.as_deref().unwrap_or("default");
    State::validate_id(profile).map_err(|_|laravel::Error::msg("Invalid managed profile identifier."))?;
    if live_model.as_deref().is_some_and(|model|model.is_empty()||model=="*"||model.len()>256||model.chars().any(char::is_control)) {
        return Err(laravel::Error::msg("Select one exact live model."));
    }
    let root = PathBuf::from(state.as_deref().unwrap_or("/var/lib/ap-runner"));
    let selected_driver=driver.clone().or_else(||match route {
        Route::NativeCli=>Some("codex".into()),
        Route::Api=>State::open(&root).ok().and_then(|s|s.path("providers",profile).ok())
            .and_then(|p|State::read::<Provider>(&p).ok()).map(|p|p.driver),
        _=>None,
    });
    crate::managed_jail::doctor(profile, route, online).await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    console.line("Runtime / Sandbox: executable; NsJail workspace read/write and host marker checks passed.");
    console.line(format!("Network policy: {}", crate::managed_network::policy_name(profile).map_err(failure)?));
    if online {
        console.line("HTTPS probe passed for the configured network route.");
    }
    if let Some(alias) = alias.as_deref() {
        let store = crate::controller::Store::open(&root).map_err(failure)?;
        let info=store.alias_info(alias).map_err(failure)?;
        let allowed=store.resolved_profiles(&info.config).map_err(failure)?;
        let selected=allowed.iter().any(|p|p.profile==profile && selected_driver.as_deref().is_some_and(|d|d==p.driver)
            && live_model.as_deref().is_none_or(|model|p.model=="*"||p.model==model));
        console.line(format!("Authorization: {}.",if selected{"profile/model allowed by alias policy"}else{"not authorized for this alias"}));
        if live_model.is_some()&&!selected {return Err(laravel::Error::msg("Selected profile/model is not approved for this alias."));}
        if manager_running(&State::open(&root).map_err(failure)?).map_err(failure)? {
            let info = store.alias_info(alias).map_err(failure)?;
            console.line(format!("Controller {}: {} (observed daemon state)", info.alias, info.status));
        } else {
            let _diagnostic = standalone_diagnostic(&root).map_err(|_| laravel::Error::msg("Daemon started; inspect its status instead."))?;
            let client = crate::controller::Client::new().map_err(failure)?;
            client.registration_heartbeat(&store, alias).await.map_err(failure)?;
            console.line("Controller heartbeat acknowledged.");
        }
    }
    if matches!(route, Route::NativeCli) {
        let driver = driver.as_deref().unwrap_or("codex");
        let challenge = uuid::Uuid::new_v4().to_string();
        let job: Job = serde_json::from_value(json!({
            "provider":profile, "model":live_model.as_deref().unwrap_or("unused"),
            "input":challenge, "timeout":90, "max_steps":1,
            "instructions":"Use shell commands to read the input and write result.json containing just the input as the string field proof."
        }))?;
        let preflight = tokio::time::timeout(Duration::from_secs(30),
            crate::cli_inference::doctor_native(&root, &job, driver)).await
            .map_err(|_| laravel::Error::msg("Unavailable: native check timed out."))?
            .map_err(|error| laravel::Error::msg(error.to_string()))?;
        console.line("Installed / Discovered / Configured / Compatible: staged in-jail CLI version verified.");
        console.line(format!("Verified CLI version: {}", preflight.version));
        if preflight.authenticated {
            console.line("Authenticated locally; official account status verified (not proof of live execution).");
            if preflight.local_boundary { console.line("Native sandbox canary passed."); }
            else { console.line("Nested native boundary requires explicit live acceptance; no readiness claim."); }
        } else {
            console.line("Gateway profile; authentication and execution need a live provider check.");
        }
        if live_model.is_some() {
            let schema = json!({"type":"object","properties":{"proof":{"type":"string"}},"required":["proof"],"additionalProperties":false});
            let result = tokio::time::timeout(Duration::from_secs(job.timeout),
                crate::cli_agent::execute_acceptance(&root, &job, driver, &schema)).await
                .map_err(|_| laravel::Error::msg("Live workspace attempt timed out."))?
                .map_err(failure)?;
            let proof = result["text"].as_str().and_then(|s| serde_json::from_str::<Value>(s).ok());
            if result["outcome"] != "completed" || proof != Some(json!({"proof":challenge})) {
                return Err(laravel::Error::msg("Unavailable: live workspace result failed. Check model access and native tool permissions."));
            }
            console.line("Live Verified / Ready for the tested model. Live workspace challenge passed.");
        } else {
            let verified=crate::cli_inference::verified_models(&State::open(&root).map_err(failure)?,profile,driver);
            console.line(format!("Previously verified native models for unchanged runtime: {}",json!(verified)));
            console.line("Model / Execution readiness: not live checked now. Add --live-model MODEL for explicit billable verification.");
        }
    } else if matches!(route,Route::Api) {
        // API credentials may be lease-only. A configuration check is never
        // authentication or model verification, and no paid call is made by default.
        let state=State::open(&root).ok();
        let provider=state.as_ref().and_then(|s|s.path("providers",profile).ok())
            .and_then(|path|State::read::<Provider>(&path).ok());
        let driver=driver.as_deref().or_else(||provider.as_ref().map(|p|p.driver.as_str()));
        if let (Some(state),Some(driver))=(state.as_ref(),driver) {
            let local=crate::controller_probe::config_for(state,profile,driver).is_ok();
            let lease=crate::controller_probe::lease_profile(state,profile,driver).is_ok();
            console.line(format!("Configured API profile: {}.",if local{"local provider configuration valid"}else if lease{"lease-scoped credential required"}else{"unavailable"}));
            if let Some(model)=live_model.as_deref() {
                if !local {return Err(laravel::Error::msg("Live API check needs a valid locally configured credential. Lease-only profiles require a live controller job."));}
                let nonce=uuid::Uuid::new_v4().to_string();
                let job:Job=serde_json::from_value(json!({"provider":profile,"model":model,
                    "input":format!("Return exactly a JSON object with proof equal to {nonce}."),"instructions":"Return only JSON; no tools.",
                    "timeout":60,"max_steps":1,"max_tokens":128}))?;
                job.validate().map_err(failure)?;
                let result=tokio::time::timeout(Duration::from_secs(60),
                    crate::controller_probe::execute_api(&root,&job,driver,None,None)).await
                    .map_err(|_|laravel::Error::msg("Live API inference timed out."))?.map_err(failure)?;
                let proof=result["text"].as_str().and_then(|s|crate::controller_jobs::parse_unique(s).ok());
                if result["outcome"]!="completed" || proof!=Some(json!({"proof":nonce})) {
                    let receipt=crate::controller_probe::from_execution(&json!({"job_key":"doctor","attempt_id":"operator","request_sha256":"0".repeat(64)}),driver,model,&result);
                    console.line(format!("Sanitized live result: {}",receipt["error"]));
                    return Err(laravel::Error::msg("Live API verification did not complete the challenge."));
                }
                console.line("Live Verified / Ready for the tested API model. Authentication/connection and exact result verified.");
            } else { console.line("Authenticated / Model verified / Execution ready: not live checked. Use --live-model MODEL explicitly."); }
        } else {
            if live_model.is_some(){return Err(laravel::Error::msg("Configure an API provider profile before live verification."));}
            console.line("API provider configuration and model readiness: not verified; select a configured profile to check.");
        }
    }
    Ok(())
}

/// Discover installed command-line providers without authenticating or running them.
#[command("discover")]
async fn discover(#[arg(long)] state: Option<String>, console: &mut Console) -> laravel::Result<()> {
    let root = state_path(state);
    let integrated = if root.is_dir() {
        crate::cli_inference::configured_inventory(&State::open(&root).map_err(failure)?).map_err(failure)?
    } else { Vec::new() };
    let names = ["codex", "claude", "agy", "copilot"];
    let paths = std::env::var_os("PATH").unwrap_or_default();
    let found: Vec<_> = names.iter().map(|name| {
        use std::os::unix::fs::PermissionsExt;
        let executable = std::env::split_paths(&paths)
            .map(|path| path.join(name))
            .find(|file| file.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0));
        let docs = match *name {
            "codex" => "https://developers.openai.com/codex/cli/",
            "claude" => "https://code.claude.com/docs/en/setup",
            "agy" => "https://antigravity.google/docs/cli/",
            _ => "https://docs.github.com/en/copilot/",
        };
        json!({"name":name,"installed":executable.is_some(),
            "executable":executable.as_deref().and_then(|path| path.to_str()),"instructions":docs,
            "configured_profiles":integrated.iter().filter(|(_,driver)| driver == *name).map(|(profile,_)| profile).collect::<Vec<_>>()})
    }).collect();
    console.line(serde_json::to_string_pretty(&found)?);
    Ok(())
}

/// Install a local provider configuration from a JSON file.
#[command("configure-provider")]
async fn configure_provider(#[arg(long)] state: String, #[arg(long)] name: String, #[arg(long)] file: String, console: &mut Console) -> laravel::Result<()> {
    let state = open(&state).map_err(failure)?;
    let value: Value = State::read(&PathBuf::from(file)).map_err(failure)?;
    serde_json::from_value::<Provider>(value.clone())?;
    State::write(&state.path("providers", &name).map_err(failure)?, &value).map_err(failure)?;
    console.line("Provider configuration saved.");
    Ok(())
}

/// Enqueue an execution request.
#[command("submit")]
async fn submit(#[arg(long)] state: String, #[arg(long)] file: String, console: &mut Console) -> laravel::Result<()> {
    let state = open(&state).map_err(failure)?;
    let job: Job = State::read(&PathBuf::from(file)).map_err(failure)?;
    job.validate().map_err(failure)?;
    let provider = state.path("providers", &job.provider).map_err(failure)?;
    if !provider.is_file() { return Err(laravel::Error::msg("Provider is not configured")); }
    let id = uuid::Uuid::new_v4().to_string();
    State::write(&state.path("queue", &id).map_err(failure)?, &job).map_err(failure)?;
    console.line(id);
    Ok(())
}

/// Display queue and receipt counts.
#[command("summary")]
async fn summary(#[arg(long)] state: String, console: &mut Console) -> laravel::Result<()> {
    let state = open(&state).map_err(failure)?;
    console.line(json!({"queued":state.ids("queue").map_err(failure)?.len(),"running":state.ids("running").map_err(failure)?.len(),"results":state.ids("results").map_err(failure)?.len()}).to_string());
    Ok(())
}

/// Execute a claimed job in an isolated process.
#[command("worker")]
async fn worker(#[arg(long)] state: String, #[arg(long)] id: String) -> laravel::Result<()> {
    let state = open(&state).map_err(failure)?;
    let _guard = state.lock(&format!("worker-{id}")).map_err(failure)?;
    let result = state.path("results", &id).map_err(failure)?;
    if result.exists() { return Err(laravel::Error::msg("Job already has a terminal receipt")); }
    let job: Job = State::read(&state.path("running", &id).map_err(failure)?).map_err(failure)?;
    job.validate().map_err(failure)?;
    let provider_path = state.path("providers", &job.provider).map_err(failure)?;
    if std::env::var_os("RUNNER_PROVIDER_CONFIG").as_deref() != Some(provider_path.as_os_str()) {
        return Err(laravel::Error::msg("Worker provider scope mismatch"));
    }
    let value = crate::execution::execute(&job).await;
    State::write(&result, &value).map_err(failure)?;
    Ok(())
}

fn settle(state: &State, id: &str) -> Result<()> {
    let path = state.path("results", id)?;
    if !path.exists() {
        State::write(&path, &json!({"outcome":"unknown","error":"worker_outcome_uncertain"}))?;
    }
    let running = state.path("running", id)?;
    if running.exists() { std::fs::remove_file(running)?; }
    Ok(())
}

async fn tick(state: &State, children: &mut HashMap<String, Child>, capacity: usize, draining: bool) -> Result<()> {
    let mut done = Vec::new();
    for (id, child) in children.iter_mut() {
        if child.try_wait()?.is_some() { done.push(id.clone()); }
    }
    for id in done {
        settle(state, &id)?;
        children.remove(&id);
    }
    // A previous manager may have died mid-execution. Never replay a claimed job.
    for id in state.ids("running")? {
        if !children.contains_key(&id) {
            if let Ok(_worker) = state.lock(&format!("worker-{id}")) { settle(state, &id)?; }
        }
    }
    if draining { return Ok(()); }
    let occupied = state.ids("running")?.len();
    for id in state.ids("queue")?.into_iter().take(capacity.saturating_sub(occupied)) {
        let job: Job = match State::read(&state.path("queue",&id)?) {
            Ok(job) => job,
            Err(_) => {
                state.claim(&id)?;
                State::write(&state.path("results",&id)?, &json!({"outcome":"failed","error":"invalid_job"}))?;
                settle(state,&id)?;
                continue;
            }
        };
        state.claim(&id)?;
        if job.validate().is_err() || !state.path("providers",&job.provider)?.is_file() {
            State::write(&state.path("results",&id)?, &json!({"outcome":"failed","error":"invalid_job_or_provider"}))?;
            settle(state,&id)?;
            continue;
        }
        let child = Command::new(std::env::current_exe()?)
            .args(["worker","--state"]).arg(state.root()).args(["--id",&id])
            .env("RUNNER_PROVIDER_CONFIG",state.path("providers",&job.provider)?)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .kill_on_drop(true).spawn();
        match child {
            Ok(child) => { children.insert(id,child); }
            Err(_) => { settle(state,&id)?; }
        }
    }
    Ok(())
}

/// One native service for all independent controller aliases; the old local queue
/// remains opt-in via its existing identity/capacity, never a remote fallback.
#[command("daemon")]
async fn daemon(#[arg(long)] state: Option<String>, #[arg(long)] capacity: Option<usize>) -> laravel::Result<()> {
    run_daemon(state_path(state), capacity).await.map_err(failure)
}

async fn run_daemon(root: PathBuf, local_capacity: Option<usize>) -> Result<()> {
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    use tokio::task::JoinHandle;
    let state = State::open(&root)?;
    let _owner = state.lock("manager")?;
    let _daemon = state.lock("daemon")?;
    crate::observability::record_daemon(&state)?;
    let legacy_queue = state.root().join("identity.json").is_file() || local_capacity.is_some();
    let capacity = local_capacity.unwrap_or(4);
    ensure!((1..=256).contains(&capacity), "invalid local queue capacity");
    let store = crate::controller::Store::open(state.root())?;
    for alias in store.aliases()? {
        if store.mark_connecting(&alias).is_err() { eprintln!("[alias:{alias}] Invalid local registration or configuration."); }
    }
    let mut aliases: HashMap<String, (Arc<AtomicBool>, JoinHandle<Result<()>>)> = HashMap::new();
    let mut children = HashMap::new();
    let mut interval = tokio::time::interval(Duration::from_millis(250));
    let mut next_scan = std::time::Instant::now();
    let mut ledger_scan = None;
    let mut scratch_scan = None;
    let mut temp_scan = None;
    let mut next_temp = std::time::Instant::now();
    let mut next_scratch = std::time::Instant::now();
    let scratch_retention = Duration::from_secs(crate::resources::env_limit("RUNNER_WORKSPACE_RETENTION_SECONDS", 86400, 30*86400)?);
    let mut next_maintenance = std::time::Instant::now();
    let retention = crate::resources::env_limit("RUNNER_RECEIPT_RETENTION_SECONDS", 7 * 86400, 365 * 86400)?;
    let ledger = crate::controller_jobs::JobLedger::open(state.root())?;
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut draining = false;
    loop {
        tokio::select! {
            _ = &mut interrupt, if !draining => { draining=true; }
            _ = term.recv(), if !draining => { draining=true; }
            _ = interval.tick() => {}
        }
        if draining {
            for (stop, _) in aliases.values() { stop.store(true, Ordering::Release); }
        }
        let finished: Vec<_> = aliases.iter().filter(|(_, (_, task))| task.is_finished()).map(|(alias, _)| alias.clone()).collect();
        for alias in finished {
            if let Some((_, task)) = aliases.remove(&alias) {
                if !matches!(task.await, Ok(Ok(()))) {
                    // Never log raw controller or provider errors. Other aliases
                    // continue and the next scan can reconnect this alias.
                    eprintln!("[alias:{alias}] Controller task stopped; retry on next scan.");
                    if !draining {
                        // Do not expose the last connected snapshot for a
                        // supervisor task that has actually exited.
                        let _ = store.mark_connecting(&alias);
                    }
                }
            }
        }
        if !draining && std::time::Instant::now() >= next_scan {
            next_scan = std::time::Instant::now() + Duration::from_secs(2);
            match store.aliases() {
                Ok(configured) => {
                    for (alias, (stop, _)) in &aliases {
                        if !configured.contains(alias) { stop.store(true, Ordering::Release); }
                    }
                    for alias in configured {
                        if aliases.contains_key(&alias) { continue; }
                        let stop = Arc::new(AtomicBool::new(false));
                        let child_stop = stop.clone();
                        let child_alias = alias.clone();
                        let child_root = root.clone();
                        let task = tokio::spawn(async move {
                            let store = crate::controller::Store::open(&child_root)?;
                            let client = crate::controller::Client::new()?;
                            client.run_alias(&store, &child_alias, child_stop).await
                        });
                        aliases.insert(alias, (stop, task));
                    }
                }
                Err(_) => eprintln!("Cannot read controller registrations; keeping existing tasks."),
            }
        }
        if !draining && std::time::Instant::now() >= next_maintenance {
            next_maintenance = std::time::Instant::now() + Duration::from_secs(2);
            if ledger_scan.is_none() {
                ledger_scan = ledger.scan().ok();
            }
            if let Some(scan) = ledger_scan.as_mut() {
                let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_secs();
                for _ in 0..16 {
                    match scan.next() {
                        Some(Ok(entry)) => if ledger.compact_entry(entry, now, retention).is_err() {
                            eprintln!("Ledger maintenance deferred for an invalid or unavailable record.");
                        },
                        Some(Err(_)) => eprintln!("Ledger maintenance could not read a record."),
                        None => {
                            ledger_scan = None;
                            next_maintenance = std::time::Instant::now() + Duration::from_secs(3600);
                            break;
                        }
                    }
                }
            } else {
                next_maintenance = std::time::Instant::now() + Duration::from_secs(60);
            }
        }
        if !draining && std::time::Instant::now() >= next_scratch {
            next_scratch = std::time::Instant::now() + Duration::from_secs(2);
            if scratch_scan.is_none() { scratch_scan = std::fs::read_dir("/tmp").ok(); }
            if let Some(scan) = scratch_scan.as_mut() {
                for _ in 0..32 {
                    match scan.next() {
                        Some(Ok(entry)) => if crate::managed_jail::cleanup_scratch(entry, scratch_retention).is_err() {
                            eprintln!("Scratch maintenance deferred for an unavailable entry.");
                        },
                        Some(Err(_)) => continue,
                        None => {
                            scratch_scan = None;
                            next_scratch = std::time::Instant::now() + Duration::from_secs(300);
                            break;
                        }
                    }
                }
            } else { next_scratch = std::time::Instant::now() + Duration::from_secs(60); }
        }
        if !draining && std::time::Instant::now() >= next_temp {
            next_temp = std::time::Instant::now() + Duration::from_secs(2);
            if temp_scan.is_none() { temp_scan = crate::state::TempCleanup::new(state.root()).ok(); }
            if temp_scan.as_mut().is_none_or(|scan| scan.step(32, Duration::from_secs(86400))) {
                temp_scan = None;
                next_temp = std::time::Instant::now() + Duration::from_secs(3600);
            }
        }
        if legacy_queue {
            // An old standalone local queue is separate from remote admission.
            // It is never chosen as a fallback for a failed remote sandbox.
            if tick(&state, &mut children, capacity, draining).await.is_err() {
                eprintln!("Legacy local queue update failed; controller tasks remain independent.");
            }
        }
        if draining && aliases.is_empty() && children.is_empty() {
            println!("Runner drained.");
            return Ok(());
        }
    }
}

/// Execute one job supplied by a trusted local controller.
#[command("execute-job")]
async fn execute_job(#[arg(long)] job: String, #[arg(long)] result: String) -> laravel::Result<()> {
    let path = PathBuf::from(result);
    if path.exists() { return Err(laravel::Error::msg("Result already exists")); }
    let job: Job = State::read(&PathBuf::from(job)).map_err(failure)?;
    job.validate().map_err(failure)?;
    let value = crate::execution::execute(&job).await;
    State::write(&path, &value).map_err(failure)
}
