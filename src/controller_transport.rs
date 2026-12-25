//! Bounded wire DTOs for polling, renewing a lease, and returning a receipt.
//! These DTOs neither acquire authorization nor execute work.
use crate::controller_jobs::parse_unique;
use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize, de::DeserializeOwned};
use serde_json::Value;

pub const POLL_PATH: &str = "poll";
pub const RENEW_PATH: &str = "renew";
pub const RECEIPT_PATH: &str = "receipt";
pub const MAX_TRANSPORT_BYTES: usize = 16 * 1024 * 1024;
const MAX_EXECUTION_BYTES: usize = 4 * 1024 * 1024;
const MAX_SMALL_BODY_BYTES: usize = 4 * 1024;
const MAX_RENEW_BODY_BYTES: usize = 8 * 1024;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PollRequest {
    pub version: u8,
    pub registration_id: String,
    #[serde(default, deserialize_with = "present_profiles", skip_serializing_if = "Option::is_none")]
    pub profiles: Option<Vec<crate::controller::OwnedPolicy>>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PollResponse {
    pub version: u8,
    #[serde(deserialize_with = "present_claim")]
    pub claim: Option<Claim>,
}

fn present_profiles<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<Vec<crate::controller::OwnedPolicy>>, D::Error> {
    Vec::<crate::controller::OwnedPolicy>::deserialize(de).map(Some)
}

fn present_claim<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<Claim>, D::Error> {
    Option::<Claim>::deserialize(de)
}

/// The lease proof is sensitive. Never use the serialized DTO in logs.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub offer: Value,
    pub lease_token: String,
    pub lease_expires_at: u64,
}

/// Requires an active bearer session in the HTTP header in addition to this lease proof.
/// An expired proof can replay a receipt only if the controller already committed that exact receipt.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptRequest {
    pub version: u8,
    pub registration_id: String,
    pub lease_token: String,
    pub receipt: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ReceiptAck {
    pub version: u8,
    pub accepted: bool,
}

/// Lease renewal uses the same sensitive proof and presented revision on a retry.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RenewRequest {
    pub version: u8,
    pub registration_id: String,
    pub lease_token: String,
    pub job_key: String,
    pub attempt_id: String,
    pub request_sha256: String,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LeaseAction {
    Continue,
    Cancel,
    Fence,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LeaseControl {
    pub version: u8,
    #[serde(rename = "type")]
    pub kind: String,
    pub job_key: String,
    pub attempt_id: String,
    pub request_sha256: String,
    pub revision: u64,
    pub action: LeaseAction,
    // Absence is permitted for stop actions; explicit null is never a timestamp.
    #[serde(
        default,
        deserialize_with = "present_expiry",
        skip_serializing_if = "Option::is_none"
    )]
    pub lease_expires_at: Option<u64>,
}

fn present_expiry<'de, D: Deserializer<'de>>(de: D) -> std::result::Result<Option<u64>, D::Error> {
    u64::deserialize(de).map(Some)
}

impl RenewRequest {
    pub fn new(
        registration_id: &str,
        lease_token: &str,
        offer: &Value,
        revision: u64,
    ) -> Result<Self> {
        execution_identity(offer, "job_offer")?;
        let message = Self {
            version: 1,
            registration_id: registration_id.into(),
            lease_token: lease_token.into(),
            job_key: copied_identity(offer, "job_key")?,
            attempt_id: copied_identity(offer, "attempt_id")?,
            request_sha256: copied_identity(offer, "request_sha256")?,
            revision,
        };
        message.validate()?;
        Ok(message)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let message: Self = decode(bytes, MAX_RENEW_BODY_BYTES)?;
        message.validate()?;
        Ok(message)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1
                && registration(&self.registration_id)
                && lease(&self.lease_token)
                && opaque(&self.job_key)
                && opaque(&self.attempt_id)
                && valid_digest(&self.request_sha256)
                && self.revision < MAX_SAFE_INTEGER,
            "invalid lease renewal request"
        );
        Ok(())
    }
}

impl LeaseControl {
    /// Accept only the next revision for the supplied offer, at the caller's current Unix second.
    /// Reject unknown action or expiry. This does not advance persisted state or implement fencing.
    pub fn decode(bytes: &[u8], offer: &Value, presented_revision: u64, now: u64) -> Result<Self> {
        let message: Self = decode(bytes, MAX_SMALL_BODY_BYTES)?;
        message.validate(offer, presented_revision, now)?;
        Ok(message)
    }

    pub fn validate(&self, offer: &Value, presented_revision: u64, now: u64) -> Result<()> {
        execution_identity(offer, "job_offer")?;
        ensure!(
            self.version == 1
                && self.kind == "job_control"
                && offer["job_key"].as_str() == Some(&self.job_key)
                && offer["attempt_id"].as_str() == Some(&self.attempt_id)
                && offer["request_sha256"].as_str() == Some(&self.request_sha256),
            "lease control correlation mismatch"
        );
        ensure!(
            self.revision <= MAX_SAFE_INTEGER
                && presented_revision.checked_add(1) == Some(self.revision),
            "lease control revision did not advance exactly once"
        );
        match self.action {
            LeaseAction::Continue => ensure!(
                self.lease_expires_at
                    .is_some_and(|expiry| expiry > now && expiry <= MAX_SAFE_INTEGER),
                "continued lease expired or invalid"
            ),
            LeaseAction::Cancel | LeaseAction::Fence => ensure!(
                self.lease_expires_at.is_none(),
                "stop action cannot grant a lease"
            ),
        }
        Ok(())
    }
}

