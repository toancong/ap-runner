use ap_runner::controller_transport::{PollRequest, PollResponse, ReceiptAck, ReceiptRequest};
use serde_json::{Value, json};

const NOW: u64 = 1_810_000_299;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../contracts/v1/transport-fixtures.json")).unwrap()
}

fn wire(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[test]
fn poll_requires_explicit_claim_and_checks_lease_window() {
    let v = fixtures();
    let req = PollRequest::new("test-registration-a").unwrap();
    assert_eq!(
        serde_json::to_value(&req).unwrap(),
        v["valid"]["poll_request"]
    );
    assert_eq!(
        PollRequest::decode(&wire(&v["valid"]["poll_request"]))
            .unwrap()
            .registration_id,
        "test-registration-a"
    );

    assert!(
        PollResponse::decode(&wire(&v["valid"]["no_claim"]), NOW)
            .unwrap()
            .claim
            .is_none()
    );
    let claimed = wire(&v["valid"]["claimed"]);
    let claim = PollResponse::decode(&claimed, NOW).unwrap().claim.unwrap();
    assert_eq!(claim.lease_expires_at, NOW + 1);
    assert_eq!(claim.offer["type"], "job_offer");
    assert!(PollResponse::decode(&claimed, NOW + 1).is_err());
    assert!(PollResponse::decode(b"{\"version\":1}", NOW).is_err());
}

#[test]
fn terminal_receipt_dto_keeps_proof_but_does_not_apply_expiry() {
    let v = fixtures();
    let body = &v["valid"]["receipt_request"];
    let receipt = ReceiptRequest::new(
        "test-registration-a",
        "fixture-lease-a",
        body["receipt"].clone(),
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&receipt).unwrap(), *body);
    assert!(ReceiptRequest::decode(&wire(body)).is_ok());
    assert!(
        ReceiptAck::decode(&wire(&v["valid"]["receipt_ack"]))
            .unwrap()
            .accepted
    );
    assert!(ReceiptAck::decode(b"{\"version\":1,\"accepted\":false}").is_err());
}

#[test]
fn unsupported_versions_and_malformed_secret_shapes_fail_without_echo() {
    let v = fixtures();
    let mut bad = v["valid"]["claimed"].clone();
    bad["claim"]["lease_token"] = json!("fixture fail canary");
    let error = PollResponse::decode(&wire(&bad), NOW)
        .err()
        .unwrap()
        .to_string();
    assert!(!error.contains("fixture fail canary"));
    bad = v["valid"]["claimed"].clone();
    bad["claim"]["offer"]["request_sha256"] = json!("invalid");
    assert!(PollResponse::decode(&wire(&bad), NOW).is_err());
    assert!(
        PollRequest::decode(b"{\"version\":2,\"registration_id\":\"test-registration-a\"}")
            .is_err()
    );
    assert!(ReceiptAck::decode(&vec![b' '; 16 * 1024 * 1024 + 1]).is_err());
}

#[test]
fn duplicate_wire_fields_are_rejected_before_dispatch() {
    let v = fixtures();
    let offer = v["valid"]["claimed"]["claim"]["offer"].to_string();
    let dup_offer = offer.replacen('{', "{\"attempt_id\":\"stale-attempt\",", 1);
    let raw = format!(
        "{{\"version\":1,\"claim\":{{\"lease_token\":\"fixture-lease-a\",\"lease_expires_at\":{},\"offer\":{dup_offer}}}}}",
        NOW + 1
    );
    assert!(PollResponse::decode(raw.as_bytes(), NOW).is_err());
    assert!(ReceiptAck::decode(br#"{"version":1,"version":1,"accepted":true}"#).is_err());
}

#[test]
fn scoped_poll_can_carry_only_explicit_admitted_profile_models() {
    use ap_runner::controller_transport::PollRequest;
    let payload = br#"{"version":1,"registration_id":"reg","profiles":[{"profile":"local","driver":"codex","model":"*"}]}"#;
    let request = PollRequest::decode(payload).unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap()["profiles"][0]["profile"], "local");
    assert!(PollRequest::decode(br#"{"version":1,"registration_id":"reg","profiles":[]}"#).is_err());
    assert!(PollRequest::decode(br#"{"version":1,"registration_id":"reg","profiles":[{"profile":"../escape","driver":"codex","model":"*"}]}"#).is_err());
}
