//! Durable identity for one Runner process attached to independent application controllers.
use crate::state::State;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value,json};
use std::fmt;
use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
use std::collections::HashSet;
use tokio::{sync::Mutex, task::JoinSet};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;
use uuid::Uuid;

pub const VERSION: u8 = 1;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// A confidential session sent by the controller. Do not log or forward it to workers.
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Session {
    pub version: u8,
    pub registration_id: String,
    pub credential_generation: u64,
    pub token_type: String,
    pub access_token: String,
    pub refresh_token: String,
    pub access_expires_at: u64,
    pub refresh_expires_at: u64,
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

fn valid_secret(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b))
}

impl Session {
    pub fn validate(&self) -> Result<()> {
        ensure!(self.version == VERSION, "unsupported controller version");
        State::validate_id(&self.registration_id)?;
        ensure!(
            (1..=MAX_SAFE_INTEGER).contains(&self.credential_generation),
            "invalid credential generation"
        );
        ensure!(
            self.token_type == "Bearer"
                && valid_secret(&self.access_token)
                && valid_secret(&self.refresh_token),
            "invalid bearer session"
        );
        ensure!(
            (1..=MAX_SAFE_INTEGER).contains(&self.access_expires_at)
                && (self.access_expires_at..=MAX_SAFE_INTEGER).contains(&self.refresh_expires_at),
            "invalid credential expiry"
        );
        Ok(())
    }
}

/// Sensitive body of a rotation request. Retransmit the same request after an uncertain response.
#[derive(Serialize)]
pub struct Refresh {
    pub version: u8,
    pub registration_id: String,
    pub request_id: String,
    pub refresh_token: String,
    #[serde(skip)]
    pub controller_url: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    controller_url: String,
    registration_id: String,
    credential_generation: u64,
    refresh_token: String,
    refresh_expires_at: u64,
    pending: Option<String>,
    #[serde(default = "legacy_alias_config")]
    config: AliasConfig,
    #[serde(default)]
    incarnation: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct OwnedPolicy {
    pub profile: String,
    pub driver: String,
    pub model: String,
}
impl OwnedPolicy {
    fn borrow(&self) -> crate::controller_probe::ProbePolicy<'_> {
        crate::controller_probe::ProbePolicy { profile: &self.profile, driver: &self.driver, model: &self.model }
    }
}
/// Operator-owned policy; not part of the wire registration contract.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct AliasConfig {
    pub capacity: usize,
    pub profiles: Vec<OwnedPolicy>,
    #[serde(default)]
    pub inherit_shared: bool,
    pub interval_seconds: u64,
    pub max_timeout_seconds: u64,
}
impl Default for AliasConfig {
    fn default() -> Self {
        Self { capacity: 4, profiles: Vec::new(), inherit_shared: true, interval_seconds: 15, max_timeout_seconds: crate::execution::MAX_JOB_SECONDS }
    }
}
fn legacy_alias_config() -> AliasConfig { AliasConfig { capacity: 1, inherit_shared: false, ..Default::default() } }
impl AliasConfig {
    pub fn validate(&self) -> Result<()> {
        ensure!((1..=256).contains(&self.capacity) && (1..=120).contains(&self.interval_seconds)
            && (1..=crate::execution::MAX_JOB_SECONDS).contains(&self.max_timeout_seconds)
            && self.profiles.len() <= 64, "invalid controller alias configuration");
        for p in &self.profiles {
            State::validate_id(&p.profile)?;
            ensure!(!p.driver.trim().is_empty() && p.driver.len() <= 128
                && !p.driver.chars().any(char::is_control)
                && !p.model.trim().is_empty() && p.model.len() <= 256 && !p.model.chars().any(char::is_control), "invalid profile policy");
        }
        Ok(())
    }
}
/// Fixed local diagnostic metadata. Never persist remote bodies, URLs, or
/// credentials in the operator status snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionFailure {
    stage: ConnectionStage,
    reason: ConnectionReason,
    http_status: Option<u16>,
}
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ConnectionStage { Session, Heartbeat }
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ConnectionReason {
    TransportUnavailable, HttpRejected, InvalidResponse, Interrupted,
    LocalOrProtocolError, CredentialExpired,
}
impl ConnectionFailure {
    fn from_error(stage: ConnectionStage, error: &anyhow::Error) -> Self {
        let (reason, http_status) = match error.downcast_ref::<ControllerError>() {
            Some(ControllerError::Unavailable) => (ConnectionReason::TransportUnavailable, None),
            Some(ControllerError::Rejected(code)) => (ConnectionReason::HttpRejected, Some(*code)),
            Some(ControllerError::InvalidResponse) => (ConnectionReason::InvalidResponse, None),
            Some(ControllerError::Interrupted) => (ConnectionReason::Interrupted, None),
            _ => (ConnectionReason::LocalOrProtocolError, None),
        };
        Self { stage, reason, http_status }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AliasInfo {
    pub alias: String,
    pub controller_url: String,
    pub registration_id: String,
    pub credential_generation: u64,
    pub refresh_expires_at: u64,
    pub config: AliasConfig,
    pub status: String,
    pub active: usize,
    pub executing: usize,
    pub advertised_capacity: Option<usize>,
    pub effective_capacity: usize,
    #[serde(default)]
    pub last_heartbeat_at: Option<u64>,
    #[serde(default)]
    pub active_artifact_transfers: usize,
    #[serde(default)]
    pub connection_failure: Option<ConnectionFailure>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct AliasStatus {
    registration_id: String,
    #[serde(default)]
    incarnation: Option<String>,
    status: String,
    active: usize,
    #[serde(default)]
    executing: usize,
    advertised_capacity: Option<usize>,
    #[serde(default)]
    effective_capacity: usize,
    #[serde(default)]
    last_heartbeat_at: Option<u64>,
    #[serde(default)]
    active_artifact_transfers: usize,
    #[serde(default)]
    connection_failure: Option<ConnectionFailure>,
    observed_at: u64,
}

type AliasSession = Mutex<Option<Session>>;
struct ActiveJob<'a>(Option<&'a AtomicUsize>);
impl<'a> ActiveJob<'a> {
    fn new(count: Option<&'a AtomicUsize>) -> Self {
        if let Some(count) = count { count.fetch_add(1, Ordering::AcqRel); }
        Self(count)
    }
}
impl Drop for ActiveJob<'_> {
    fn drop(&mut self) {
        if let Some(count) = self.0 { count.fetch_sub(1, Ordering::AcqRel); }
    }
}
fn alias_key(alias: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, alias.as_bytes()).as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
fn unix_now() -> Result<u64> { Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()) }
async fn acquire(state: &State, name: &str) -> Result<crate::state::StateLock> {
    loop {
        match state.lock(name) {
            Ok(lock) => return Ok(lock),
            Err(error) if error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::WouldBlock) =>
                tokio::time::sleep(Duration::from_millis(100)).await,
            Err(error) => return Err(error),
        }
    }
}

pub struct Store {
    state: State,
}

/// Only these fixed, non-user-controlled reasons may be shown by the CLI.
#[derive(Debug)]
pub(crate) enum ControllerError {
    InvalidUrl,
    InsecureUrl,
    Unavailable,
    Rejected(u16),
    InvalidResponse,
    Interrupted,
}

impl fmt::Display for ControllerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl => f.write_str("Controller URL must be a credential-free base ending /runner/v1/ (no query or fragment)."),
            Self::InsecureUrl => f.write_str("Controller requires HTTPS; HTTP is allowed only for localhost, 127.0.0.1 or [::1]."),
            Self::Unavailable => f.write_str("Controller response unavailable; check the address, service and TLS certificate."),
            Self::Rejected(status) => write!(f, "Controller rejected request (HTTP {status}); check registration and server configuration."),
            Self::InvalidResponse => f.write_str("Invalid controller response; check the controller protocol version."),
            Self::Interrupted => f.write_str("Controller response interrupted; check the connection."),
        }
    }
}

impl std::error::Error for ControllerError {}

pub(crate) fn validate_transport_url(url: &Url) -> Result<()> {
    let loopback = match url.host() {
        Some(url::Host::Domain(host)) => host == "localhost",
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip == std::net::Ipv6Addr::LOCALHOST,
        None => false,
    };
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback)) {
        return Err(ControllerError::InsecureUrl.into());
    }
    if url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(ControllerError::InvalidUrl.into());
    }
    Ok(())
}

