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

/// Initialize private state and a local execution identity.
#[command("register")]
async fn register(#[arg(long)] state: String, console: &mut Console) -> laravel::Result<()> {
    let state = open(&state).map_err(failure)?;
    let _guard = state.lock("manager").map_err(failure)?;
    let path = state.root().join("identity.json");
    if !path.exists() {
        State::write(&path, &json!({"id":uuid::Uuid::new_v4().to_string()})).map_err(failure)?;
    }
    console.line("Local identity initialized.");
    Ok(())
}

/// Enroll with one application controller. Reads the one-use enrollment token from stdin.
#[command("controller-enroll")]
async fn controller_enroll(
    #[arg(long)] state: String, #[arg(long)] alias: String, #[arg(long)] url: String,
    console: &mut Console,
) -> laravel::Result<()> {
    use std::io::{IsTerminal, Read};
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Err(laravel::Error::msg("Supply the one-time token on non-interactive stdin."));
    }
    let mut token = String::new();
    stdin.take(4099).read_to_string(&mut token).map_err(|_| laravel::Error::msg("Invalid enrollment input."))?;
    if token.len() > 4098 { return Err(laravel::Error::msg("Enrollment input is too long.")); }
    let store = crate::controller::Store::open(PathBuf::from(state).as_path()).map_err(failure)?;
    let client = crate::controller::Client::new().map_err(failure)?;
    client.enroll(&store, &alias, &url, token.trim_end_matches(['\n', '\r'])).await.map_err(failure)?;
    console.line("Controller enrolled; heartbeat and execution readiness are not yet checked.");
    Ok(())
}

/// Refresh one application controller session without printing credentials.
#[command("controller-refresh")]
async fn controller_refresh(
    #[arg(long)] state: String, #[arg(long)] alias: String, console: &mut Console,
) -> laravel::Result<()> {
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
        let store = crate::controller::Store::open(PathBuf::from(state).as_path())?;
        let client = crate::controller::Client::new()?;
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        let draining = std::sync::atomic::AtomicBool::new(false);
        let shutdown = async {
            tokio::select! { _ = term.recv() => {}, _ = interrupt.recv() => {} }
            draining.store(true, std::sync::atomic::Ordering::Release);
        };
        let mut next_heartbeat = std::time::Instant::now();
        crate::controller_guard::bounded_work_loop(shutdown,max_jobs,idle_polls,
            Duration::from_secs(interval_seconds), || {
                let heartbeat_due = max_jobs == 0 && std::time::Instant::now() >= next_heartbeat;
                if heartbeat_due { next_heartbeat = std::time::Instant::now() + Duration::from_secs(60); }
                let client = &client;
                let store = &store;
                let draining = &draining;
                async move {
                    // Registration-only heartbeat keeps the existing v1 wire
                    // contract. It never advertises unverified capacity.
                    if heartbeat_due { client.registration_heartbeat(store, alias).await?; }
                    client.run_json_job_until_drain(store, alias, policies, max_timeout_seconds, draining).await
                }
            }).await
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
    let (max_jobs, idle_polls) = if continuous { (0, 0) } else { (max_jobs.unwrap_or(8), idle_polls.unwrap_or(3)) };
    let summary=run(state,&alias,&policies,max_jobs,idle_polls,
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
    if (live_model.is_some() || driver.is_some()) && !matches!(route, Route::NativeCli) {
        return Err(laravel::Error::msg("Use --mode cli_agent for --driver or --live-model."));
    }
    let profile = profile.as_deref().unwrap_or("default");
    let root = PathBuf::from(state.as_deref().unwrap_or("/var/lib/ap-runner"));
    crate::managed_jail::doctor(profile, route, online).await
        .map_err(|error| laravel::Error::msg(error.to_string()))?;
    console.line("Runtime / Sandbox: executable; NsJail workspace read/write and host marker checks passed.");
    console.line(format!("Network policy: {}", crate::managed_network::policy_name(profile).map_err(failure)?));
    if online {
        console.line("HTTPS probe passed for the configured network route.");
    }
    if let Some(alias) = alias {
        let store = crate::controller::Store::open(&root).map_err(failure)?;
        let client = crate::controller::Client::new().map_err(failure)?;
        client.registration_heartbeat(&store, &alias).await.map_err(failure)?;
        console.line("Controller heartbeat acknowledged.");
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
        console.line("Installed / Compatible: in-jail CLI version verified.");
        if preflight.authenticated {
            console.line("Authenticated locally; official account status verified.");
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
            console.line("Pending acceptance. Add --live-model MODEL to run a billable workspace verification.");
        }
    }
    Ok(())
}

/// Discover installed command-line providers without authenticating or running them.
#[command("discover")]
async fn discover(console: &mut Console) -> laravel::Result<()> {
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
            "executable":executable.as_deref().and_then(|path| path.to_str()),"instructions":docs})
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

/// Run a bounded manager with graceful draining.
#[command("daemon")]
async fn daemon(#[arg(long)] state: String, #[arg(long)] capacity: Option<usize>) -> laravel::Result<()> {
    async fn run(state: String, capacity: usize) -> Result<()> {
        ensure!((1..=256).contains(&capacity),"invalid capacity");
        let state = open(&state)?;
        ensure!(state.root().join("identity.json").is_file(),"register first");
        let _guard = state.lock("manager")?;
        let mut children = HashMap::new();
        let mut interval = tokio::time::interval(Duration::from_millis(250));
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);
        let mut draining = false;
        loop {
            tokio::select! {
                _ = &mut interrupt, if !draining => { draining=true; }
                _ = term.recv(), if !draining => { draining=true; }
                _ = interval.tick() => { tick(&state,&mut children,capacity,draining).await?; }
            }
            if draining && children.is_empty() { return Ok(()); }
        }
    }
    run(state,capacity.unwrap_or(4)).await.map_err(failure)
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
