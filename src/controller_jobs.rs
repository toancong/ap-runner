//! Durable admission and terminal receipts. This module does not claim or execute jobs.
use crate::state::State;
use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::{Map, Value};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use uuid::Uuid;

const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;
const SAFE_INTEGER: u64 = 9_007_199_254_740_991;
const LOCK: &str = "controller-jobs";

/// Obtain these values from the authenticated local controller binding, not the wire envelope.
/// Credentials and credential-generation counters are not used as durable job identity.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerScope {
    alias: String,
    registration_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incarnation: Option<String>,
}

impl ControllerScope {
    pub fn new(alias: &str, registration_id: &str) -> Result<Self> {
        Self::with_incarnation(alias, registration_id, None)
    }

    /// Current local binding identity. Legacy scopes retain their original
    /// on-disk namespace; replacement registrations cannot see prior records.
    pub fn with_incarnation(alias: &str, registration_id: &str, incarnation: Option<&str>) -> Result<Self> {
        State::validate_id(alias)?;
        ensure!(alias.len() <= 64, "invalid controller alias");
        ensure!(opaque(registration_id), "invalid registration identifier");
        if let Some(value) = incarnation { State::validate_id(value)?; }
        Ok(Self {
            alias: alias.to_owned(),
            registration_id: registration_id.to_owned(),
            incarnation: incarnation.map(str::to_owned),
        })
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct Offer {
    version: u8,
    #[serde(rename = "type")]
    kind: String,
    job_key: String,
    attempt_id: String,
    request_sha256: String,
    request_json: String,
}

/// A stored job and any immutable terminal response. Debug output deliberately omits this data.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct JobRecord {
    scope: ControllerScope,
    id: String,
    offer: Offer,
    receipt: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    acknowledged_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compacted: Option<CompactedReceipt>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CompactedReceipt {
    receipt_id: String,
    receipt_sha256: String,
    outcome: String,
}

impl JobRecord {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn is_compacted(&self) -> bool { self.compacted.is_some() }

    pub fn receipt(&self) -> Option<&Value> {
        self.receipt.as_ref()
    }
}

pub struct JobLedger {
    state: State,
    root: PathBuf,
}

impl JobLedger {
    pub fn open(path: &Path) -> Result<Self> {
        let state = State::open(path)?;
        let root = state.root().join(LOCK);
        {
            match fs::DirBuilder::new().mode(0o700).create(&root) {
                Ok(()) => {
                    File::open(state.root())?.sync_all()?;
                    if let Some(parent) = state.root().parent() {
                        File::open(parent)?.sync_all()?;
                    }
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            let meta = fs::symlink_metadata(&root)?;
            ensure!(
                meta.is_dir()
                    && !meta.file_type().is_symlink()
                    && meta.permissions().mode() & 0o077 == 0,
                "invalid controller job directory"
            );
        }
        Ok(Self { state, root })
    }

    pub fn get(&self, scope: &ControllerScope, key: &str) -> Result<Option<JobRecord>> {
        let path = self.path(scope, key)?;
        let _guard = self.record_lock(&path)?;
        Self::read(&path, scope, key)
    }

    /// Parse untrusted wire bytes without accepting duplicate object keys.
    pub fn accept_wire_offer(&self, scope: &ControllerScope, bytes: &[u8]) -> Result<JobRecord> {
        ensure!(bytes.len() <= MAX_MESSAGE_BYTES, "job offer too large");
        let message = parse_unique(std::str::from_utf8(bytes)?)?;
        self.accept_offer(scope, &message)
    }

    /// Parse a terminal receipt, rejecting duplicates before durable commit.
    pub fn commit_wire_receipt(&self, scope: &ControllerScope, bytes: &[u8]) -> Result<JobRecord> {
        ensure!(bytes.len() <= MAX_MESSAGE_BYTES, "job receipt too large");
        let message = parse_unique(std::str::from_utf8(bytes)?)?;
        self.commit_receipt(scope, &message)
    }

    /// Persist a valid, exact offer before it is acknowledged. A busy ledger may be retried with the same key.
    pub fn accept_offer(&self, scope: &ControllerScope, wire: &Value) -> Result<JobRecord> {
        let offer: Offer =
            serde_json::from_value(wire.clone()).context("invalid job offer shape")?;
        ensure!(
            offer.version == 1 && offer.kind == "job_offer" && opaque(&offer.attempt_id),
            "invalid job offer"
        );
        ensure!(
            offer.request_json.len() <= MAX_MESSAGE_BYTES,
            "job request too large"
        );
        ensure!(
            hex_sha256(offer.request_json.as_bytes()) == offer.request_sha256,
            "job request digest mismatch"
        );
        validate_request(&parse_unique(&offer.request_json)?)?;

        let path = self.path(scope, &offer.job_key)?;
        let _guard = self.record_lock(&path)?;
        if let Some(existing) = Self::read(&path, scope, &offer.job_key)? {
            // A compacted record retains the already validated request digest,
            // attempt and scope, not the potentially sensitive request body.
            let matches = if existing.is_compacted() {
                existing.offer.version == offer.version && existing.offer.kind == offer.kind
                    && existing.offer.attempt_id == offer.attempt_id && existing.offer.request_sha256 == offer.request_sha256
            } else { existing.offer == offer };
            ensure!(matches, "conflicting job offer");
            return Ok(existing);
        }
        // Each record is bounded by the wire size. Keep durable identities
        // indefinitely; avoid both the former 128-job lifetime limit and a
        // full-directory scan on every admission. Operators size/monitor the
        // private state filesystem. Never evict a receipt and replay its job.
        let record = JobRecord {
            scope: scope.clone(),
            id: Uuid::new_v4().to_string(),
            offer,
            receipt: None,
            acknowledged_at: None,
            compacted: None,
        };
        State::write(&path, &record)?;
        Ok(record)
    }

    /// Persist one terminal receipt for the exact authorized registration and attempt.
    /// An identical receipt can be acknowledged again without changing this record.
    pub fn commit_receipt(&self, scope: &ControllerScope, wire: &Value) -> Result<JobRecord> {
        ensure!(
            serde_json::to_vec(wire)?.len() <= MAX_MESSAGE_BYTES,
            "job receipt too large"
        );
        let receipt = validate_receipt(wire)?;
        let key = string(receipt, "job_key")?;
        let path = self.path(scope, key)?;
        let _guard = self.record_lock(&path)?;
        let mut record = Self::read(&path, scope, key)?.context("job offer not recorded")?;
        ensure!(
            record.offer.attempt_id == string(receipt, "attempt_id")?
                && record.offer.request_sha256 == string(receipt, "request_sha256")?,
            "receipt refers to a different attempt or request"
        );
        if let Some(existing) = &record.compacted {
            ensure!(existing.receipt_sha256 == receipt_digest(wire)?, "conflicting terminal job receipt");
            return Ok(record);
        }
        if let Some(existing) = &record.receipt {
            ensure!(existing == wire, "conflicting terminal job receipt");
            return Ok(record);
        }
        // Historical identical receipts remain readable/replayable. New
        // artifact results must correspond to every declared path, not a
        // subset or additional files from the workspace.
        if wire["outcome"] == "completed" {
            let request = parse_unique(&record.offer.request_json)?;
            ensure!(!wire["model"].is_null() || request["provider"]["model"].is_null(), "missing observed model for pinned request");
            if request["output"]["kind"] == "artifacts" {
                let paths = request["output"]["artifact_paths"].as_array().context("missing declared artifacts")?;
                let delivered = wire["result"]["artifacts"].as_array().context("missing delivered artifacts")?;
                let expected = paths.iter().filter_map(Value::as_str).collect::<std::collections::HashSet<_>>();
                let observed = delivered.iter().filter_map(|v| v["path"].as_str()).collect::<std::collections::HashSet<_>>();
                ensure!(expected.len() == paths.len() && observed.len() == delivered.len()
                    && expected == observed, "receipt artifacts differ from declared output");
            } else {
                ensure!(wire["result"].get("artifacts").is_none(), "undeclared artifact receipt");
            }
        }
        record.receipt = Some(wire.clone());
        State::write(&path, &record)?;
        Ok(record)
    }

    /// Persist accepted delivery before removing the durable lease ticket.
    /// A crash between these operations cannot erase evidence or restart work.
    pub fn acknowledge(&self, scope: &ControllerScope, key: &str, receipt_id: &str, now: u64) -> Result<()> {
        let path = self.path(scope, key)?;
        let _guard = self.record_lock(&path)?;
        let mut record = Self::read(&path, scope, key)?.context("job offer not recorded")?;
        let recorded = record.compacted.as_ref().map(|v| v.receipt_id.as_str())
            .or_else(|| record.receipt.as_ref()?.get("receipt_id")?.as_str());
        ensure!(recorded == Some(receipt_id), "acknowledgment does not match durable receipt");
        if record.acknowledged_at.is_none() {
            record.acknowledged_at = Some(now);
            State::write(&path, &record)?;
        }
        Ok(())
    }

    /// Only acknowledged, known results are eligible. Keep their immutable
    /// identity and payload digest indefinitely; never evict unacknowledged
    /// or unknown outcomes or turn a compacted job into a new attempt.
    pub fn compact_record(&self, scope: &ControllerScope, key: &str, now: u64, retention: u64) -> Result<bool> {
        let path = self.path(scope, key)?;
        let _guard = self.record_lock(&path)?;
        let Some(mut record) = Self::read(&path, scope, key)? else { return Ok(false); };
        if record.is_compacted() || !record.acknowledged_at.is_some_and(|at| now.checked_sub(at).is_some_and(|age| age >= retention)) {
            return Ok(false);
        }
        let Some(receipt) = record.receipt.as_ref() else { return Ok(false); };
        let outcome = receipt["outcome"].as_str().context("invalid stored outcome")?;
        if !matches!(outcome, "completed" | "failed" | "cancelled") { return Ok(false); }
        // Approval pauses and uncertain failures are not disposable evidence.
        if receipt["error"]["recovery"] == "unknown" || receipt["error"]["category"] == "outcome_uncertain" { return Ok(false); }
        record.compacted = Some(CompactedReceipt {
            receipt_id: receipt["receipt_id"].as_str().context("missing stored receipt identity")?.into(),
            receipt_sha256: receipt_digest(receipt)?,
            outcome: outcome.into(),
        });
        record.offer.request_json.clear();
        record.receipt = None;
        State::write(&path, &record)?;
        Ok(true)
    }

    pub(crate) fn scan(&self) -> Result<fs::ReadDir> { Ok(fs::read_dir(&self.root)?) }

    /// Small batches allow controller polling to proceed even with very old
    /// ledgers. Scan errors do not remove records or stop unrelated aliases.
    pub(crate) fn compact_entry(&self, entry: fs::DirEntry, now: u64, retention: u64) -> Result<()> {
        let path = entry.path();
        if !entry.file_type()?.is_file() || path.extension().and_then(|v| v.to_str()) != Some("json") { return Ok(()); }
        let record: JobRecord = State::read(&path)?;
        ensure!(self.path(&record.scope, &record.offer.job_key)? == path, "invalid ledger file identity");
        self.compact_record(&record.scope, &record.offer.job_key, now, retention)?;
        Ok(())
    }

    fn record_lock(&self, path: &Path) -> Result<crate::state::StateLock> {
        let key = path.file_stem().and_then(|name| name.to_str()).context("invalid job record path")?;
        // Serialize only this exact record. All operations under the lock
        // are bounded local reads/atomic writes, never a network operation.
        let lock = crate::state::open_private_lock(&self.state.root().join(format!("controller-job-{key}.lock")))?;
        fs2::FileExt::lock_exclusive(&lock)?;
        Ok(crate::state::StateLock(lock))
    }

    fn path(&self, scope: &ControllerScope, key: &str) -> Result<PathBuf> {
        ensure!(opaque(key), "invalid job key");
        let namespace = if let Some(incarnation) = &scope.incarnation {
            serde_json::to_vec(&(&scope.alias, &scope.registration_id, incarnation, key))?
        } else {
            serde_json::to_vec(&(&scope.alias, &scope.registration_id, key))?
        };
        Ok(self.root.join(format!("{}.json", hex_sha256(&namespace))))
    }

    fn read(path: &Path, scope: &ControllerScope, key: &str) -> Result<Option<JobRecord>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => ensure!(
                meta.is_file()
                    && !meta.file_type().is_symlink()
                    && meta.permissions().mode() & 0o077 == 0,
                "invalid controller job file"
            ),
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let record: JobRecord = State::read(path)?;
        ensure!(
            &record.scope == scope
                && record.offer.job_key == key
                && Uuid::parse_str(&record.id).is_ok(),
            "invalid stored job identity"
        );
        ensure!(record.compacted.is_none() || (record.acknowledged_at.is_some()
            && record.receipt.is_none() && record.offer.request_json.is_empty()), "invalid compacted receipt");
        Ok(Some(record))
    }
}

fn receipt_digest(value: &Value) -> Result<String> {
    let mut value = value.clone();
    value.sort_all_objects();
    Ok(hex_sha256(&serde_json::to_vec(&value)?))
}

pub(crate) fn opaque(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
}

fn hex_sha256(input: &[u8]) -> String {
    use std::fmt::Write;
    let mut output = String::with_capacity(64);
    for byte in digest(&SHA256, input).as_ref() {
        write!(&mut output, "{byte:02x}").expect("write digest to String");
    }
    output
}

fn object(value: &Value) -> Result<&Map<String, Value>> {
    value.as_object().context("expected JSON object")
}

fn string<'a>(object: &'a Map<String, Value>, key: &str) -> Result<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .context("missing string field")
}

fn fields(object: &Map<String, Value>, keys: &[&str]) -> Result<()> {
    ensure!(
        object.keys().all(|key| keys.contains(&key.as_str())),
        "unknown object field"
    );
    Ok(())
}

fn path_ok(path: &str) -> bool {
    !path.is_empty()
        && path.chars().count() <= 1024
        && !path
            .bytes()
            .any(|b| b.is_ascii_control() || b"\\:".contains(&b))
        && path.split('/').all(|part| !matches!(part, "" | "." | ".."))
}

fn manifest(value: Option<&Value>) -> Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    let artifacts = value.as_array().context("invalid artifact references")?;
    ensure!(artifacts.len() <= 256, "too many artifacts");
    let mut seen = std::collections::HashSet::new();
    for artifact in artifacts {
        let entry = object(artifact)?;
        fields(entry, &["path", "sha256", "bytes", "content_type"])?;
        ensure!(entry.get("content_type").is_none_or(|v| v.as_str().is_some_and(crate::artifact_transfer::type_ok)), "invalid artifact content type");
        let path = string(entry, "path")?;
        let hash = string(entry, "sha256")?;
        ensure!(
            path_ok(path)
                && seen.insert(path)
                && is_digest(hash)
                && entry
                    .get("bytes")
                    .and_then(Value::as_u64)
                    .is_some_and(|v| v <= SAFE_INTEGER),
            "invalid artifact reference"
        );
    }
    Ok(())
}