fn controller_url(value: &str) -> Result<Url> {
    let url = Url::parse(value).map_err(|_| ControllerError::InvalidUrl)?;
    validate_transport_url(&url)?;
    if !url.path().ends_with("/runner/v1/") {
        return Err(ControllerError::InvalidUrl.into());
    }
    Ok(url)
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        Ok(Self {
            state: State::open(root)?,
        })
    }

    fn key(alias: &str) -> Result<String> {
        State::validate_id(alias)?;
        ensure!(alias.len() <= 64, "binding alias too long");
        Ok(format!("binding-{alias}"))
    }

    fn binding_path(&self, alias: &str) -> Result<PathBuf> {
        Ok(self.state.root().join(format!("{}.json", Self::key(alias)?)))
    }
    fn binding(&self, alias: &str) -> Result<Binding> {
        let binding: Binding = State::read(&self.binding_path(alias)?)?;
        binding.config.validate()?;
        if let Some(incarnation) = &binding.incarnation { Uuid::parse_str(incarnation).context("invalid binding incarnation")?; }
        controller_url(&binding.controller_url)?;
        Ok(binding)
    }

    pub fn aliases(&self) -> Result<Vec<String>> {
        let mut aliases = Vec::new();
        for entry in fs::read_dir(self.state.root())? {
            let entry = entry?;
            if !entry.file_type()?.is_file() { continue; }
            let name = entry.file_name();
            if let Some(alias) = name.to_str().and_then(|s| s.strip_prefix("binding-")).and_then(|s| s.strip_suffix(".json")) {
                if Self::key(alias).is_ok() { aliases.push(alias.to_owned()); }
            }
        }
        aliases.sort();
        Ok(aliases)
    }
    pub fn alias_config(&self, alias: &str) -> Result<AliasConfig> { Ok(self.binding(alias)?.config) }
    pub fn shared_profiles(&self) -> Result<Vec<OwnedPolicy>> {
        let file = self.state.root().join("controller-profiles.json");
        if !file.try_exists()? { return Ok(Vec::new()); }
        let profiles: Vec<OwnedPolicy> = State::read(&file)?;
        AliasConfig { profiles: profiles.clone(), ..Default::default() }.validate()?;
        Ok(profiles)
    }
    pub fn configure_shared_profiles(&self, profiles: Vec<OwnedPolicy>) -> Result<()> {
        AliasConfig { profiles: profiles.clone(), ..Default::default() }.validate()?;
        let _guard = self.state.lock("controller-shared-policy")?;
        State::write(&self.state.root().join("controller-profiles.json"), &profiles)
    }
    pub fn resolved_profiles(&self, config: &AliasConfig) -> Result<Vec<OwnedPolicy>> {
        if config.inherit_shared && config.profiles.is_empty() { self.shared_profiles() }
        else { Ok(config.profiles.clone()) }
    }

    /// Resolve the current durable job namespace without disclosing credentials.
    pub fn job_scope(&self, alias: &str) -> Result<crate::controller_jobs::ControllerScope> {
        let binding = self.binding(alias)?;
        crate::controller_jobs::ControllerScope::with_incarnation(alias, &binding.registration_id, binding.incarnation.as_deref())
    }
    pub fn configure_alias(&self, alias: &str, config: AliasConfig) -> Result<()> {
        config.validate()?;
        let (_guard, path) = self.locked(alias)?;
        let mut binding = self.binding(alias)?;
        binding.config = config;
        State::write(&path, &binding)
    }
    fn status_path(&self, alias: &str) -> Result<PathBuf> {
        Self::key(alias)?;
        Ok(self.state.root().join(format!("controller-status-{alias}.json")))
    }
    #[allow(clippy::too_many_arguments)]
    fn status(&self, alias: &str, registration_id: &str, incarnation: Option<&str>, status: &str, active: usize, executing: usize, advertised_capacity: Option<usize>, effective_capacity: usize, last_heartbeat_at:Option<u64>, active_artifact_transfers:usize, connection_failure: Option<&ConnectionFailure>) -> Result<()> {
        let path=self.status_path(alias)?;
        let current=AliasStatus { registration_id: registration_id.into(), incarnation: incarnation.map(str::to_owned),
            status: status.into(), active, executing, advertised_capacity, effective_capacity,last_heartbeat_at,
            active_artifact_transfers, connection_failure: connection_failure.cloned(), observed_at: unix_now()? };
        // Refresh unchanged liveness every five seconds, instead of fsyncing
        // the same status four times a second per alias.
        if let Ok(mut previous)=State::read::<AliasStatus>(&path) {
            if current.observed_at.saturating_sub(previous.observed_at)<5 {
                previous.observed_at=current.observed_at;
                if previous==current {return Ok(());}
            }
        }
        State::write(&path,&current)
    }
    /// Replace the ephemeral observation when a supervisor starts; durable
    /// job receipts and credentials are not modified.
    pub(crate) fn mark_connecting(&self, alias: &str) -> Result<()> {
        let binding = self.binding(alias)?;
        self.status(alias, &binding.registration_id, binding.incarnation.as_deref(), "connecting", 0, 0, None, 0, None, 0, None)
    }
    pub fn alias_info(&self, alias: &str) -> Result<AliasInfo> {
        let binding = self.binding(alias)?;
        let live = State::read::<AliasStatus>(&self.status_path(alias)?).ok()
            .filter(|s| s.registration_id == binding.registration_id && s.incarnation == binding.incarnation && unix_now().is_ok_and(|now| now.saturating_sub(s.observed_at) < 180));
        Ok(AliasInfo { alias: alias.into(), controller_url: binding.controller_url, registration_id: binding.registration_id,
            credential_generation: binding.credential_generation, refresh_expires_at: binding.refresh_expires_at,
            config: binding.config, status: live.as_ref().map(|s| s.status.clone()).unwrap_or_else(|| "not_running".into()),
            active: live.as_ref().map(|s| s.active).unwrap_or(0),
            executing: live.as_ref().map(|s| s.executing).unwrap_or(0),
            advertised_capacity: live.as_ref().and_then(|s| s.advertised_capacity), effective_capacity: live.as_ref().map_or(0, |s| s.effective_capacity),
            last_heartbeat_at:live.as_ref().and_then(|s|s.last_heartbeat_at),active_artifact_transfers:live.as_ref().map_or(0,|s|s.active_artifact_transfers),
            connection_failure:live.and_then(|s|s.connection_failure) })
    }

    pub(crate) fn pending_status(&self,alias:&str)->Result<Value> {
        use crate::controller_probe::ProbeOutbox;
        let binding=self.binding(alias)?;
        let scope=crate::controller_jobs::ControllerScope::with_incarnation(alias,&binding.registration_id,binding.incarnation.as_deref())?;
        let ledger=crate::controller_jobs::JobLedger::open(self.state.root())?;
        let slots=ProbeOutbox::pending_slots(self.state.root(),alias,&binding.registration_id,binding.incarnation.as_deref())?;
        let mut receipts=0usize;
        let mut claims=0usize;
        let mut artifact_claims=0usize;
        for slot in slots {
            let box_=ProbeOutbox::for_slot(self.state.root(),alias,&binding.registration_id,binding.incarnation.as_deref(),slot)?;
            let Some(ticket)=box_.load(alias,&binding.registration_id)? else {continue;};
            let key=ticket.offer["job_key"].as_str().context("missing pending job key")?;
            if ledger.get(&scope,key)?.is_some_and(|r|r.receipt().is_some()||r.is_compacted()) {receipts+=1;}
            else {
                claims+=1;
                let request=crate::controller_jobs::parse_unique(ticket.offer["request_json"].as_str().context("missing pending request")?)?;
                if request.get("input_artifacts").is_some() || request["output"]["kind"]=="artifacts" {artifact_claims+=1;}
            }
        }
        Ok(json!({"pending_receipts":receipts,"unsettled_claims":claims,"unresolved_artifact_attempts":artifact_claims}))
    }

    fn locked(&self, alias: &str) -> Result<(crate::state::StateLock, PathBuf)> {
        let key = Self::key(alias)?;
        let lock = self.state.lock(&key)?;
        Ok((lock, self.state.root().join(format!("{key}.json"))))
    }

    /// Install an initial, controller-issued session. Never replace an alias implicitly.
    pub fn enroll(&self, alias: &str, base: &str, session: &Session) -> Result<()> {
        Self::key(alias)?;
        let _admit = self.state.lock(&format!("controller-admit-{alias}"))?;
        let _running = self.state.lock(&format!("controller-run-{alias}"))?;
        let _rotation = self.state.lock(&format!("session-refresh-{alias}"))?;
        let (_guard, path) = self.locked(alias)?;
        let base = controller_url(base)?;
        ensure!(!path.try_exists()?, "controller alias already enrolled");
        Self::save_enrollment(&path, base, session, AliasConfig::default(), Some(Uuid::new_v4().to_string()))
    }

    fn save_enrollment(path: &Path, base: Url, session: &Session, config: AliasConfig, incarnation: Option<String>) -> Result<()> {
        config.validate()?;
        session.validate()?;
        State::write(
            path,
            &Binding {
                controller_url: base.into(),
                registration_id: session.registration_id.clone(),
                credential_generation: session.credential_generation,
                refresh_token: session.refresh_token.clone(),
                refresh_expires_at: session.refresh_expires_at,
                pending: None,
                config,
                incarnation,
            },
        )
    }

    /// Durably allocate a rotation request identity before the caller uses the network.
    pub fn begin_refresh(&self, alias: &str) -> Result<Refresh> {
        let (_guard, path) = self.locked(alias)?;
        let mut binding: Binding = State::read(&path)?;
        controller_url(&binding.controller_url)?;
        if binding.pending.is_none() {
            binding.pending = Some(Uuid::new_v4().to_string());
            State::write(&path, &binding)?;
        }
        let request_id = binding
            .pending
            .ok_or_else(|| anyhow::anyhow!("missing refresh identity"))?;
        Ok(Refresh {
            version: VERSION,
            registration_id: binding.registration_id,
            refresh_token: binding.refresh_token,
            request_id,
            controller_url: binding.controller_url,
        })
    }

    /// Commit a response before the caller publishes its access token to the daemon.
    pub fn finish_refresh(&self, alias: &str, request: &Refresh, response: &Session) -> Result<()> {
        let (_guard, path) = self.locked(alias)?;
        let mut binding: Binding = State::read(&path)?;
        response.validate()?;
        ensure!(
            binding.pending.as_deref() == Some(request.request_id.as_str())
                && binding.controller_url == request.controller_url
                && binding.registration_id == request.registration_id
                && binding.registration_id == response.registration_id
                && response.credential_generation >= binding.credential_generation
                && response.refresh_token != binding.refresh_token,
            "stale or mismatched controller session"
        );
        binding.credential_generation = response.credential_generation;
        binding.refresh_token.clone_from(&response.refresh_token);
        binding.refresh_expires_at = response.refresh_expires_at;
        binding.pending = None;
        State::write(&path, &binding)
    }

    /// Forget local state only. The caller must handle controller-side revocation independently.
    pub fn forget(&self, alias: &str) -> Result<()> {
        Self::key(alias)?;
        let _admit = self.state.lock(&format!("controller-admit-{alias}"))?;
        let _running = self.state.lock(&format!("controller-run-{alias}"))?;
        let _rotation = self.state.lock(&format!("session-refresh-{alias}"))?;
        self.forget_binding(alias)
    }

    pub async fn forget_drained(&self, alias: &str) -> Result<()> {
        Self::key(alias)?;
        let _admit = acquire(&self.state, &format!("controller-admit-{alias}")).await?;
        let _running = acquire(&self.state, &format!("controller-run-{alias}")).await?;
        let _rotation = acquire(&self.state, &format!("session-refresh-{alias}")).await?;
        self.forget_binding(alias)
    }
    fn forget_binding(&self, alias: &str) -> Result<()> {
        let (_guard, path) = self.locked(alias)?;
        fs::remove_file(&path)?;
        File::open(self.state.root())?.sync_all()?;
        Ok(())
    }
}

/// Registration-only heartbeat used before a controller's work loop is enabled.
#[derive(Serialize)]
pub struct Heartbeat {
    version: u8,
    registration_id: String,
    runner_version: String,
    capacity: u16,
    active: u16,
    providers: Vec<String>,
}

impl Heartbeat {
    pub fn registration_only(registration_id: &str, runner_version: &str) -> Result<Self> {
        State::validate_id(registration_id)?;
        ensure!(
            !runner_version.is_empty()
                && runner_version.len() <= 64
                && runner_version
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b)),
            "invalid Runner version"
        );
        Ok(Self {
            version: VERSION,
            registration_id: registration_id.into(),
            runner_version: runner_version.into(),
            capacity: 0,
            active: 0,
            providers: Vec::new(),
        })
    }
    pub fn runtime(registration_id: &str, runner_version: &str, capacity: usize, active: usize) -> Result<Self> {
        ensure!(capacity <= 256 && active <= 256, "invalid heartbeat runtime counts");
        let mut heartbeat = Self::registration_only(registration_id, runner_version)?;
        heartbeat.capacity = capacity as u16;
        heartbeat.active = active as u16;
        Ok(heartbeat)
    }

}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatAck {
    version: u8,
    registration_id: String,
    pub poll_after_seconds: u16,
    #[serde(default)]
    pub scoped_poll: bool,
}

impl HeartbeatAck {
    pub fn validate(&self, registration_id: &str) -> Result<()> {
        ensure!(
            self.version == VERSION
                && self.registration_id == registration_id
                && (1..=300).contains(&self.poll_after_seconds),
            "invalid controller heartbeat acknowledgement"
        );
        Ok(())
    }
}