fn copied_identity(offer: &Value, key: &str) -> Result<String> {
    offer
        .get(key)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow::anyhow!("missing execution correlation field"))
}

impl PollRequest {
    pub fn new(registration_id: &str) -> Result<Self> {
        let message = Self {
            version: 1,
            registration_id: registration_id.into(),
            profiles: None,
        };
        message.validate()?;
        Ok(message)
    }

    pub fn scoped(registration_id: &str, profiles: Vec<crate::controller::OwnedPolicy>) -> Result<Self> {
        let mut message = Self::new(registration_id)?;
        message.profiles = Some(profiles);
        message.validate()?;
        Ok(message)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let message: Self = decode(bytes, 64 * 1024)?;
        message.validate()?;
        Ok(message)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && registration(&self.registration_id),
            "invalid poll request"
        );
        if let Some(profiles) = &self.profiles {
            ensure!(!profiles.is_empty(), "empty scoped poll");
            crate::controller::AliasConfig { profiles: profiles.clone(), ..Default::default() }.validate()?;
        }
        Ok(())
    }
}

impl PollResponse {
    /// The caller provides current Unix seconds; equal timestamps are already expired.
    pub fn decode(bytes: &[u8], now: u64) -> Result<Self> {
        let message: Self = decode(bytes, MAX_TRANSPORT_BYTES)?;
        message.validate(now)?;
        Ok(message)
    }

    pub fn validate(&self, now: u64) -> Result<()> {
        ensure!(self.version == 1, "invalid poll response version");
        if let Some(claim) = &self.claim {
            claim.validate(now)?;
        }
        Ok(())
    }
}

impl Claim {
    pub fn validate(&self, now: u64) -> Result<()> {
        ensure!(lease(&self.lease_token), "invalid claim lease proof");
        ensure!(
            self.lease_expires_at > now && self.lease_expires_at <= MAX_SAFE_INTEGER,
            "claim lease expired or invalid"
        );
        execution_identity(&self.offer, "job_offer")?;
        let request = self.offer.get("request_json").and_then(Value::as_str);
        ensure!(
            self.offer.as_object().is_some_and(|v| v.len() == 6)
                && request.is_some_and(|v| (2..=MAX_EXECUTION_BYTES).contains(&v.len())),
            "invalid job offer envelope"
        );
        Ok(())
    }
}

impl ReceiptRequest {
    pub fn new(registration_id: &str, lease_token: &str, receipt: Value) -> Result<Self> {
        let message = Self {
            version: 1,
            registration_id: registration_id.into(),
            lease_token: lease_token.into(),
            receipt,
        };
        message.validate()?;
        Ok(message)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let message: Self = decode(bytes, MAX_TRANSPORT_BYTES)?;
        message.validate()?;
        Ok(message)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && registration(&self.registration_id) && lease(&self.lease_token),
            "invalid receipt transport proof"
        );
        execution_identity(&self.receipt, "job_receipt")?;
        ensure!(
            self.receipt
                .get("receipt_id")
                .and_then(Value::as_str)
                .is_some_and(opaque)
                && self
                    .receipt
                    .get("outcome")
                    .and_then(Value::as_str)
                    .is_some_and(|v| matches!(
                        v,
                        "completed" | "failed" | "cancelled" | "approval_required" | "unknown"
                    ))
                && serde_json::to_vec(&self.receipt)?.len() <= MAX_EXECUTION_BYTES,
            "invalid job receipt envelope"
        );
        // Authentication, exact receipt semantics and expiry require application/ledger state.
        Ok(())
    }
}

impl ReceiptAck {
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let message: Self = decode(bytes, MAX_SMALL_BODY_BYTES)?;
        message.validate()?;
        Ok(message)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.version == 1 && self.accepted,
            "receipt not acknowledged"
        );
        Ok(())
    }
}

fn decode<T: DeserializeOwned>(bytes: &[u8], limit: usize) -> Result<T> {
    ensure!(
        !bytes.is_empty() && bytes.len() <= limit,
        "invalid transport body size"
    );
    // Replace parser diagnostics so untrusted response content and credentials cannot enter errors.
    let invalid = |_| anyhow::anyhow!("invalid controller transport JSON");
    let text = std::str::from_utf8(bytes).map_err(invalid)?;
    let parsed =
        parse_unique(text).map_err(|_| anyhow::anyhow!("invalid controller transport JSON"))?;
    serde_json::from_value(parsed)
        .map_err(|_| anyhow::anyhow!("invalid controller transport shape"))
}

fn registration(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn lease(value: &str) -> bool {
    (1..=4096).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~+/=-".contains(&b))
}

fn opaque(value: &str) -> bool {
    value.len() <= 128
        && value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._~-".contains(&b))
}

fn execution_identity(value: &Value, kind: &str) -> Result<()> {
    let id = |name| value.get(name).and_then(Value::as_str).is_some_and(opaque);
    let hash = value
        .get("request_sha256")
        .and_then(Value::as_str)
        .is_some_and(valid_digest);
    ensure!(
        value.get("version").and_then(Value::as_u64) == Some(1)
            && value.get("type").and_then(Value::as_str) == Some(kind)
            && id("job_key")
            && id("attempt_id")
            && hash,
        "invalid execution correlation fields"
    );
    Ok(())
}

fn valid_digest(hash: &str) -> bool {
    hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