fn is_digest(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_request(value: &Value) -> Result<()> {
    let request = object(value)?;
    fields(
        request,
        &[
            "mode",
            "provider",
            "instructions",
            "input",
            "input_artifacts",
            "limits",
            "output",
            "workspace",
            "tool_grant_refs",
            "receipt_details",
        ],
    )?;
    ensure!(request.get("receipt_details").is_none_or(Value::is_boolean),"invalid receipt details opt-in");
    let mode = string(request, "mode")?;
    ensure!(
        matches!(mode, "api_inference" | "cli_inference" | "cli_agent"),
        "unsupported mode"
    );
    ensure!(
        string(request, "input")?.chars().count() <= 1_000_000,
        "job input too long"
    );
    if let Some(instructions) = request.get("instructions") {
        ensure!(
            instructions
                .as_str()
                .is_some_and(|v| v.chars().count() <= 1_000_000),
            "invalid instructions"
        );
    }
    let provider = object(request.get("provider").context("missing provider")?)?;
    fields(provider, &["driver", "model", "resolution"])?;
    let driver = string(provider, "driver")?;
    let model = provider.get("model").context("missing model selection")?;
    let native_default = model.is_null() && matches!(mode, "cli_inference" | "cli_agent") && matches!(driver, "codex" | "claude");
    ensure!(
        opaque(driver) && (native_default || model.as_str().is_some_and(|m| !m.trim().is_empty() && !matches!(m, "*" | "default") && m.chars().count() <= 256)),
        "invalid provider selection"
    );
    let resolution = object(
        provider
            .get("resolution")
            .context("missing provider resolution")?,
    )?;
    fields(resolution, &["type", "ref", "profile"])?;
    let source = string(resolution, "type")?;
    ensure!(
        (source == "local_profile" || (source == "lease_reference" && mode == "api_inference"))
            && opaque(string(resolution, "ref")?)
            && resolution.get("profile").is_none_or(|p|source=="lease_reference" && p.as_str().is_some_and(opaque)),
        "invalid provider reference"
    );

    match request.get("workspace") {
        Some(metadata) if mode == "cli_agent" => {
            let metadata = object(metadata)?;
            fields(metadata, &["ref", "access"])?;
            ensure!(
                opaque(string(metadata, "ref")?)
                    && matches!(string(metadata, "access")?, "read_only" | "read_write"),
                "invalid workspace grant"
            );
        }
        None if mode != "cli_agent" => {}
        _ => anyhow::bail!("workspace is restricted to explicit CLI agent mode"),
    }
    if let Some(grants) = request.get("tool_grant_refs") {
        let grants = grants.as_array().context("invalid tool grant references")?;
        let mut seen = std::collections::HashSet::new();
        ensure!(
            grants.len() <= 256
                && grants
                    .iter()
                    .all(|v| v.as_str().is_some_and(|s| opaque(s) && seen.insert(s))),
            "invalid tool grant reference"
        );
    }
    let limits = object(request.get("limits").context("missing limits")?)?;
    fields(limits, &["timeout_ms", "max_steps", "max_output_tokens"])?;
    ensure!(
        limits
            .get("timeout_ms")
            .and_then(Value::as_u64)
            .is_some_and(|n| (1..=21_600_000).contains(&n)),
        "invalid timeout limit"
    );
    for (name, max) in [("max_steps", 100), ("max_output_tokens", 10_000_000)] {
        if let Some(value) = limits.get(name) {
            ensure!(
                value.as_u64().is_some_and(|n| (1..=max).contains(&n)),
                "invalid execution limit"
            );
        }
    }
    let output = object(request.get("output").context("missing output contract")?)?;
    match string(output, "kind")? {
        "text" => fields(output, &["kind"])?,
        "json" => {
            fields(output, &["kind", "json_schema"])?;
            object(output.get("json_schema").context("missing output schema")?)?;
        }
        "artifacts" if mode != "cli_inference" => {
            fields(output, &["kind", "artifact_paths"])?;
            let paths = output
                .get("artifact_paths")
                .and_then(Value::as_array)
                .context("invalid output paths")?;
            let mut seen = std::collections::HashSet::new();
            ensure!(
                (1..=256).contains(&paths.len())
                    && paths
                        .iter()
                        .all(|v| v.as_str().is_some_and(|s| path_ok(s) && seen.insert(s))),
                "invalid artifact output path"
            );
        }
        _ => anyhow::bail!("unsupported output contract for execution mode"),
    }
    manifest(request.get("input_artifacts"))?;
    Ok(())
}

fn validate_receipt(value: &Value) -> Result<&Map<String, Value>> {
    let receipt = object(value)?;
    fields(
        receipt,
        &[
            "version",
            "type",
            "job_key",
            "attempt_id",
            "request_sha256",
            "receipt_id",
            "outcome",
            "provider_driver",
            "model",
            "duration_ms",
            "exit_code",
            "usage",
            "result",
            "error",
            "approval_ref",
        ],
    )?;
    ensure!(
        receipt.get("version").and_then(Value::as_u64) == Some(1)
            && string(receipt, "type")? == "job_receipt",
        "invalid job receipt"
    );
    for key in ["job_key", "attempt_id", "receipt_id"] {
        ensure!(opaque(string(receipt, key)?), "invalid receipt key");
    }
    ensure!(
        is_digest(string(receipt, "request_sha256")?),
        "invalid receipt digest"
    );
    let outcome = string(receipt, "outcome")?;
    let result = receipt.get("result");
    let error = receipt.get("error");
    let approval = receipt.get("approval_ref");
    match outcome {
        "completed" if error.is_none() && approval.is_none() => {
            let result = object(result.context("missing receipt result")?)?;
            fields(result, &["text", "json_value", "artifacts"])?;
            ensure!(
                !result.is_empty()
                    && opaque(string(receipt, "provider_driver")?)
                    && receipt.contains_key("model"),
                "invalid successful result"
            );
            ensure!(
                result.get("text").is_none_or(|v| v.is_string()),
                "invalid result text"
            );
            manifest(result.get("artifacts"))?;
        }
        "failed" | "unknown" if result.is_none() && approval.is_none() => {
            let error = object(error.context("missing receipt error")?)?;
            fields(
                error,
                &[
                    "code",
                    "category",
                    "recovery",
                    "retry_at",
                    "http_status",
                    "model_step",
                ],
            )?;
            let category = string(error, "category")?;
            let recovery = string(error, "recovery")?;
            ensure!(
                opaque(string(error, "code")?)
                    && matches!(
                        category,
                        "quota_exhausted"
                            | "rate_limited"
                            | "auth"
                            | "validation"
                            | "permission"
                            | "timeout"
                            | "provider"
                            | "runtime"
                            | "transport"
                            | "outcome_uncertain"
                    )
                    && matches!(
                        recovery,
                        "never" | "operator_action" | "after_reset" | "retry_safe" | "unknown"
                    ),
                "invalid receipt error"
            );
            for (name, min, max) in [
                ("retry_at", 1, SAFE_INTEGER),
                ("http_status", 100, 599),
                ("model_step", 1, 100),
            ] {
                if let Some(value) = error.get(name) {
                    ensure!(
                        value.as_u64().is_some_and(|n| (min..=max).contains(&n)),
                        "invalid receipt error detail"
                    );
                }
            }
            ensure!(
                (outcome == "unknown") == (category == "outcome_uncertain")
                    && (outcome != "unknown" || matches!(recovery, "unknown" | "operator_action")),
                "invalid uncertain outcome"
            );
        }
        "approval_required" if result.is_none() && error.is_none() => {
            ensure!(
                opaque(string(receipt, "approval_ref")?),
                "invalid approval reference"
            );
        }
        "cancelled" if result.is_none() && error.is_none() && approval.is_none() => {}
        _ => anyhow::bail!("contradictory receipt outcome"),
    }
    if let Some(value)=receipt.get("exit_code") {
        ensure!(value.as_u64().is_some_and(|v|v<=255),"invalid observed exit code");
    }
    if let Some(value) = receipt.get("provider_driver") {
        ensure!(
            value.as_str().is_some_and(opaque),
            "invalid receipt provider"
        );
    }
    if let Some(value) = receipt.get("model") {
        ensure!(
            value.is_null() || value.as_str().is_some_and(|s| !s.is_empty() && s.chars().count() <= 256 && !matches!(s, "*" | "default")),
            "invalid receipt model"
        );
    }
    if let Some(value) = receipt.get("duration_ms") {
        ensure!(
            value.as_u64().is_some_and(|n| n <= SAFE_INTEGER),
            "invalid receipt duration"
        );
    }
    if let Some(usage) = receipt.get("usage") {
        let usage = object(usage)?;
        fields(
            usage,
            &[
                "scope",
                "input_tokens",
                "cached_input_tokens",
                "cache_write_input_tokens",
                "uncached_input_tokens",
                "output_tokens",
                "reasoning_tokens",
            ],
        )?;
        ensure!(
            string(usage, "scope")? == "attempt_total"
                && usage.iter().all(|(key, value)| key == "scope"
                    || value.as_u64().is_some_and(|n| n <= SAFE_INTEGER)),
            "invalid terminal usage"
        );
    }
    Ok(receipt)
}

struct UniqueValue(Value);

impl<'de> Deserialize<'de> for UniqueValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct NoDuplicateKeys;
        impl<'de> de::Visitor<'de> for NoDuplicateKeys {
            type Value = UniqueValue;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("JSON without duplicate object keys")
            }
            fn visit_bool<E: de::Error>(self, v: bool) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Bool(v)))
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_f64<E: de::Error>(self, v: f64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Number(
                    serde_json::Number::from_f64(v)
                        .ok_or_else(|| E::custom("invalid JSON number"))?,
                )))
            }
            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(Value::Null))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> std::result::Result<Self::Value, E> {
                Ok(UniqueValue(v.into()))
            }
            fn visit_seq<A: de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueValue(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueValue(Value::Array(values)))
            }
            fn visit_map<A: de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Map::new();
                while let Some((key, UniqueValue(value))) =
                    map.next_entry::<String, UniqueValue>()?
                {
                    if values.insert(key, value).is_some() {
                        return Err(de::Error::custom("duplicate JSON object key"));
                    }
                }
                Ok(UniqueValue(Value::Object(values)))
            }
        }
        deserializer.deserialize_any(NoDuplicateKeys)
    }
}

pub(crate) fn parse_unique(payload: &str) -> Result<Value> {
    let UniqueValue(value) = serde_json::from_str(payload)?;
    Ok(value)
}