/// Direct outbound HTTPS or development loopback HTTP; never forward credentials through redirects or proxies.
#[derive(Clone)]
pub struct Client(reqwest::Client, #[cfg(test)] Option<Arc<daemon_tests::FixtureProvider>>);

impl Client {
    pub fn new() -> Result<Self> {
        if rustls::crypto::CryptoProvider::get_default().is_none() {
            // Match the existing Laravel AI TLS backend.
            #[allow(deprecated)]
            let _ = rustls::crypto::ring::default_provider().install_default();
        }
        Ok(Self(
            reqwest::Client::builder()
                // Pin localhost to loopback instead of trusting host DNS resolution.
                .resolve_to_addrs("localhost", &[
                    std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0)),
                    std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, 0)),
                ])
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .build()
                .map_err(|_| anyhow::anyhow!("controller TLS setup failed"))?,
            #[cfg(test)] None,
        ))
    }

    fn admissible_profiles(&self, store: &Store, config: &AliasConfig) -> Result<Vec<OwnedPolicy>> {
        let profiles = store.resolved_profiles(config)?;
        #[cfg(test)]
        if self.1.is_some() { return Ok(profiles); }
        let mut ready = Vec::new();
        for p in profiles {
            if !crate::cli_inference::profile_configured(&store.state, &p.profile, &p.driver) { continue; }
            if matches!(p.driver.as_str(), "claude" | "agy")
                && crate::managed_network::policy_name(&p.profile).is_ok_and(|mode| mode == "public_internet") {
                // Direct providers requiring a local boundary acceptance are
                // eligible only for the tested models, even when operator
                // policy delegates model choice to the controller.
                for model in crate::cli_inference::verified_models(&store.state, &p.profile, &p.driver) {
                    if p.model == "*" || p.model == model {
                        let policy = OwnedPolicy { profile:p.profile.clone(), driver:p.driver.clone(), model };
                        if !ready.contains(&policy) && ready.len() < 64 { ready.push(policy); }
                    }
                }
            } else if !ready.contains(&p) && ready.len() < 64 { ready.push(p); }
        }
        Ok(ready)
    }

    /// Enroll without keeping the one-use token on disk.
    pub async fn enroll(
        &self,
        store: &Store,
        alias: &str,
        base: &str,
        token: &str,
    ) -> Result<Session> {
        self.enroll_configured(store, alias, base, token, AliasConfig::default(), false).await
    }

    /// Do not stop other aliases. Admission fence blocks new claims while
    /// already admitted work completes. Commit only after a valid enrollment.
    pub async fn enroll_configured(&self, store: &Store, alias: &str, base: &str, token: &str,
        config: AliasConfig, replace: bool) -> Result<Session> {
        Store::key(alias)?;
        config.validate()?;
        let url = controller_url(base)?;
        ensure!(valid_secret(token), "invalid enrollment token");
        let _admit = acquire(&store.state, &format!("controller-admit-{alias}")).await?;
        let _running = acquire(&store.state, &format!("controller-run-{alias}")).await?;
        let _rotation = acquire(&store.state, &format!("session-refresh-{alias}")).await?;
        let (_guard, path) = store.locked(alias)?;
        ensure!(replace == path.try_exists()?, "controller alias changed; check registration before retry");
        let session: Session = self.post(url.join("enroll")?, &serde_json::json!({
            "version": VERSION, "enrollment_token": token,
        }), None).await?;
        Self::verify_session(&session)?;
        if replace {
            let previous = store.binding(alias)?;
            // A controller may retain the public Runner ID while revoking its
            // entire credential family. Only an increased fencing epoch and a
            // new refresh secret can replace that same binding. A fresh local
            // incarnation isolates all old outbox/workspace state.
            ensure!(previous.registration_id != session.registration_id || controller_url(&previous.controller_url)? != url
                || (session.credential_generation > previous.credential_generation && session.refresh_token != previous.refresh_token),
                "replacement must have an independent registration identity or newer revocation epoch");
        }
        Store::save_enrollment(&path, url, &session, config, Some(Uuid::new_v4().to_string()))?;
        Ok(session)
    }

    /// On transport failure, the next invocation sends the same pending request identity.
    pub async fn refresh(&self, store: &Store, alias: &str) -> Result<Session> {
        Store::key(alias)?;
        let _rotation = acquire(&store.state, &format!("session-refresh-{alias}")).await?;
        ensure!(store.binding(alias)?.refresh_expires_at > unix_now()?, "registration refresh credential expired");
        let request = store.begin_refresh(alias)?;
        let url = controller_url(&request.controller_url)?.join("session")?;
        let session: Session = self.post(url, &request, None).await?;
        Self::verify_session(&session)?;
        store.finish_refresh(alias, &request, &session)?;
        Ok(session)
    }

    async fn alias_session(&self, store: &Store, alias: &str, cache: &AliasSession, expected_registration: Option<&str>, expected_base: Option<&Url>) -> Result<Session> {
        let mut cache = cache.lock().await;
        let binding = store.binding(alias)?;
        ensure!(expected_registration.is_none_or(|id| id == binding.registration_id)
            && expected_base.is_none_or(|base| controller_url(&binding.controller_url).is_ok_and(|current| current == *base)),
            "controller binding changed during execution");
        if let Some(session) = cache.as_ref() {
            if session.registration_id == binding.registration_id
                && session.credential_generation == binding.credential_generation
                && session.refresh_token == binding.refresh_token
                && session.access_expires_at > unix_now()?.saturating_add(30) {
                return Ok(session.clone());
            }
        }
        let session = self.refresh(store, alias).await?;
        ensure!(expected_registration.is_none_or(|id| id == session.registration_id)
            && expected_base.is_none_or(|base| store.binding(alias).is_ok_and(|binding| controller_url(&binding.controller_url).is_ok_and(|current| current == *base))),
            "controller binding changed during execution");
        *cache = Some(session.clone());
        Ok(session)
    }

    /// Send a zero-capacity heartbeat; never claims discovery or execution readiness.
    pub async fn registration_heartbeat(&self, store: &Store, alias: &str) -> Result<HeartbeatAck> {
        Store::key(alias)?;
        let _admit = store.state.lock_shared(&format!("controller-admit-{alias}"))?;
        let _running = store.state.lock_shared(&format!("controller-run-{alias}"))?;
        drop(_admit);
        let session = self.refresh(store, alias).await?;
        let (_guard, path) = store.locked(alias)?;
        let binding: Binding = State::read(&path)?;
        ensure!(
            binding.registration_id == session.registration_id
                && binding.credential_generation == session.credential_generation
                && binding.refresh_token == session.refresh_token,
            "controller binding changed before heartbeat"
        );
        let endpoint = controller_url(&binding.controller_url)?.join("heartbeat")?;
        let body =
            Heartbeat::registration_only(&session.registration_id, env!("CARGO_PKG_VERSION"))?;
        let ack: HeartbeatAck = self
            .post(endpoint, &body, Some(&session.access_token))
            .await?;
        ack.validate(&session.registration_id)?;
        Ok(ack)
    }

    /// One independently supervised controller. Slot workers share only the
    /// authenticated session, never another alias's capacity or credentials.
    pub async fn run_alias(&self, store: &Store, alias: &str, shutdown: Arc<AtomicBool>) -> Result<()> {
        Store::key(alias)?;
        let _service = store.state.lock(&format!("alias-service-{alias}"))?;
        let cache = Arc::new(AliasSession::new(None));
        let active = Arc::new(AtomicUsize::new(0));
        let executing = Arc::new(AtomicUsize::new(0));
        let transferring = Arc::new(AtomicUsize::new(0));
        let mut last_heartbeat=None;
        let mut jobs: JoinSet<(usize, Result<bool>)> = JoinSet::new();
        let mut occupied = HashSet::new();
        let mut next_admit = std::time::Instant::now();
        let mut poll_round = 0usize;
        let mut next_heartbeat = std::time::Instant::now();
        let mut advertised = None;
        let mut legacy = false;
        let mut scoped = false;
        let mut identity = String::new();
        let mut blocked = false;
        let mut auth_rejected = false;
        let mut connection_failure = None;
        let mut recovery_blocked = false;
        let mut status = "connecting";
        let mut delay = 1u64;
        let mut last_config: Option<(AliasConfig, Vec<OwnedPolicy>)> = None;
        let mut last_pressure = None;
        let mut status_write_failed = false;
        let mut publish_status = |result: Result<()>| {
            let failed = result.is_err();
            if failed && !status_write_failed {
                eprintln!("[alias:{alias}] Cannot publish local status observation; inspect state storage. Active execution retained.");
            }
            status_write_failed = failed;
        };
        loop {
            while let Some(result) = jobs.try_join_next() {
                match result {
                    Ok((slot, result)) => {
                        occupied.remove(&slot);
                        // A heartbeat may have reported the last slot busy.
                        // Refresh on settlement, never on an empty poll.
                        if matches!(result, Ok(true)) && scoped {
                            next_heartbeat = std::time::Instant::now();
                            next_admit = next_heartbeat;
                        }
                        if let Err(error) = result {
                            if let Some(reason) = error.downcast_ref::<ControllerError>() {
                                if matches!(reason, ControllerError::Rejected(401 | 403)) {
                                    // An access token may be rejected after rotation. Refresh once
                                    // at the next heartbeat; a rejected refresh is terminal.
                                    *cache.lock().await = None;
                                    next_heartbeat = std::time::Instant::now();
                                }
                            }
                            eprintln!("[alias:{alias}] job operation deferred; durable settlement retained");
                        }
                    }
                    Err(_) => {
                        // Abort only this alias service on unexpected worker panic;
                        // its durable records remain available after restart.
                        shutdown.store(true, Ordering::Release);
                        eprintln!("[alias:{alias}] worker interrupted; draining alias");
                    }
                }
            }
            let binding = match store.binding(alias) {
                Ok(binding) => binding,
                Err(error) => {
                    if jobs.is_empty() {
                        if !store.binding_path(alias)?.try_exists()? || shutdown.load(Ordering::Acquire) { return Ok(()); }
                        return Err(error);
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    continue;
                }
            };
            let generation_identity = format!("{}:{}", binding.registration_id, binding.incarnation.as_deref().unwrap_or(""));
            if identity != generation_identity {
                identity = generation_identity;
                *cache.lock().await = None;
                blocked = false;
                auth_rejected = false;
                connection_failure = None;
                recovery_blocked = false;
                legacy = false;
                scoped = false;
                advertised = None;
                last_heartbeat=None;
                delay = 1;
                status = "connecting";
                next_heartbeat = std::time::Instant::now();
                next_admit = std::time::Instant::now();
            }
            let config = binding.config;
            // A malformed/unreadable shared policy stops new admission, not
            // already-running work or durable settlement.
            let profiles = self.admissible_profiles(store, &config).unwrap_or_default();
            let policies = profiles.iter().map(OwnedPolicy::borrow).collect::<Vec<_>>();
            let ready = crate::resources::admission_ready(store.state.root());
            if last_pressure != Some(ready) {
                next_heartbeat = std::time::Instant::now();
                next_admit = std::time::Instant::now();
                last_pressure = Some(ready);
            }
            let effective_capacity = if ready && !recovery_blocked {
                crate::cli_inference::execution_capacity(&store.state, &policies, config.capacity, scoped).min(if legacy { 1 } else { config.capacity })
            } else { active.load(Ordering::Acquire) };
            if shutdown.load(Ordering::Acquire) {
                publish_status(store.status(alias, &binding.registration_id, binding.incarnation.as_deref(), "draining", active.load(Ordering::Acquire), executing.load(Ordering::Acquire), advertised, effective_capacity,last_heartbeat,transferring.load(Ordering::Acquire),connection_failure.as_ref()));
                if jobs.is_empty() {
                    publish_status(store.status(alias, &binding.registration_id, binding.incarnation.as_deref(), "stopped", 0, 0, None, 0,last_heartbeat,0,connection_failure.as_ref()));
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            // An exclusive admission lock is held by an operator changing
            // registration. Do not initiate another heartbeat or claim.
            let admitted = store.state.lock_shared(&format!("controller-admit-{alias}"));
            if admitted.is_err() {
                publish_status(store.status(alias, &binding.registration_id, binding.incarnation.as_deref(), "draining", active.load(Ordering::Acquire), executing.load(Ordering::Acquire), advertised, effective_capacity,last_heartbeat,transferring.load(Ordering::Acquire),connection_failure.as_ref()));
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let running = store.state.lock_shared(&format!("controller-run-{alias}"))?;
            // Do not let operator replacement race the heartbeat itself.
            drop(admitted);
            let current = store.binding(alias)?;
            if current.registration_id != binding.registration_id || current.incarnation != binding.incarnation
                || current.controller_url != binding.controller_url || current.config != config {
                drop(running);
                continue;
            }
            if last_config.as_ref() != Some(&(config.clone(), profiles.clone())) {
                next_heartbeat = std::time::Instant::now();
                next_admit = std::time::Instant::now();
                last_config = Some((config.clone(), profiles.clone()));
            }
            if !blocked && std::time::Instant::now() >= next_heartbeat {
                if binding.refresh_expires_at <= unix_now()? {
                    blocked = true;
                    status = "credential_expired";
                    connection_failure = Some(ConnectionFailure { stage: ConnectionStage::Session,
                        reason: ConnectionReason::CredentialExpired, http_status: None });
                    advertised = None;
                } else {
                    let base = controller_url(&binding.controller_url)?;
                    let session = self.alias_session(store, alias, &cache, Some(&binding.registration_id), Some(&base)).await;
                    match session {
                        Ok(session) => {
                            let endpoint = controller_url(&binding.controller_url)?.join("heartbeat")?;
                            let count = active.load(Ordering::Acquire);
                            let ceiling = crate::cli_inference::execution_capacity(&store.state, &policies, config.capacity, scoped);
                            let capacity = if ready && !recovery_blocked {
                                crate::cli_inference::available_capacity(&store.state, &policies, ceiling, count, scoped)
                            } else { count };
                            let body = if legacy { Heartbeat::registration_only(&session.registration_id, env!("CARGO_PKG_VERSION"))? }
                                else { Heartbeat::runtime(&session.registration_id, env!("CARGO_PKG_VERSION"), capacity, count)? };
                            let result: Result<HeartbeatAck> = self.post(endpoint.clone(), &body, Some(&session.access_token)).await;
                            let result = match result {
                                Err(error) if !legacy && (capacity > 0 || count > 0) &&
                                    matches!(error.downcast_ref::<ControllerError>(), Some(ControllerError::Rejected(400 | 422))) => {
                                    // A registration-only v1 controller can decline capacity
                                    // advertisement. Preserve the known v1 zero heartbeat.
                                    legacy = true;
                                    let zero = Heartbeat::registration_only(&session.registration_id, env!("CARGO_PKG_VERSION"))?;
                                    self.post(endpoint, &zero, Some(&session.access_token)).await
                                }
                                other => other,
                            }.and_then(|ack| { ack.validate(&session.registration_id)?; Ok(ack) });
                            match result {
                                Ok(ack) => {
                                    last_heartbeat=Some(unix_now()?);
                                    advertised = (!legacy).then_some(capacity);
                                    connection_failure = None;
                                    status = if recovery_blocked { "recovery_unavailable" } else if !ready { "resource_unavailable" } else if profiles.is_empty() { if store.resolved_profiles(&config).is_ok_and(|p| p.is_empty()) { "needs_configuration" } else { "provider_unavailable" } } else if legacy { "connected_legacy" } else { "connected" };
                                    // A previously legacy controller can opt in after
                                    // an upgrade without restarting or re-registering.
                                    if legacy && ack.scoped_poll { legacy = false; }
                                    let next_scoped = ack.scoped_poll;
                                    next_heartbeat = std::time::Instant::now() + Duration::from_secs(if scoped != next_scoped { 0 } else { u64::from(ack.poll_after_seconds).clamp(5, 60) });
                                    scoped = next_scoped;
                                    delay = 1;
                                    auth_rejected = false;
                                }
                                Err(error) => {
                                    connection_failure = Some(ConnectionFailure::from_error(ConnectionStage::Heartbeat, &error));
                                    if matches!(error.downcast_ref::<ControllerError>(), Some(ControllerError::Rejected(401 | 403))) {
                                        *cache.lock().await = None;
                                        // One rejection triggers refresh. A second rejection
                                        // after a fresh session is not a transient network error.
                                        if auth_rejected {
                                            blocked = true;
                                            status = "registration_revoked_or_invalid";
                                            eprintln!("[alias:{alias}] registration authorization rejected; register again");
                                        } else {
                                            auth_rejected = true;
                                            status = "reconnecting";
                                        }
                                    } else {
                                        status = "reconnecting";
                                    }
                                    advertised = None;
                                    next_heartbeat = std::time::Instant::now() + Duration::from_secs(delay);
                                    delay = (delay * 2).min(60);
                                }
                            }
                        }
                        Err(error) => {
                            connection_failure = Some(ConnectionFailure::from_error(ConnectionStage::Session, &error));
                            if matches!(error.downcast_ref::<ControllerError>(), Some(ControllerError::Rejected(401 | 403 | 410))) {
                                blocked = true;
                                status = "registration_revoked_or_invalid";
                                eprintln!("[alias:{alias}] registration revoked or invalid; register again");
                            } else {
                                status = "reconnecting";
                                next_heartbeat = std::time::Instant::now() + Duration::from_secs(delay);
                                delay = (delay * 2).min(60);
                            }
                            advertised = None;
                        }
                    }
                }
            }
            drop(running);
            if !blocked && matches!(status, "connected" | "connected_legacy" | "needs_configuration" | "provider_unavailable" | "resource_unavailable" | "recovery_unavailable") &&
                std::time::Instant::now() >= next_admit {
                // Do not count unused capacity as active. Legacy controllers
                // advertise zero and retain the existing one-claim behavior.
                let capacity = if ready {
                    crate::cli_inference::execution_capacity(&store.state, &policies, config.capacity, scoped).min(if legacy { 1 } else { advertised.unwrap_or(0) })
                } else { 0 };
                match crate::controller_probe::ProbeOutbox::pending_slots(store.state.root(), alias,
                    &binding.registration_id, binding.incarnation.as_deref()) {
                    Ok(_) if recovery_blocked => {
                        // Re-establish an authoritative capacity advertisement
                        // before admitting work after the recovery scan succeeds.
                        recovery_blocked = false;
                        next_heartbeat = std::time::Instant::now();
                    }
                    Ok(pending) => {
                        let mut candidates = pending.clone();
                        // A resource or provider limit may permit only one recovery
                        // slot. Rotate pending tickets so an unstarted/unavailable
                        // claim cannot starve another alias-local durable receipt.
                        let pending_count=candidates.len();
                        if pending_count>0 { candidates.rotate_left(poll_round % pending_count); }
                        if !profiles.is_empty() {
                            candidates.extend((0..capacity).filter(|slot| !pending.contains(slot)));
                        }
                        for slot in candidates.into_iter().filter(|slot| !occupied.contains(slot)).take(capacity.max(if pending.is_empty() { 0 } else { 1 }).saturating_sub(occupied.len())).collect::<Vec<_>>() {
                            let client = self.clone();
                            let root = store.state.root().to_owned();
                            let alias = alias.to_owned();
                            let cache = Arc::clone(&cache);
                            let active = Arc::clone(&active);
                            let executing = Arc::clone(&executing);
                            let transferring = Arc::clone(&transferring);
                            let config = config.clone();
                            let profiles = profiles.clone();
                            let registration = binding.registration_id.clone();
                            let incarnation = binding.incarnation.clone();
                            let shutdown = Arc::clone(&shutdown);
                            let scope_start = scoped.then_some(poll_round.wrapping_add(slot));
                            // Recover old slots even after a capacity reduction, but
                            // don't poll new work beyond the requested capacity.
                            let recover_only = slot >= capacity || profiles.is_empty();
                            occupied.insert(slot);
                            jobs.spawn(async move {
                                let result = async {
                                    let store = Store::open(&root)?;
                                    let policies = profiles.iter().map(OwnedPolicy::borrow).collect::<Vec<_>>();
                                    let recovery = AtomicBool::new(true);
                                    let drain = if recover_only { &recovery } else { shutdown.as_ref() };
                                    client.run_slot(&store, &alias, slot, &policies, None, config.max_timeout_seconds,
                                        Some(drain), &cache, Some((&active, &executing, &transferring)), Some((&registration, incarnation.as_deref(), &config)), scope_start).await
                                }.await;
                                (slot, result)
                            });
                        }
                    }
                    Err(_) => {
                        // A corrupt/unavailable ticket is not permission to
                        // discard durable evidence. Stop fresh admission while
                        // admitted workers finish and other aliases continue.
                        if !recovery_blocked {
                            eprintln!("[alias:{alias}] Durable recovery scan unavailable; admission paused; inspect private state.");
                            next_heartbeat = std::time::Instant::now();
                            advertised = None;
                        }
                        recovery_blocked = true;
                        status = "recovery_unavailable";
                    }
                }
                poll_round = poll_round.wrapping_add(1);
                next_admit = std::time::Instant::now() + Duration::from_secs(config.interval_seconds);
            }
            let effective_capacity = if recovery_blocked { active.load(Ordering::Acquire) } else { effective_capacity };
            publish_status(store.status(alias, &binding.registration_id, binding.incarnation.as_deref(), status, active.load(Ordering::Acquire), executing.load(Ordering::Acquire), advertised, effective_capacity,last_heartbeat,transferring.load(Ordering::Acquire),connection_failure.as_ref()));
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }

    /// Claim and run one bounded, explicitly pinned API text canary.
    /// Does not enable the daemon, arbitrary execution, tools, or artifact writes.
    pub async fn run_text_probe(
        &self,
        store: &Store,
        alias: &str,
        policy: &crate::controller_probe::ProbePolicy<'_>,
    ) -> Result<bool> {
        self.run_bounded_api_job(store, alias, std::slice::from_ref(policy), false, 15, None).await
    }

    /// Execute one bounded API JSON job. The controller owns business/schema acceptance.
    pub async fn run_json_job(
        &self,
        store: &Store,
        alias: &str,
        policy: &crate::controller_probe::ProbePolicy<'_>,
    ) -> Result<bool> {
        self.run_json_job_with_limit(store, alias, policy, crate::execution::MAX_JOB_SECONDS).await
    }

    pub(crate) async fn run_json_job_with_limit(&self, store: &Store, alias: &str,
        policy: &crate::controller_probe::ProbePolicy<'_>, max_seconds: u64) -> Result<bool> {
        self.run_bounded_api_job(store, alias, std::slice::from_ref(policy), true, max_seconds, None).await
    }

    /// The service loop may stop admission during heartbeat or refresh while
    /// retaining any claim already received for durable settlement.
    pub(crate) async fn run_json_job_until_drain(
        &self, store: &Store, alias: &str, policies: &[crate::controller_probe::ProbePolicy<'_>], max_seconds: u64,
        draining: &std::sync::atomic::AtomicBool,
    ) -> Result<bool> {
        self.run_bounded_api_job(store, alias, policies, true, max_seconds, Some(draining)).await
    }

    async fn run_bounded_api_job(
        &self,
        store: &Store,
        alias: &str,
        policies: &[crate::controller_probe::ProbePolicy<'_>],
        json_output: bool,
        max_seconds: u64,
        draining: Option<&std::sync::atomic::AtomicBool>,
    ) -> Result<bool> {
        let cache = AliasSession::new(None);
        self.run_slot(store, alias, 0, policies, Some(json_output), max_seconds, draining, &cache, None, None, None).await
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_slot(&self, store: &Store, alias: &str, slot: usize, policies: &[crate::controller_probe::ProbePolicy<'_>],
        output: Option<bool>, max_seconds: u64, draining: Option<&AtomicBool>, cache: &AliasSession, counts: Option<(&AtomicUsize, &AtomicUsize, &AtomicUsize)>, expected: Option<(&str, Option<&str>, &AliasConfig)>, scope_start: Option<usize>) -> Result<bool> {
        use crate::controller_guard::{GuardState, LeaseUpdate, attempt, supervise};
        use crate::controller_jobs::{ControllerScope, JobLedger};
        use crate::controller_probe::{
            ProbeOutbox, RestartState, error_receipt, execute_once, from_execution,
            from_json_execution, has_probe_start, reserve_probe,
        };
        use crate::controller_transport::{
            POLL_PATH, PollRequest, PollResponse, RECEIPT_PATH, ReceiptAck, ReceiptRequest,
        };
        ensure!((1..=crate::execution::MAX_JOB_SECONDS).contains(&max_seconds), "invalid operator deadline");
        Store::key(alias)?;
        // Register/unregister holds exclusive admission, then waits for every
        // admitted slot. Workers never block other aliases.
        let _admit = store.state.lock_shared(&format!("controller-admit-{alias}"))?;
        let _running = store.state.lock_shared(&format!("controller-run-{alias}"))?;
        let _single = store.state.lock(&if slot == 0 { format!("probe-run-{alias}") } else {
            format!("slot-run-{}-{slot}", alias_key(alias)) })?;
        drop(_admit);
        let binding = store.binding(alias)?;
        if let Some((registration, incarnation, config)) = expected {
            if registration != binding.registration_id || incarnation != binding.incarnation.as_deref() || *config != binding.config || self.admissible_profiles(store, &binding.config)?.iter().map(OwnedPolicy::borrow).collect::<Vec<_>>() != policies {
                return Ok(false);
            }
        }
        let base = controller_url(&binding.controller_url)?;
        let session = self.alias_session(store, alias, cache, Some(&binding.registration_id), Some(&base)).await?;
        let outbox = ProbeOutbox::for_slot(store.state.root(), alias, &session.registration_id, binding.incarnation.as_deref(), slot)?;
        let mut reservation = None;
        let mut eligible = policies.iter().map(|p| crate::controller_probe::ProbePolicy { profile:p.profile, driver:p.driver, model:p.model }).collect::<Vec<_>>();
        let claim = if let Some(pending) = outbox.load(alias, &session.registration_id)? {
            pending
        } else {
            // Do not start a fresh poll once a drain signal was observed.
            // A poll already issued must finish so its claim can be settled.
            if draining.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire))
                || !crate::resources::admission_ready(store.state.root()) {
                return Ok(false);
            }
            let poll = if let Some(start) = scope_start {
                // Reserve an exact profile before the controller selects work.
                // Try other profiles if the account is occupied.
                let mut chosen = None;
                for offset in 0..policies.len() {
                    let p = &policies[start.wrapping_add(offset) % policies.len()];
                    let subset = policies.iter().filter(|q| q.profile == p.profile && q.driver == p.driver)
                        .map(|q| crate::controller_probe::ProbePolicy { profile:q.profile, driver:q.driver, model:q.model })
                        .collect::<Vec<_>>();
                    if let Ok(permit) = crate::cli_inference::reserve_profiles(&store.state, &subset) {
                        chosen = Some((permit, subset));
                        break;
                    }
                }
                let Some((permit, subset)) = chosen else { return Ok(false); };
                reservation = Some(permit);
                eligible = subset;
                PollRequest::scoped(&session.registration_id, eligible.iter().map(|p| OwnedPolicy {
                    profile:p.profile.into(), driver:p.driver.into(), model:p.model.into()
                }).collect())?
            } else {
                let Ok(permit) = crate::cli_inference::reserve_profiles(&store.state, policies) else {
                    return Ok(false);
                };
                reservation = Some(permit);
                PollRequest::new(&session.registration_id)?
            };
            let reply = self
                .post_bytes(
                    base.join(POLL_PATH)?,
                    &poll,
                    Some(&session.access_token),
                    if output == Some(false) { 16 * 1024 } else { 256 * 1024 },
                )
                .await?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let Some(claim) = PollResponse::decode(&reply, now)?.claim else {
                return Ok(false);
            };
            let scope_denied = scope_start.is_some() &&
                crate::controller_jobs::parse_unique(claim.offer["request_json"].as_str().context("missing offer request")?)
                    .ok().and_then(|request| crate::controller_probe::select_policy(&eligible, &request).map(|_| ())).is_none();
            outbox.save_scoped(
                alias,
                &session.registration_id,
                &claim.offer,
                &claim.lease_token,
                claim.lease_expires_at,
                scope_denied,
            )?;
            outbox
                .load(alias, &session.registration_id)?
                .context("missing saved probe claim")?
        };
        if claim.scope_denied { eligible.clear(); }
        let scope = ControllerScope::with_incarnation(alias, &session.registration_id, binding.incarnation.as_deref())?;
        let ledger = JobLedger::open(store.state.root())?;
        let record = ledger.accept_offer(&scope, &claim.offer)?;
        crate::observability::job_log(alias,&session.registration_id,&claim.offer,"claim_recorded");
        // A duplicate concurrent controller claim may refer to an in-flight
        // job. Do not settle it unknown while the original worker is alive.
        // Wait asynchronously for the same immutable job to settle; otherwise
        // simultaneous duplicate tickets repeatedly lose the nonblocking lock
        // and delay receipt recovery by an entire polling interval per slot.
        let _job = acquire(&store.state, &format!("probe-job-{}", record.id())).await?;
        let record = ledger.get(&scope, claim.offer["job_key"].as_str().context("missing job key")?)?
            .context("missing durable job")?;
        if record.is_compacted() {
            // Already accepted by the exact controller; payload retention has
            // elapsed. Never replay execution on a stale duplicate claim.
            outbox.clear(alias)?;
            eprintln!("[alias:{alias}] Stale claim for already acknowledged job; no execution.");
            return Ok(false);
        }
        let _active = ActiveJob::new(counts.map(|(active, _, _)| active));
        let registration = session.registration_id.clone();
        let durable = if record.receipt().is_some() {
            record
        } else {
            let attempt_started=std::time::Instant::now();
            let request = crate::controller_jobs::parse_unique(
                claim.offer["request_json"]
                    .as_str()
                    .context("missing durable request")?,
            )?;
            // A unified daemon accepts both existing execution formats. The
            // legacy one-shot commands still constrain their explicit probe.
            let json_output = output.unwrap_or(request["output"]["kind"] != "text");
            ensure!(output.is_none_or(|json| request["output"]["kind"] == if json { "json" } else { "text" }),
                "pending job requires a different controller command");
            let started_before=has_probe_start(store.state.root(), record.id())?;
            let mut receipt = if started_before {
                error_receipt(
                    &claim.offer,
                    "unknown",
                    "worker_outcome_uncertain",
                    "outcome_uncertain",
                    "unknown",
                )
            } else if claim.lease_expires_at <= SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() {
                // No durable start: do not repeatedly renew an already expired claim.
                error_receipt(&claim.offer, "failed", "lease_expired_before_execution", "transport", "never")
            } else {
                if !crate::resources::admission_ready(store.state.root()) { return Ok(false); }
                if reservation.is_none() {
                    if let Some(policy) = crate::controller_probe::select_policy(&eligible, &request) {
                        let Ok(permit) = crate::cli_inference::reserve_profiles(&store.state, &[policy]) else {
                            return Ok(false);
                        };
                        reservation = Some(permit);
                    }
                }
                let original_remaining = claim
                    .lease_expires_at
                    .saturating_sub(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
                let renewable_text = output.is_none() && !json_output
                    && !crate::controller_probe::legacy_text_probe(&request);
                let active_lease = if json_output || renewable_text {
                    let renewal = tokio::time::timeout(
                        Duration::from_secs(original_remaining),
                        self.renew_active_lease(
                            store, alias, &base,
                            cache,
                            &registration,
                            &claim,
                            0,
                        ),
                    )
                    .await
                    .unwrap_or(LeaseUpdate::Unavailable);
                    match renewal {
                        LeaseUpdate::Continue {
                            revision,
                            remaining,
                        } => Some((revision, remaining)),
                        stop @ (LeaseUpdate::Stop | LeaseUpdate::Cancel) => {
                            // Persist an authoritative terminal marker even if
                            // execution never started, so a stale re-offer is
                            // not eligible for execution after restart.
                            let code=if matches!(stop,LeaseUpdate::Cancel) {"controller_cancelled_before_execution"} else {"controller_fenced_before_execution"};
                            ledger.commit_receipt(&scope, &error_receipt(&claim.offer,"failed",code,"permission","never"))?;
                            outbox.clear(alias)?;
                            anyhow::bail!("controller fenced the claim before execution")
                        }
                        LeaseUpdate::Unavailable => {
                            anyhow::bail!("no authenticated lease before execution")
                        }
                    }
                } else {
                    None
                };
                let prepared = crate::controller_probe::select_policy(&eligible, &request)
                    .context("no operator-approved profile, driver and model")
                    .and_then(|policy| {
                        if expected.is_some() {
                            let live = store.alias_config(alias)?;
                            let profiles = self.admissible_profiles(store, &live)?;
                            let live_policies = profiles.iter().map(OwnedPolicy::borrow).collect::<Vec<_>>();
                            ensure!(crate::controller_probe::select_policy(&live_policies, &request).is_some(),
                                "operator profile permission was removed after poll");
                        }
                        let job = if let Some((_, remaining)) = active_lease {
                            policy.prepare_renewable_json(&claim.offer, remaining.as_secs(), max_seconds)
                        } else { policy.prepare(&claim.offer, original_remaining) }?;
                        Ok((job, policy))
                    });
                match prepared {
                    Ok((job, policy)) => match reserve_probe(store.state.root(), record.id())? {
                        RestartState::Uncertain => error_receipt(
                            &claim.offer,
                            "unknown",
                            "worker_outcome_uncertain",
                            "outcome_uncertain",
                            "unknown",
                        ),
                        RestartState::New => {
                            let work = async {
                                crate::observability::job_log(alias,&registration,&claim.offer,"execution_started");
                                let _executing = ActiveJob::new(counts.map(|(_, executing, _)| executing));
                                #[cfg(test)]
                                if let Some(fixture) = &self.1 {
                                    return fixture.execute(&job).await;
                                }
                                if request.get("input_artifacts").and_then(serde_json::Value::as_array).is_some_and(|v| !v.is_empty()) {
                                    Box::pin(self.execute_artifact_workspace(store, alias, &base, cache, &registration,
                                        &claim, &job, &policy, &request, reservation.as_ref(),counts.map(|(_,_,transferring)|transferring))).await
                                } else if request["mode"] == "cli_agent" {
                                    let reservation = reservation.as_ref().context("missing execution reservation")?;
                                    if request.get("input_artifacts").is_some() || request["output"]["kind"] == "artifacts"
                                        || request.get("tool_grant_refs").is_some() || request["output"]["kind"]=="text" {
                                        Box::pin(self.execute_artifact_workspace(store, alias, &base, cache, &registration,
                                            &claim, &job, &policy, &request, Some(reservation),counts.map(|(_,_,transferring)|transferring))).await
                                    } else {
                                        crate::cli_agent::execute(store.state.root(), &job, policy.driver, &request["output"]["json_schema"], reservation).await
                                    }
                                } else if policy.cli_driver() {
                                    let schema=if request["output"]["kind"]=="text" { crate::controller_probe::text_schema() }
                                        else { request["output"]["json_schema"].clone() };
                                    crate::cli_inference::execute(store.state.root(), &job, policy.driver,
                                        &schema, reservation.as_ref().context("missing execution reservation")?).await
                                } else if request["provider"]["resolution"]["type"]=="lease_reference"
                                    || request.get("tool_grant_refs").and_then(serde_json::Value::as_array).is_some_and(|v| !v.is_empty()) {
                                    Box::pin(self.execute_remote_api(store, alias, &base, cache, &registration, &claim, &job, &policy, &request, None)).await
                                } else {
                                    execute_once(store.state.root(), &job, policy.driver).await
                                }
                            };
                            let supervised = attempt(Duration::from_secs(job.timeout), async {
                                if let Some((revision, remaining)) = active_lease {
                                    supervise(work, revision, remaining, Duration::from_secs(10), |last| {
                                        self.renew_active_lease(store, alias, &base, cache, &registration, &claim, last)
                                    }).await
                                } else {
                                    GuardState::Finished(work.await)
                                }
                            }).await;
                            let execution = match supervised {
                                GuardState::Finished(result) => {
                                    if policy.cli_driver() && request["output"]["kind"]=="text" {
                                        result.map(crate::controller_probe::unwrap_cli_text)
                                    } else { result }
                                },
                                GuardState::Uncertain => Err(anyhow::anyhow!("lease or provider outcome uncertain")),
                                GuardState::TimedOut => Ok(json!({"outcome":"unknown","error":"execution_timeout"})),
                                GuardState::LeaseExpired => Ok(json!({"outcome":"unknown","error":"lease_expired"})),
                                stop @ (GuardState::Stopped | GuardState::Cancelled) => {
                                    let code=if matches!(stop,GuardState::Cancelled) {"controller_cancelled"} else {"controller_fenced"};
                                    let mut fenced = error_receipt(&claim.offer, "unknown", code, "outcome_uncertain", "unknown");
                                    crate::controller_probe::append_observation(&mut fenced, policy.driver, policy.model,
                                        &json!({"duration_ms":attempt_started.elapsed().as_millis().min(9_007_199_254_740_991) as u64}));
                                    ledger.commit_receipt(&scope, &fenced)?;
                                    outbox.clear(alias)?;
                                    anyhow::bail!("controller fenced the running claim");
                                }
                            };
                            match execution {
                                Ok(response) if request["output"]["kind"] == "artifacts" && response["outcome"] == "completed" =>
                                    crate::controller_probe::from_artifact_execution(&claim.offer, policy.driver, policy.model, &response),
                                Ok(response) if json_output => from_json_execution(
                                    &claim.offer,
                                    policy.driver,
                                    policy.model,
                                    &response,
                                ),
                                Ok(response) => from_execution(
                                    &claim.offer,
                                    policy.driver,
                                    policy.model,
                                    &response,
                                ),
                                Err(error) => {
                                    let mut receipt=error_receipt(&claim.offer,"unknown","worker_outcome_uncertain","outcome_uncertain","unknown");
                                    let mut observed=json!({});
                                    if let Some(code)=error.downcast_ref::<crate::managed_jail::ExecutionExit>().and_then(|e|e.code) {
                                        observed["exit_code"]=json!(code);
                                    }
                                    if let Some(ControllerError::Rejected(status))=error.downcast_ref::<ControllerError>() {
                                        receipt["error"]["code"]=json!("controller_request_rejected");
                                        receipt["error"]["http_status"]=json!(status);
                                    }
                                    crate::controller_probe::append_observation(&mut receipt, policy.driver, policy.model, &observed);
                                    receipt
                                },
                            }
                        }
                    },
                    Err(_) => error_receipt(
                        &claim.offer,
                        "failed",
                        "probe_policy_denied",
                        "validation",
                        "operator_action",
                    ),
                }
            };
            // Duration measures this observed attempt including setup and
            // transfers, not the time since a historical crash.
            if !started_before {
                receipt["duration_ms"]=json!(attempt_started.elapsed().as_millis().min(9_007_199_254_740_991) as u64);
            }
            // Exit code is additive only on a new explicitly understood
            // execution contract. Legacy strict receipt decoders remain valid.
            let details=request["receipt_details"]==true || request.get("input_artifacts").is_some()
                || request.get("tool_grant_refs").is_some() || request["output"]["kind"]=="artifacts"
                || request["provider"]["resolution"]["type"]=="lease_reference";
            if !details { receipt.as_object_mut().unwrap().remove("exit_code"); }
            ledger.commit_receipt(&scope, &receipt)?
        };
        drop(reservation);
        crate::observability::job_log(alias,&registration,&claim.offer,"receipt_persisted");
        let receipt = durable
            .receipt()
            .context("missing durable probe receipt")?
            .clone();
        let receipt_id = receipt["receipt_id"].as_str().context("missing receipt ID")?.to_owned();
        let session = self.alias_session(store, alias, cache, Some(&registration), Some(&base)).await?;
        let body = ReceiptRequest::new(&registration, &claim.lease_token, receipt)?;
        let ack = match self.post_bytes(base.join(RECEIPT_PATH)?, &body, Some(&session.access_token), 4096).await {
            Ok(ack) => ack,
            Err(error) => {
                if let Some(ControllerError::Rejected(status @ (409 | 410))) = error.downcast_ref::<ControllerError>() {
                    // Exact replay of an uncommitted expired or conflicting
                    // receipt is non-retryable. Retain local receipt evidence;
                    // never report it as accepted or execute its job again.
                    outbox.reject(alias, durable.id(), &receipt_id, *status)?;
                    eprintln!("[alias:{alias}] Controller rejected receipt (HTTP {status}); local delivery disposition retained for reconciliation.");
                    return Ok(false);
                }
                return Err(error);
            }
        };
        ReceiptAck::decode(&ack)?;
        crate::observability::job_log(alias,&registration,&claim.offer,"receipt_acknowledged");
        ledger.acknowledge(&scope, claim.offer["job_key"].as_str().context("missing job key")?, &receipt_id, unix_now()?)?;
        outbox.clear(alias)?;
        Ok(true)
    }

    /// Only exact active controller identity may receive tool or credential requests.
    #[allow(clippy::too_many_arguments)]
    async fn lease_post(&self, store:&Store, alias:&str, base:&Url, cache:&AliasSession,
        registration:&str, claim:&crate::controller_probe::PendingProbe, endpoint:&str,
        payload:serde_json::Value,parallel_catalog:bool) -> Result<serde_json::Value> {
        ensure!(!parallel_catalog || endpoint=="tools/catalog","parallel read negotiation requires a tool catalog");
        ensure!(matches!(endpoint,"tools/catalog" | "tools/dispatch" | "credential/resolve"), "unexpected lease endpoint");
        let session=self.alias_session(store, alias, cache, Some(registration), Some(base)).await?;
        let body=json!({"version":1,"registration_id":registration,"lease_token":claim.lease_token,
            "job_key":claim.offer["job_key"],"attempt_id":claim.offer["attempt_id"],
            "request_sha256":claim.offer["request_sha256"],"payload":payload});
        let raw=self.post_bytes_timeout(base.join(endpoint)?,&body,Some(&session.access_token), 1024*1024,Some(Duration::from_secs(300)),parallel_catalog).await?;
        crate::controller_jobs::parse_unique(std::str::from_utf8(&raw)?)
    }

    /// A successful controller tool receipt can authorize additional immutable
    /// inputs for this attempt. No agent-supplied URL or host path is trusted.
    #[allow(clippy::too_many_arguments)]
    async fn dispatch_tool_inputs(&self, store:&Store, alias:&str, base:&Url, cache:&AliasSession,
        registration:&str, claim:&crate::controller_probe::PendingProbe, payload:serde_json::Value,
        retrieved:&Path, known:&std::sync::Mutex<std::collections::HashMap<String,(String,u64)>>, initial_bytes:u64, driver:&str, native:bool, parallel_read:bool) -> Result<serde_json::Value> {
        let is_tool=payload["method"]=="tool";
        let response=self.lease_post(store,alias,base,cache,registration,claim,"tools/dispatch",payload,false).await?;
        ensure!(response["version"]==1 && response.as_object().is_some_and(|m|m.len()==2)
            && response.get("result").is_some(),"invalid tool dispatch response");
        let mut result=response["result"].clone();
        let Some(raw)=result.get("input_artifacts") else { return Ok(result); };
        ensure!(!parallel_read,"parallel read returned an unexpected dynamic input");
        ensure!(is_tool && result.get("outcome").is_none() && result["rejected"]!=true && result["text"].is_string(),
            "dynamic inputs require a successful granted tool result");
        let manifests:Vec<crate::artifact_transfer::Manifest>=serde_json::from_value(raw.clone())?;
        ensure!(!manifests.is_empty() && manifests.len()<=10,"invalid retrieved artifact count");
        let mut seen=std::collections::HashSet::new();
        let mut bytes=0u64;
        for m in &manifests {
            ensure!(crate::artifact_transfer::path_ok(&m.path) && seen.insert(m.path.as_str())
                && matches!(m.content_type.as_deref(),Some("image/png"|"image/jpeg"|"image/webp"|"application/pdf")),
                "invalid retrieved artifact descriptor");
            bytes=bytes.checked_add(m.bytes).context("retrieved bytes overflow")?;
        }
        ensure!(bytes<=20*1024*1024,"retrieved artifact bytes exceed attempt limit");
        let existing=known.lock().unwrap().clone();
        let mut projected=existing.clone();
        for manifest in &manifests {
            if let Some(previous)=projected.insert(manifest.path.clone(),(manifest.sha256.clone(),manifest.bytes)) {
                ensure!(previous==(manifest.sha256.clone(),manifest.bytes),"retrieved artifact identity changed");
            }
        }
        let policy_cap=crate::resources::workspace_limit()?.min(if native {u64::MAX} else {32*1024*1024});
        let available=policy_cap.saturating_sub(initial_bytes).min(20*1024*1024);
        ensure!(projected.len()<=10 && projected.values().try_fold(0u64,|total,(_,bytes)|total.checked_add(*bytes)).is_some_and(|n| n<=available),
            "retrieved inputs exceed attempt quota");
        // Download into a private, unmounted directory until the full receipt
        // has been validated. Already delivered files may be reused only after
        // the current controller tool dispatch has authorized the same identity.
        let staging=crate::managed_jail::private_scratch("runner-retrieved-stage-")?;
        let limits=crate::artifact_transfer::Limits::from_env()?;
        let session=self.alias_session(store,alias,cache,Some(registration),Some(base)).await?;
        let transfer=crate::artifact_transfer::Transfer{client:&self.0,base,registration,
            access:&session.access_token,lease:&claim.lease_token,offer:&claim.offer,limits:&limits};
        let mut new_files=Vec::new();
        for m in &manifests {
            let root=if existing.contains_key(&m.path) { retrieved } else {
                crate::observability::job_log(alias,registration,&claim.offer,"artifact_download");
                transfer.download(staging.path(),m).await?;
                new_files.push(m);
                staging.path()
            };
            if let Err(code)=crate::attachment_input::prepare(root,std::slice::from_ref(m),if native {"openai"} else {driver}) {
                return Ok(json!({"text":format!("Attachment retrieval failed: {code}. Select a compatible model or mode."),"rejected":true}));
            }
        }
        // The mounted tree is writable only by this trusted parent, and input
        // identity has already been checked before any new file is published.
        for manifest in new_files {
            let target=retrieved.join(&manifest.path);
            std::fs::create_dir_all(target.parent().context("retrieved path has no parent")?)?;
            ensure!(!target.try_exists()?,"retrieved artifact path collision");
            std::fs::rename(staging.path().join(&manifest.path),target)?;
        }
        *known.lock().unwrap()=projected;
        if native {
            let mut text=result["text"].as_str().unwrap().to_owned();
            for m in &manifests { text.push_str(&format!("\nVerified read-only input: /workspace/retrieved/{}",m.path)); }
            result["text"]=json!(text);
            // Native CLI reads exact local files using its own harness, not
            // base64 transported as text or a controller-side inference loop.
            result.as_object_mut().unwrap().remove("input_artifacts");
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_remote_api(&self, store:&Store, alias:&str, base:&Url, cache:&AliasSession,
        registration:&str, claim:&crate::controller_probe::PendingProbe, job:&crate::execution::Job,
        policy:&crate::controller_probe::ProbePolicy<'_>, request:&serde_json::Value, attachments:Option<(&Path, &[crate::artifact_transfer::Manifest])>) -> Result<serde_json::Value> {
        let resolved=if request["provider"]["resolution"]["type"]=="lease_reference" {
            let reference=request["provider"]["resolution"]["ref"].as_str().context("missing credential reference")?;
            let Ok(profile)=crate::controller_probe::lease_profile(&store.state,&job.provider,policy.driver) else {
                return Ok(json!({"outcome":"failed","agent_error":"credential_resolution_denied"}));
            };
            let Ok(response)=self.lease_post(store,alias,base,cache,registration,claim,"credential/resolve",
                json!({"credential_ref":reference,"profile":job.provider,"driver":policy.driver,"model":job.model}),false).await else {
                return Ok(json!({"outcome":"failed","agent_error":"credential_resolution_denied"}));
            };
            let Ok(profile)=crate::controller_probe::resolve_lease_profile(profile,&response,reference,unix_now()?,job.timeout) else {
                return Ok(json!({"outcome":"failed","agent_error":"credential_resolution_denied"}));
            };
            Some(profile)
        } else { None };
        let refs:Vec<String>=serde_json::from_value(request.get("tool_grant_refs").cloned().unwrap_or(json!([])))?;
        if refs.is_empty() { return crate::controller_probe::execute_api_inputs(store.state.root(),job,policy.driver,None,resolved,attachments).await; }
        let catalog=self.lease_post(store,alias,base,cache,registration,claim,"tools/catalog",
            json!({"grant_refs":refs}),false).await?;
        let catalog=crate::bridge::GrantedCatalog::decode(&catalog,&refs)?;
        let socket_dir=crate::managed_jail::private_scratch("runner-tool-bridge-")?;
        let retrieved=socket_dir.path().join("retrieved");
        std::fs::create_dir(&retrieved)?;
        let retrieved=&retrieved;
        let known=std::sync::Mutex::new(std::collections::HashMap::new());
        let known=&known;
        let initial_bytes=request.get("input_artifacts").and_then(serde_json::Value::as_array)
            .map_or(Some(0u64),|inputs|inputs.iter().try_fold(0u64,|total,m|total.checked_add(m["bytes"].as_u64()?)))
            .context("invalid initial attachment bytes")?;
        let Ok(listener)=tokio::net::UnixListener::bind(socket_dir.path().join("control.sock")) else {
            return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
        };
        let mut job=job.clone();
        job.tools=catalog.definitions();
        job.validate()?;
        // The broker and isolated worker are both dropped by the enclosing
        // lease supervisor. The untrusted sandbox cannot invoke arbitrary URLs.
        let work=crate::controller_probe::execute_api_inputs(store.state.root(),&job,policy.driver,Some(socket_dir.path()),resolved,attachments);
        let response={
            let broker=catalog.serve(&listener,false, |payload,parallel_read| async move {
                self.dispatch_tool_inputs(store,alias,base,cache,registration,claim,payload,retrieved,known,initial_bytes,policy.driver,false,parallel_read).await
            });
            catalog.supervise(work,broker).await?
        };
        Ok(response)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_native_tools(&self, store:&Store, alias:&str, base:&Url,
        cache:&AliasSession, registration:&str, claim:&crate::controller_probe::PendingProbe,
        job:&crate::execution::Job, policy:&crate::controller_probe::ProbePolicy<'_>,
        request:&serde_json::Value, workspace:&Path, reservation:&crate::cli_inference::SubscriptionGuard) -> Result<serde_json::Value> {
        let refs:Vec<String>=serde_json::from_value(request["tool_grant_refs"].clone())?;
        let catalog=self.lease_post(store,alias,base,cache,registration,claim,"tools/catalog",json!({"grant_refs":refs}),true).await?;
        let catalog=crate::bridge::GrantedCatalog::decode_native(&catalog,&refs)?;
        let socket_dir=crate::managed_jail::private_scratch("runner-native-bridge-")?;
        let retrieved=socket_dir.path().join("retrieved");
        std::fs::create_dir(&retrieved)?;
        let retrieved=&retrieved;
        let known=std::sync::Mutex::new(std::collections::HashMap::new());
        let known=&known;
        let initial_bytes=request.get("input_artifacts").and_then(serde_json::Value::as_array)
            .map_or(Some(0u64),|inputs|inputs.iter().try_fold(0u64,|total,m|total.checked_add(m["bytes"].as_u64()?)))
            .context("invalid initial attachment bytes")?;
        let Ok(listener)=tokio::net::UnixListener::bind(socket_dir.path().join("control.sock")) else {
            return Ok(json!({"outcome":"failed","agent_error":"managed_agent_unavailable"}));
        };
        let mut job=job.clone();
        job.tools=catalog.definitions();
        let response={
            let work=crate::cli_agent::execute_workspace(store.state.root(),&job,policy.driver,request,workspace,Some(socket_dir.path()),reservation);
            let broker=catalog.serve(&listener,true, |payload,parallel_read| async move {
                self.dispatch_tool_inputs(store,alias,base,cache,registration,claim,payload,retrieved,known,initial_bytes,policy.driver,true,parallel_read).await
            });
            catalog.supervise(work,broker).await?
        };
        if response["outcome"]=="completed" && !catalog.catalog_seen() {
            // A native provider that silently skipped MCP cannot claim this
            // capability. A provider invocation may have occurred, so this
            // is not an automatic retry-safe outcome.
            return Ok(crate::controller_probe::agent_failure(response, "native_tool_bridge_unverified"));
        }
        Ok(response)
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_artifact_workspace(&self, store:&Store, alias:&str, base:&Url,
        cache:&AliasSession, registration:&str, claim:&crate::controller_probe::PendingProbe,
        job:&crate::execution::Job, policy:&crate::controller_probe::ProbePolicy<'_>,
        request:&serde_json::Value, reservation:Option<&crate::cli_inference::SubscriptionGuard>,transferring:Option<&AtomicUsize>) -> Result<serde_json::Value> {
        // Both transfers remain within the supervised attempt. The sandbox
        // receives only a fresh workspace, never controller credentials.
        let limits = crate::artifact_transfer::Limits::from_env()?;
        let mut workspace = crate::managed_jail::private_scratch("runner-artifact-")?;
        if request["output"]["kind"] == "artifacts" { workspace.preserve_interrupted_transfer(); }
        let input = workspace.path().join("input");
        let output = workspace.path().join("output");
        std::fs::create_dir(&input)?;
        std::fs::create_dir(&output)?;
        let session = self.alias_session(store, alias, cache, Some(registration), Some(base)).await?;
        let transfer = crate::artifact_transfer::Transfer { client:&self.0, base,
            registration, access:&session.access_token, lease:&claim.lease_token,
            offer:&claim.offer, limits:&limits };
        let mut remaining = limits.bytes.min(crate::resources::workspace_limit()?);
        let inputs = request.get("input_artifacts").cloned().unwrap_or(json!([]));
        let manifests: Vec<crate::artifact_transfer::Manifest> = serde_json::from_value(inputs)?;
        for manifest in &manifests {
            let _transfer=ActiveJob::new(transferring);
            crate::observability::job_log(alias,registration,&claim.offer,"artifact_download");
            remaining = remaining.checked_sub(manifest.bytes).context("input artifacts exceed limit")?;
            if let Err(error)=transfer.download(&input, manifest).await {
                let mut result=json!({"outcome":"failed","agent_error":"artifact_transfer_failed"});
                if let Some(status)=crate::artifact_transfer::rejected_status(&error) {result["error_http_status"]=json!(status);}
                return Ok(result);
            }
        }
        crate::resources::check_workspace(workspace.path())?;
        let response=if request["mode"] == "api_inference" {
            Box::pin(self.execute_remote_api(store,alias,base,cache,registration,claim,job,policy,request,Some((&input,&manifests)))).await?
        } else if request["mode"] == "cli_inference" {
            let schema=if request["output"]["kind"]=="text" { crate::controller_probe::text_schema() }
                else { request["output"]["json_schema"].clone() };
            crate::cli_inference::execute_inputs(store.state.root(),job,policy.driver,&schema,reservation.context("missing execution reservation")?,Some((workspace.path(),&manifests))).await?
        } else if request.get("tool_grant_refs").and_then(serde_json::Value::as_array).is_some_and(|v|!v.is_empty()) {
            Box::pin(self.execute_native_tools(store,alias,base,cache,registration,claim,job,policy,request,workspace.path(),reservation.context("missing execution reservation")?)).await?
        } else {
            crate::cli_agent::execute_workspace(store.state.root(),job,policy.driver,request,workspace.path(),None,reservation.context("missing execution reservation")?).await?
        };
        if response["outcome"] != "completed" || request["output"]["kind"] != "artifacts" {
            if response["outcome"] == "completed" { workspace.delivered(); }
            return Ok(response);
        }
        let Some(paths) = request["output"]["artifact_paths"].as_array() else { anyhow::bail!("missing artifact paths") };
        // Validate all files before sending any. Access is refreshed after execution.
        let mut outputs = Vec::new();
        let mut remaining = limits.bytes;
        for path in paths {
            let path = path.as_str().context("invalid output path")?;
            let Ok((manifest, file)) = crate::artifact_transfer::collect(&output, path, remaining).await else {
                return Ok(crate::controller_probe::agent_failure(response, "invalid_workspace_result"));
            };
            remaining -= manifest.bytes;
            outputs.push((manifest, file));
        }
        let session = self.alias_session(store, alias, cache, Some(registration), Some(base)).await?;
        let transfer = crate::artifact_transfer::Transfer { access:&session.access_token, ..transfer };
        let mut delivered = Vec::new();
        for (manifest, file) in outputs {
            let _transfer=ActiveJob::new(transferring);
            crate::observability::job_log(alias,registration,&claim.offer,"artifact_upload");
            if let Err(error)=transfer.upload(&manifest, file).await {
                let mut result=crate::controller_probe::agent_failure(response, "artifact_transfer_failed");
                if let Some(status)=crate::artifact_transfer::rejected_status(&error) {result["error_http_status"]=json!(status);}
                return Ok(result);
            }
            delivered.push(manifest);
        }
        let mut response = response;
        response["artifacts"] = serde_json::to_value(delivered)?;
        workspace.delivered();
        Ok(response)
    }

    #[allow(clippy::too_many_arguments)]
    async fn renew_active_lease(&self, store: &Store, alias: &str, base: &Url,
        cache: &AliasSession, registration: &str, claim: &crate::controller_probe::PendingProbe, previous: u64)
        -> crate::controller_guard::LeaseUpdate {
        let Ok(session) = self.alias_session(store, alias, cache, Some(registration), Some(base)).await else {
            return crate::controller_guard::LeaseUpdate::Unavailable;
        };
        let offer = &claim.offer;
        let proof = &claim.lease_token;
        use crate::controller_guard::LeaseUpdate;
        use crate::controller_transport::{LeaseAction, LeaseControl, RENEW_PATH, RenewRequest};
        let now = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
        };
        let Ok(path) = base.join(RENEW_PATH) else {
            return LeaseUpdate::Unavailable;
        };
        let Ok(body) = RenewRequest::new(&session.registration_id, proof, offer, previous) else {
            return LeaseUpdate::Unavailable;
        };
        // If the response was lost, retry the exact presented revision once.
        for _ in 0..2 {
            let Ok(bytes) = self
                .post_bytes(path.clone(), &body, Some(&session.access_token), 4096)
                .await
            else {
                continue;
            };
            let Ok(at) = now() else {
                return LeaseUpdate::Unavailable;
            };
            let Ok(response) = LeaseControl::decode(&bytes, offer, previous, at) else {
                return LeaseUpdate::Unavailable;
            };
            return match response.action {
                LeaseAction::Continue => LeaseUpdate::Continue {
                    revision: response.revision,
                    remaining: Duration::from_secs(
                        response.lease_expires_at.unwrap_or(at).saturating_sub(at),
                    ),
                },
                LeaseAction::Cancel => LeaseUpdate::Cancel,
                LeaseAction::Fence => LeaseUpdate::Stop,
            };
        }
        LeaseUpdate::Unavailable
    }

    async fn post<T: Serialize, R: DeserializeOwned>(
        &self,
        endpoint: Url,
        body: &T,
        access: Option<&str>,
    ) -> Result<R> {
        let data = self.post_bytes(endpoint, body, access, 16 * 1024).await?;
        serde_json::from_slice(&data).map_err(|_| ControllerError::InvalidResponse.into())
    }

    async fn post_bytes<T: Serialize>(
        &self, endpoint: Url, body: &T, access: Option<&str>, max_body: usize,
    ) -> Result<Vec<u8>> {
        self.post_bytes_timeout(endpoint,body,access,max_body,None,false).await
    }
    async fn post_bytes_timeout<T: Serialize>(
        &self, endpoint: Url, body: &T, access: Option<&str>, max_body: usize, timeout:Option<Duration>, parallel_catalog:bool,
    ) -> Result<Vec<u8>> {
        // Recheck every final endpoint before attaching credentials.
        validate_transport_url(&endpoint)?;
        let mut request = self
            .0
            .post(endpoint)
            .header("Accept", "application/json")
            .json(body);
        if parallel_catalog {
            request=request.header("X-Runner-Parallel-Read-Only","1");
        }
        if let Some(access) = access {
            request = request.bearer_auth(access);
        }
        if let Some(timeout) = timeout { request = request.timeout(timeout); }
        let mut response = request
            .send()
            .await
            .map_err(|_| ControllerError::Unavailable)?;
        if !response.status().is_success() {
            return Err(ControllerError::Rejected(response.status().as_u16()).into());
        }
        ensure!(
            response
                .content_length()
                .is_none_or(|length| length <= max_body as u64),
            "controller response too large"
        );
        let mut data = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| ControllerError::Interrupted)?
        {
            ensure!(
                data.len().saturating_add(chunk.len()) <= max_body,
                "controller response too large"
            );
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    fn verify_session(session: &Session) -> Result<()> {
        session.validate()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        ensure!(
            session.access_expires_at > now,
            "controller access credential already expired"
        );
        Ok(())
    }
}

#[cfg(test)]
mod url_tests {
    use super::*;

    #[test]
    fn http_is_only_allowed_on_loopback() {
        for base in [
            "http://localhost:27010/runner/v1/",
            "http://127.0.0.1:27010/runner/v1/",
            "http://[::1]:27010/runner/v1/",
            "https://controller.example/runner/v1/",
        ] {
            assert!(controller_url(base).is_ok(), "{base}");
        }
        for base in [
            "http://controller.example/runner/v1/",
            "http://192.168.1.2/runner/v1/",
            "http://localhost.example/runner/v1/",
            "http://0.0.0.0/runner/v1/",
            "http://[::ffff:192.168.1.1]/runner/v1/",
            "http://user:secret@localhost/runner/v1/",
            "http://localhost/runner/v1/?token=secret",
            "http://localhost/runner/v1/#secret",
            "http://localhost/runner/v1",
            "ftp://localhost/runner/v1/",
        ] {
            assert!(controller_url(base).is_err(), "{base}");
        }
    }

    #[tokio::test]
    async fn loopback_transport_and_redirect_refusal() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for response in [
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                "HTTP/1.1 302 Found\r\nLocation: http://example.invalid/runner/v1/enroll\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0u8; 1];
                    stream.read_exact(&mut byte).await.unwrap();
                    request.push(byte[0]);
                    assert!(request.len() < 8192);
                }
                // Read the two-byte JSON body before closing.
                let mut body = [0u8; 2];
                stream.read_exact(&mut body).await.unwrap();
                assert_eq!(&body, b"{}");
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = Client::new().unwrap();
        let base = controller_url(&format!("http://localhost:{port}/runner/v1/")).unwrap();
        let endpoint = base.join("enroll").unwrap();
        let body = serde_json::json!({});
        assert_eq!(client.post_bytes(endpoint.clone(), &body, None, 16).await.unwrap().as_slice(), b"{}");
        let error = client.post_bytes(endpoint, &body, None, 16).await.unwrap_err();
        assert!(matches!(error.downcast_ref::<ControllerError>(), Some(ControllerError::Rejected(302))));
        server.await.unwrap();
        let external = Url::parse("http://example.invalid/runner/v1/enroll").unwrap();
        let error = client.post_bytes(external, &body, None, 16).await.unwrap_err();
        assert!(matches!(error.downcast_ref::<ControllerError>(), Some(ControllerError::InsecureUrl)));
    }

    #[tokio::test]
    async fn active_lease_renews_with_rotated_bearer_before_expiry() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use serde_json::json;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = controller_url(&format!("http://127.0.0.1:{}/runner/v1/", listener.local_addr().unwrap().port())).unwrap();
        let offer = json!({"version":1,"type":"job_offer","job_key":"fixture","attempt_id":"attempt","request_sha256":"a".repeat(64),"request_json":"{}"});
        let old = Session { version:1, registration_id:"registration-a".into(), credential_generation:1,
            token_type:"Bearer".into(), access_token:"fixture-old-access".into(), refresh_token:"fixture-old-refresh".into(),
            access_expires_at:now+10, refresh_expires_at:now+3600 };
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("private")).unwrap();
        store.enroll("test", base.as_str(), &old).unwrap();
        let server = tokio::spawn(async move {
            for (endpoint, response) in [
                ("session", json!({"version":1,"registration_id":"registration-a","credential_generation":2,"token_type":"Bearer",
                    "access_token":"fixture-new-access","refresh_token":"fixture-new-refresh","access_expires_at":now+600,"refresh_expires_at":now+3600})),
                ("renew", json!({"version":1,"type":"job_control","job_key":"fixture","attempt_id":"attempt","request_sha256":"a".repeat(64),"revision":1,"action":"continue","lease_expires_at":now+60})),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    let mut byte = [0;1]; stream.read_exact(&mut byte).await.unwrap(); headers.push(byte[0]);
                    assert!(headers.len() < 8192);
                }
                let headers = String::from_utf8(headers).unwrap().to_ascii_lowercase();
                assert!(headers.starts_with(&format!("post /runner/v1/{endpoint} ")));
                let len: usize = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                let mut bytes = vec![0; len]; stream.read_exact(&mut bytes).await.unwrap();
                let message: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                if endpoint == "session" {
                    assert_eq!(message["refresh_token"], "fixture-old-refresh");
                    assert!(!headers.contains("authorization:"));
                } else {
                    assert!(headers.contains("authorization: bearer fixture-new-access"));
                    assert_eq!(message["lease_token"], "fixture-lease");
                    assert_eq!(message["revision"], 0);
                }
                let body = response.to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
        });
        let client = Client::new().unwrap();
        let outbox = crate::controller_probe::ProbeOutbox::open(&temp.path().join("private")).unwrap();
        outbox.save("test", "registration-a", &offer, "fixture-lease", now+60).unwrap();
        let claim = outbox.load("test", "registration-a").unwrap().unwrap();
        let session = AliasSession::new(Some(old));
        let result = client.renew_active_lease(&store,"test", &base, &session, "registration-a", &claim,0).await;
        assert!(matches!(result, crate::controller_guard::LeaseUpdate::Continue {revision:1,..}));
        assert_eq!(session.into_inner().unwrap().credential_generation, 2);
        server.await.unwrap();
        assert_eq!(store.begin_refresh("test").unwrap().refresh_token,"fixture-new-refresh");
    }


    #[test]
    fn refresh_allows_rotated_tokens_within_controller_revocation_epoch() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("state")).unwrap();
        let now = unix_now().unwrap();
        let old = Session { version:1, registration_id:"registration-a".into(), credential_generation:1,
            token_type:"Bearer".into(), access_token:"old-access".into(), refresh_token:"old-refresh".into(),
            access_expires_at:now+300, refresh_expires_at:now+3600 };
        store.enroll("ap", "http://localhost:12345/runner/v1/", &old).unwrap();
        let request = store.begin_refresh("ap").unwrap();
        let mut next = old.clone();
        next.access_token = "new-access".into();
        next.refresh_token = "new-refresh".into();
        store.finish_refresh("ap", &request, &next).unwrap();
        assert_eq!(store.begin_refresh("ap").unwrap().refresh_token, "new-refresh");
        assert!(store.finish_refresh("ap", &request, &next).is_err());
    }

    #[tokio::test]
    async fn re_registration_same_identity_requires_new_revocation_epoch_and_preserves_other_alias() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("state")).unwrap();
        let now = unix_now().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/runner/v1/", listener.local_addr().unwrap());
        let old = Session { version:1, registration_id:"registration-a".into(), credential_generation:1,
            token_type:"Bearer".into(), access_token:"old-access".into(), refresh_token:"old-refresh".into(),
            access_expires_at:now+300, refresh_expires_at:now+3600 };
        store.enroll("ap", &base, &old).unwrap();
        let mut other = old.clone();
        other.registration_id = "registration-b".into();
        store.enroll("avg", &base, &other).unwrap();
        let old_incarnation = store.binding("ap").unwrap().incarnation;
        let server = tokio::spawn(async move {
            for generation in [1, 2] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    let mut byte = [0; 1];
                    stream.read_exact(&mut byte).await.unwrap();
                    headers.push(byte[0]);
                    assert!(headers.len() < 8192);
                }
                let text = String::from_utf8(headers).unwrap().to_ascii_lowercase();
                assert!(text.starts_with("post /runner/v1/enroll "));
                let len: usize = text.lines().find_map(|line| line.strip_prefix("content-length: ")).unwrap().parse().unwrap();
                let mut body = vec![0; len];
                stream.read_exact(&mut body).await.unwrap();
                let response = json!({"version":1,"registration_id":"registration-a","credential_generation":generation,
                    "token_type":"Bearer","access_token":"new-access","refresh_token":"new-refresh",
                    "access_expires_at":now+300,"refresh_expires_at":now+3600}).to_string();
                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).as_bytes()).await.unwrap();
            }
        });
        let client = Client::new().unwrap();
        let config = store.binding("ap").unwrap().config;
        assert!(client.enroll_configured(&store, "ap", &base, "fixture", config.clone(), true).await.is_err());
        let next = client.enroll_configured(&store, "ap", &base, "fixture", config, true).await.unwrap();
        assert_eq!(next.credential_generation, 2);
        assert_ne!(store.binding("ap").unwrap().incarnation, old_incarnation);
        assert_eq!(store.binding("avg").unwrap().refresh_token, "old-refresh");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn renewal_refuses_alias_rebound_to_another_controller_even_with_same_registration() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("private")).unwrap();
        let old = Session { version:1, registration_id:"registration-a".into(), credential_generation:1,
            token_type:"Bearer".into(), access_token:"fixture-old-access".into(), refresh_token:"fixture-old-refresh".into(),
            access_expires_at:now+10, refresh_expires_at:now+3600 };
        // The current alias belongs to another origin; no refresh request may
        // be issued or new credentials attached to the old claim's origin.
        store.enroll("test", "http://127.0.0.1:23457/runner/v1/", &old).unwrap();
        let client = Client::new().unwrap();
        let previous = controller_url("http://127.0.0.1:23456/runner/v1/").unwrap();
        let cache = AliasSession::new(Some(old));
        let error = client.alias_session(&store,"test",&cache,Some("registration-a"),Some(&previous)).await.unwrap_err();
        assert!(error.to_string().contains("controller binding changed"));
        let (_guard, path) = store.locked("test").unwrap();
        let binding: Binding = State::read(&path).unwrap();
        assert!(binding.pending.is_none());
    }

    #[tokio::test]
    async fn parallel_native_broker_overlaps_actual_controller_http_actions() {
        use futures_util::{stream,StreamExt};
        use tokio::io::{AsyncReadExt,AsyncWriteExt,duplex};
        let now=unix_now().unwrap();
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=controller_url(&format!("http://{}/runner/v1/",listener.local_addr().unwrap())).unwrap();
        let temp=tempfile::tempdir().unwrap();
        let root=temp.path().join("state");
        let store=Store::open(&root).unwrap();
        let session=Session{version:1,registration_id:"registration-a".into(),credential_generation:1,
            token_type:"Bearer".into(),access_token:"access-fixture".into(),refresh_token:"refresh-fixture".into(),
            access_expires_at:now+600,refresh_expires_at:now+3600};
        store.enroll("a",base.as_str(),&session).unwrap();
        let cache=AliasSession::new(Some(session));
        let offer=json!({"version":1,"type":"job_offer","job_key":"job","attempt_id":"attempt","request_sha256":"a".repeat(64),"request_json":"{}"});
        let outbox=crate::controller_probe::ProbeOutbox::open(&root).unwrap();
        outbox.save("a","registration-a",&offer,"lease-fixture",now+120).unwrap();
        let claim=outbox.load("a","registration-a").unwrap().unwrap();
        let retrieved=temp.path().join("retrieved");
        std::fs::create_dir(&retrieved).unwrap();
        let known=std::sync::Mutex::new(std::collections::HashMap::new());
        let client=Client::new().unwrap();
        let value=json!({"version":1,"definitions":[{"grant_ref":"grant","parallel_read_only":true,
            "definition":{"name":"read","description":"Read","schema":{"type":"object"}}}]});
        let catalog=crate::bridge::GrantedCatalog::decode_native(&value,&["grant".into()]).unwrap();
        let (a,wa)=duplex(4096);let(b,wb)=duplex(4096);
        let peers=stream::iter([Ok(a),Ok(b)]).chain(stream::pending());
        let broker=catalog.serve_incoming(peers,true,|payload,parallel_read|{
            let client=&client;let store=&store;let base=&base;let cache=&cache;let claim=&claim;let retrieved=&retrieved;let known=&known;
            async move{
                assert!(parallel_read);
                client.dispatch_tool_inputs(store,"a",base,cache,"registration-a",claim,payload,retrieved,known,0,"codex",true,parallel_read).await
            }
        });
        let worker=|socket,id|async move {
            crate::bridge::Bridge::new("unused.sock".into()).exchange(socket,"tool",json!({"name":"read","call_id":id,"arguments":{}})).await
        };
        let server=async {
            let read=||async {
                let (mut socket,_)=listener.accept().await.unwrap();
                let mut header=Vec::new();
                while !header.ends_with(b"\r\n\r\n") {let mut one=[0];socket.read_exact(&mut one).await.unwrap();header.push(one[0]);assert!(header.len()<8192);}
                let head=String::from_utf8(header).unwrap().to_ascii_lowercase();
                assert!(head.starts_with("post /runner/v1/tools/dispatch "));
                assert!(head.contains("authorization: bearer access-fixture"));
                let len=head.lines().find_map(|line|line.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
                let mut raw=vec![0;len];socket.read_exact(&mut raw).await.unwrap();
                let body:Value=serde_json::from_slice(&raw).unwrap();
                assert_eq!(body["lease_token"],"lease-fixture");
                assert_eq!(body["registration_id"],"registration-a");
                assert_eq!(body["payload"]["grant_ref"],"grant");
                (socket,body["payload"]["params"]["call_id"].as_str().unwrap().to_owned())
            };
            // Await BOTH complete HTTP requests before replying to either:
            // serialization of actual dispatched tools would time out here.
            let ((mut first,id_a),(mut second,id_b))=tokio::join!(read(),read());
            assert_ne!(id_a,id_b);
            for (socket,id) in [(&mut first,id_a),(&mut second,id_b)]{
                let response=json!({"version":1,"result":{"text":id}}).to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",response.len()).as_bytes()).await.unwrap();
            }
        };
        {
            tokio::pin!(broker);
            let completed=async {tokio::join!(server,worker(wa,"a"),worker(wb,"b"))};
            tokio::time::timeout(Duration::from_secs(5),async {
                tokio::select! {
                    result=&mut broker=>panic!("unexpected broker outcome: {result:?}"),
                    (_,first,second)=completed=>{
                        assert_eq!(first.unwrap()["text"],"a");
                        assert_eq!(second.unwrap()["text"],"b");
                    }
                }
            }).await.unwrap();
        }
        assert!(!catalog.tool_in_flight());
        assert!(known.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dynamic_tool_inputs_reauthorize_cache_and_fence_denied_downloads() {
        use tokio::io::{AsyncReadExt,AsyncWriteExt};
        let now=unix_now().unwrap();
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=controller_url(&format!("http://{}/runner/v1/",listener.local_addr().unwrap())).unwrap();
        let temp=tempfile::tempdir().unwrap();
        let root=temp.path().join("state");
        let store=Store::open(&root).unwrap();
        let session=Session{version:1,registration_id:"registration-a".into(),credential_generation:1,
            token_type:"Bearer".into(),access_token:"access-fixture".into(),refresh_token:"refresh-fixture".into(),
            access_expires_at:now+600,refresh_expires_at:now+3600};
        store.enroll("a",base.as_str(),&session).unwrap();
        let cache=AliasSession::new(Some(session));
        let offer=json!({"version":1,"type":"job_offer","job_key":"job","attempt_id":"attempt","request_sha256":"a".repeat(64),"request_json":"{}"});
        let outbox=crate::controller_probe::ProbeOutbox::open(&root).unwrap();
        outbox.save("a","registration-a",&offer,"lease-fixture",now+120).unwrap();
        let claim=outbox.load("a","registration-a").unwrap().unwrap();
        let content=b"\x89PNG\r\n\x1a\nfixture";
        let digest=ring::digest::digest(&ring::digest::SHA256,content).as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>();
        let manifest=json!({"path":"history/v1/image.png","sha256":digest,"bytes":content.len(),"content_type":"image/png"});
        let mut denied=manifest.clone();denied["path"]=json!("history/v2/image.png");
        let server_manifest=manifest.clone();
        let server=tokio::spawn(async move {
            for (index,endpoint) in ["tools/dispatch","artifact/download","tools/dispatch","tools/dispatch","tools/dispatch","artifact/download","tools/dispatch","tools/dispatch"].into_iter().enumerate() {
                let (mut socket,_)=listener.accept().await.unwrap();
                let mut header=Vec::new();
                while !header.ends_with(b"\r\n\r\n") {let mut one=[0];socket.read_exact(&mut one).await.unwrap();header.push(one[0]);assert!(header.len()<16384);}
                let head=String::from_utf8(header).unwrap().to_ascii_lowercase();
                assert!(head.starts_with(&format!("post /runner/v1/{endpoint} ")));
                assert!(head.contains("authorization: bearer access-fixture"));
                let len=head.lines().find_map(|l|l.strip_prefix("content-length:")).unwrap().trim().parse::<usize>().unwrap();
                let mut bytes=vec![0;len];socket.read_exact(&mut bytes).await.unwrap();
                let body:Value=serde_json::from_slice(&bytes).unwrap();
                if endpoint=="tools/dispatch" {
                    assert_eq!(body["lease_token"],"lease-fixture");
                    assert_eq!(body["registration_id"],"registration-a");
                    assert_eq!(body["payload"]["grant_ref"],"grant");
                } else {
                    assert!(head.contains("x-runner-lease: lease-fixture"));
                    assert!(head.contains("x-runner-attempt: attempt"));
                    assert_eq!(body,if index==1 {server_manifest.clone()} else {denied.clone()});
                }
                let (status,mime,msg)=match index {
                    0|2|6|7=>(200,"application/json",json!({"version":1,"result":{"text":"verified","input_artifacts":[server_manifest]}}).to_string().into_bytes()),
                    1=>(200,"image/png",content.to_vec()),
                    4=>(200,"application/json",json!({"version":1,"result":{"text":"new","input_artifacts":[denied]}}).to_string().into_bytes()),
                    _=>(403,"application/json",b"{}".to_vec()),
                };
                socket.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",msg.len()).as_bytes()).await.unwrap();
                socket.write_all(&msg).await.unwrap();
            }
        });
        let client=Client::new().unwrap();
        let retrieved=temp.path().join("retrieved");
        std::fs::create_dir(&retrieved).unwrap();
        let known=std::sync::Mutex::new(std::collections::HashMap::new());
        let payload=|id:&str|json!({"method":"tool","grant_ref":"grant","params":{"name":"read","call_id":id,"arguments":{}}});
        let native=client.dispatch_tool_inputs(&store,"a",&base,&cache,"registration-a",&claim,payload("call-0"),&retrieved,&known,0,"codex",true,false).await.unwrap();
        assert!(native["text"].as_str().unwrap().contains("/workspace/retrieved/history/v1/image.png"));
        assert!(native.get("input_artifacts").is_none());
        assert_eq!(std::fs::read(retrieved.join("history/v1/image.png")).unwrap(),content);
        let api=client.dispatch_tool_inputs(&store,"a",&base,&cache,"registration-a",&claim,payload("call-1"),&retrieved,&known,0,"openai",false,false).await.unwrap();
        assert_eq!(api["input_artifacts"],json!([manifest]));
        assert!(client.dispatch_tool_inputs(&store,"a",&base,&cache,"registration-a",&claim,payload("call-2"),&retrieved,&known,0,"openai",false,false).await.is_err());
        assert!(client.dispatch_tool_inputs(&store,"a",&base,&cache,"registration-a",&claim,payload("call-3"),&retrieved,&known,0,"openai",false,false).await.is_err());
        assert!(!retrieved.join("history/v2/image.png").exists());
        assert!(client.dispatch_tool_inputs(&store,"a",&base,&cache,"registration-a",&claim,payload("quota"),&retrieved,&known,32*1024*1024,"openai",false,false).await.is_err());
        assert_eq!(known.lock().unwrap().len(),1);
        let before=known.lock().unwrap().clone();
        let unexpected=client.dispatch_tool_inputs(&store,"a",&base,&cache,"registration-a",&claim,payload("unexpected-parallel-input"),&retrieved,&known,0,"codex",true,true).await.unwrap_err();
        assert!(unexpected.to_string().contains("unexpected dynamic input"));
        assert_eq!(*known.lock().unwrap(),before);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn lease_catalog_dispatch_and_credential_use_exact_authenticated_scope() {
        use tokio::io::{AsyncReadExt,AsyncWriteExt};
        let now=unix_now().unwrap();
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base=controller_url(&format!("http://{}/runner/v1/",listener.local_addr().unwrap())).unwrap();
        let temp=tempfile::tempdir().unwrap();
        let root=temp.path().join("state");
        let store=Store::open(&root).unwrap();
        let session=Session{version:1,registration_id:"registration-a".into(),credential_generation:1,
            token_type:"Bearer".into(),access_token:"access-fixture".into(),refresh_token:"refresh-fixture".into(),
            access_expires_at:now+600,refresh_expires_at:now+3600};
        store.enroll("a",base.as_str(),&session).unwrap();
        let cache=AliasSession::new(Some(session));
        let offer=json!({"version":1,"type":"job_offer","job_key":"job","attempt_id":"attempt","request_sha256":"a".repeat(64),"request_json":"{}"});
        let outbox=crate::controller_probe::ProbeOutbox::open(&root).unwrap();
        outbox.save("a","registration-a",&offer,"lease-fixture",now+120).unwrap();
        let claim=outbox.load("a","registration-a").unwrap().unwrap();
        let server=tokio::spawn(async move {
            for (endpoint,payload,response) in [
                ("tools/catalog",json!({"grant_refs":["grant"]}),json!({"version":1,"definitions":[]})),
                ("tools/dispatch",json!({"method":"tool","grant_ref":"grant","params":{"name":"change","call_id":"call","arguments":{}}}),
                    json!({"version":1,"result":{"outcome":"approval_required","approval_ref":"review"}})),
                ("credential/resolve",json!({"credential_ref":"opaque","profile":"profile","driver":"fixture","model":"model"}),
                    json!({"version":1,"credential_ref":"opaque","key":"synthetic-credential","expires_at":now+120})),
            ] {
                let (mut socket,_)=listener.accept().await.unwrap();
                let mut headers=Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    let mut byte=[0u8;1];socket.read_exact(&mut byte).await.unwrap();headers.push(byte[0]);
                    assert!(headers.len()<8192);
                }
                let headers=String::from_utf8(headers).unwrap().to_ascii_lowercase();
                assert!(headers.starts_with(&format!("post /runner/v1/{endpoint} ")));
                assert!(headers.contains("authorization: bearer access-fixture"));
                assert_eq!(headers.contains("x-runner-parallel-read-only: 1"),endpoint=="tools/catalog");
                let n=headers.lines().find_map(|s|s.strip_prefix("content-length: ")).unwrap().parse::<usize>().unwrap();
                let mut bytes=vec![0;n];socket.read_exact(&mut bytes).await.unwrap();
                let value:serde_json::Value=serde_json::from_slice(&bytes).unwrap();
                assert_eq!(value,json!({"version":1,"registration_id":"registration-a","lease_token":"lease-fixture","job_key":"job",
                    "attempt_id":"attempt","request_sha256":"a".repeat(64),"payload":payload}));
                let body=response.to_string();
                socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
            }
            assert!(tokio::time::timeout(Duration::from_millis(100),listener.accept()).await.is_err());
        });
        let client=Client::new().unwrap();
        let c=client.lease_post(&store,"a",&base,&cache,"registration-a",&claim,"tools/catalog",json!({"grant_refs":["grant"]}),true).await.unwrap();
        assert_eq!(c["version"],1);
        let a=client.lease_post(&store,"a",&base,&cache,"registration-a",&claim,"tools/dispatch",json!({"method":"tool","grant_ref":"grant","params":{"name":"change","call_id":"call","arguments":{}}}),false).await.unwrap();
        assert_eq!(a["result"]["approval_ref"],"review");
        let key=client.lease_post(&store,"a",&base,&cache,"registration-a",&claim,"credential/resolve",json!({"credential_ref":"opaque","profile":"profile","driver":"fixture","model":"model"}),false).await.unwrap();
        assert_eq!(key["key"],"synthetic-credential");
        assert!(client.lease_post(&store,"a",&base,&cache,"another-registration",&claim,"tools/catalog",json!({}),true).await.is_err());
        assert!(client.lease_post(&store,"a",&base,&cache,"registration-a",&claim,"../arbitrary",json!({}),false).await.is_err());
        server.await.unwrap();
        for path in std::fs::read_dir(&root).unwrap().flatten() {
            if path.path().is_file() {
                assert!(!std::fs::read_to_string(path.path()).unwrap_or_default().contains("synthetic-credential"));
            }
        }
    }

}

#[cfg(test)]
#[path = "controller/daemon_tests.rs"]
mod daemon_tests;

#[cfg(test)]
#[test]
fn interactive_poll_interval_is_opt_in_and_bounded() {
    let mut config = AliasConfig::default();
    assert_eq!(config.interval_seconds, 15);
    for (seconds, valid) in [(0,false),(1,true),(15,true),(120,true),(121,false)] {
        config.interval_seconds = seconds;
        assert_eq!(config.validate().is_ok(), valid);
    }
}
