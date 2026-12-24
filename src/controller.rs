//! Durable identity for one Runner process attached to independent application controllers.
use crate::state::State;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::fmt;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;
use uuid::Uuid;

pub const VERSION: u8 = 1;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// A confidential session sent by the controller. Do not log or forward it to workers.
#[derive(Deserialize)]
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

fn validate_transport_url(url: &Url) -> Result<()> {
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

    fn locked(&self, alias: &str) -> Result<(File, PathBuf)> {
        let key = Self::key(alias)?;
        let lock = self.state.lock(&key)?;
        Ok((lock, self.state.root().join(format!("{key}.json"))))
    }

    /// Install an initial, controller-issued session. Never replace an alias implicitly.
    pub fn enroll(&self, alias: &str, base: &str, session: &Session) -> Result<()> {
        let (_guard, path) = self.locked(alias)?;
        let base = controller_url(base)?;
        ensure!(!path.try_exists()?, "controller alias already enrolled");
        Self::save_enrollment(&path, base, session)
    }

    fn save_enrollment(path: &Path, base: Url, session: &Session) -> Result<()> {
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
                && response.credential_generation > binding.credential_generation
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
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeartbeatAck {
    version: u8,
    registration_id: String,
    pub poll_after_seconds: u16,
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
pub struct Client(reqwest::Client);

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
        ))
    }

    /// Enroll without keeping the one-use token on disk.
    pub async fn enroll(
        &self,
        store: &Store,
        alias: &str,
        base: &str,
        token: &str,
    ) -> Result<Session> {
        let url = controller_url(base)?;
        ensure!(valid_secret(token), "invalid enrollment token");
        let (_guard, path) = store.locked(alias)?;
        ensure!(!path.try_exists()?, "controller alias already enrolled");
        let session: Session = self
            .post(
                url.join("enroll")?,
                &serde_json::json!({
                    "version": VERSION, "enrollment_token": token,
                }),
                None,
            )
            .await?;
        Self::verify_session(&session)?;
        Store::save_enrollment(&path, url, &session)?;
        Ok(session)
    }

    /// On transport failure, the next invocation sends the same pending request identity.
    pub async fn refresh(&self, store: &Store, alias: &str) -> Result<Session> {
        let request = store.begin_refresh(alias)?;
        let url = controller_url(&request.controller_url)?.join("session")?;
        let session: Session = self.post(url, &request, None).await?;
        Self::verify_session(&session)?;
        store.finish_refresh(alias, &request, &session)?;
        Ok(session)
    }

    /// Send a zero-capacity heartbeat; never claims discovery or execution readiness.
    pub async fn registration_heartbeat(&self, store: &Store, alias: &str) -> Result<HeartbeatAck> {
        let session = self.refresh(store, alias).await?;
        let (_guard, path) = store.locked(alias)?;
        let binding: Binding = State::read(&path)?;
        ensure!(
            binding.registration_id == session.registration_id
                && binding.credential_generation == session.credential_generation,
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
        let _single = store.state.lock(&format!("probe-run-{alias}"))?;
        let session = self.refresh(store, alias).await?;
        let base = {
            let (_guard, path) = store.locked(alias)?;
            let binding: Binding = State::read(&path)?;
            ensure!(
                binding.registration_id == session.registration_id
                    && binding.credential_generation == session.credential_generation,
                "controller binding changed before poll"
            );
            controller_url(&binding.controller_url)?
        };
        let outbox = ProbeOutbox::open(store.state.root())?;
        let claim = if let Some(pending) = outbox.load(alias, &session.registration_id)? {
            pending
        } else {
            // Do not start a fresh poll once a drain signal was observed.
            // A poll already issued must finish so its claim can be settled.
            if draining.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
                return Ok(false);
            }
            let poll = PollRequest::new(&session.registration_id)?;
            let reply = self
                .post_bytes(
                    base.join(POLL_PATH)?,
                    &poll,
                    Some(&session.access_token),
                    if json_output { 256 * 1024 } else { 16 * 1024 },
                )
                .await?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
            let Some(claim) = PollResponse::decode(&reply, now)?.claim else {
                return Ok(false);
            };
            outbox.save(
                alias,
                &session.registration_id,
                &claim.offer,
                &claim.lease_token,
                claim.lease_expires_at,
            )?;
            outbox
                .load(alias, &session.registration_id)?
                .context("missing saved probe claim")?
        };
        let scope = ControllerScope::new(alias, &session.registration_id)?;
        let ledger = JobLedger::open(store.state.root())?;
        let record = ledger.accept_offer(&scope, &claim.offer)?;
        let registration = session.registration_id.clone();
        let session = tokio::sync::Mutex::new(session);
        let durable = if record.receipt().is_some() {
            record
        } else {
            let request = crate::controller_jobs::parse_unique(
                claim.offer["request_json"]
                    .as_str()
                    .context("missing durable request")?,
            )?;
            ensure!(
                request["output"]["kind"] == if json_output { "json" } else { "text" },
                "pending job requires a different controller command"
            );
            let receipt = if has_probe_start(store.state.root(), record.id())? {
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
                let original_remaining = claim
                    .lease_expires_at
                    .saturating_sub(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs());
                let active_lease = if json_output {
                    let renewal = tokio::time::timeout(
                        Duration::from_secs(original_remaining),
                        self.renew_active_lease(
                            store, alias, &base,
                            &session,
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
                        LeaseUpdate::Stop => {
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
                let prepared = crate::controller_probe::select_policy(policies, &request)
                    .context("no operator-approved profile, driver and model")
                    .and_then(|policy| {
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
                                if request["mode"] == "cli_agent" {
                                    crate::cli_agent::execute(store.state.root(), &job, policy.driver, &request["output"]["json_schema"]).await
                                } else if policy.cli_driver() {
                                    crate::cli_inference::execute(
                                        store.state.root(), &job, policy.driver,
                                        &request["output"]["json_schema"],
                                    ).await
                                } else {
                                    execute_once(store.state.root(), &job, policy.driver).await
                                }
                            };
                            let supervised = attempt(Duration::from_secs(job.timeout), async {
                                if let Some((revision, remaining)) = active_lease {
                                    supervise(work, revision, remaining, Duration::from_secs(10), |last| {
                                        self.renew_active_lease(store, alias, &base, &session, &claim, last)
                                    }).await
                                } else {
                                    GuardState::Finished(work.await)
                                }
                            }).await;
                            let execution = match supervised {
                                GuardState::Finished(result) => result,
                                GuardState::Uncertain => Err(anyhow::anyhow!("lease or provider outcome uncertain")),
                                GuardState::Stopped => {
                                    let fenced = error_receipt(&claim.offer, "unknown", "controller_fenced", "outcome_uncertain", "unknown");
                                    ledger.commit_receipt(&scope, &fenced)?;
                                    outbox.clear(alias)?;
                                    anyhow::bail!("controller fenced the running claim");
                                }
                            };
                            match execution {
                                Ok(response) if response["agent_error"] == "managed_agent_unavailable" =>
                                    error_receipt(&claim.offer, "failed", "managed_agent_unavailable", "runtime", "operator_action"),
                                Ok(response) if response["agent_error"] == "invalid_workspace_result" =>
                                    error_receipt(&claim.offer, "failed", "invalid_workspace_result", "validation", "operator_action"),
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
                                Err(_) => error_receipt(
                                    &claim.offer,
                                    "unknown",
                                    "worker_outcome_uncertain",
                                    "outcome_uncertain",
                                    "unknown",
                                ),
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
            ledger.commit_receipt(&scope, &receipt)?
        };
        let receipt = durable
            .receipt()
            .context("missing durable probe receipt")?
            .clone();
        let receipt_id = receipt["receipt_id"].as_str().context("missing receipt ID")?.to_owned();
        let mut session = session.into_inner();
        self.refresh_if_due(store, alias, &base, &mut session).await?;
        let body = ReceiptRequest::new(&registration, &claim.lease_token, receipt)?;
        let ack = match self.post_bytes(base.join(RECEIPT_PATH)?, &body, Some(&session.access_token), 4096).await {
            Ok(ack) => ack,
            Err(error) => {
                if let Some(ControllerError::Rejected(status @ (409 | 410))) = error.downcast_ref::<ControllerError>() {
                    // Exact replay of an uncommitted expired or conflicting
                    // receipt is non-retryable. Retain local receipt evidence;
                    // never report it as accepted or execute its job again.
                    outbox.reject(alias, durable.id(), &receipt_id, *status)?;
                    eprintln!("Controller rejected receipt (HTTP {status}); local delivery disposition retained for reconciliation.");
                    return Ok(false);
                }
                return Err(error);
            }
        };
        ReceiptAck::decode(&ack)?;
        outbox.clear(alias)?;
        Ok(true)
    }

    /// Rotate before expiry without changing the registration or lease identity.
    async fn refresh_if_due(&self, store: &Store, alias: &str, base: &Url, session: &mut Session) -> Result<()> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        if session.access_expires_at <= now.saturating_add(30) {
            // Do not use an alias that was removed/re-enrolled at another
            // controller or with a different registration during this claim.
            let check = |generation: Option<u64>| -> Result<()> {
                let (_lock, path) = store.locked(alias)?;
                let binding: Binding = State::read(&path)?;
                ensure!(controller_url(&binding.controller_url)? == *base
                    && binding.registration_id == session.registration_id
                    && generation.is_none_or(|g| binding.credential_generation == g),
                    "controller binding changed during execution");
                Ok(())
            };
            check(None)?;
            let next = self.refresh(store, alias).await?;
            ensure!(next.registration_id == session.registration_id, "registration changed during execution");
            check(Some(next.credential_generation))?;
            *session = next;
        }
        Ok(())
    }

    async fn renew_active_lease(&self, store: &Store, alias: &str, base: &Url,
        session: &tokio::sync::Mutex<Session>, claim: &crate::controller_probe::PendingProbe, previous: u64)
        -> crate::controller_guard::LeaseUpdate {
        let mut session = session.lock().await;
        if self.refresh_if_due(store, alias, base, &mut session).await.is_err() {
            return crate::controller_guard::LeaseUpdate::Unavailable;
        }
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
                LeaseAction::Cancel | LeaseAction::Fence => LeaseUpdate::Stop,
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
        &self,
        endpoint: Url,
        body: &T,
        access: Option<&str>,
        max_body: usize,
    ) -> Result<Vec<u8>> {
        // Recheck every final endpoint before attaching credentials.
        validate_transport_url(&endpoint)?;
        let mut request = self
            .0
            .post(endpoint)
            .header("Accept", "application/json")
            .json(body);
        if let Some(access) = access {
            request = request.bearer_auth(access);
        }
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
        let session = tokio::sync::Mutex::new(old);
        let result = client.renew_active_lease(&store,"test", &base, &session, &claim,0).await;
        assert!(matches!(result, crate::controller_guard::LeaseUpdate::Continue {revision:1,..}));
        assert_eq!(session.into_inner().credential_generation, 2);
        server.await.unwrap();
        assert_eq!(store.begin_refresh("test").unwrap().refresh_token,"fixture-new-refresh");
    }


    #[tokio::test]
    async fn renewal_refuses_alias_rebound_to_another_controller_even_with_same_registration() {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        let temp = tempfile::tempdir().unwrap();
        let store = Store::open(&temp.path().join("private")).unwrap();
        let mut old = Session { version:1, registration_id:"registration-a".into(), credential_generation:1,
            token_type:"Bearer".into(), access_token:"fixture-old-access".into(), refresh_token:"fixture-old-refresh".into(),
            access_expires_at:now+10, refresh_expires_at:now+3600 };
        // The current alias belongs to another origin; no refresh request may
        // be issued or new credentials attached to the old claim's origin.
        store.enroll("test", "http://127.0.0.1:23457/runner/v1/", &old).unwrap();
        let client = Client::new().unwrap();
        let previous = controller_url("http://127.0.0.1:23456/runner/v1/").unwrap();
        let error = client.refresh_if_due(&store,"test",&previous,&mut old).await.unwrap_err();
        assert!(error.to_string().contains("controller binding changed"));
        let (_guard, path) = store.locked("test").unwrap();
        let binding: Binding = State::read(&path).unwrap();
        assert!(binding.pending.is_none());
    }

}
