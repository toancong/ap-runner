use ap_runner::controller_transport::{LeaseAction, LeaseControl, RENEW_PATH, RenewRequest};
use serde_json::{Value, json};

const NOW: u64 = 1_810_000_100;

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../contracts/v1/lease-fixtures.json")).unwrap()
}

fn wire(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[test]
fn renew_request_preserves_accepted_offer_and_revision() {
    let v = fixtures();
    let offer = &v["offer"];
    let req = RenewRequest::new("registration-a", "fixture-proof-a", offer, 0).unwrap();
    assert_eq!(RENEW_PATH, "renew");
    assert_eq!(serde_json::to_value(req).unwrap(), v["valid"]["renew"]);
    let retry = RenewRequest::new("registration-a", "fixture-proof-a", offer, 0).unwrap();
    let decoded = RenewRequest::decode(&wire(&v["valid"]["renew"])).unwrap();
    assert_eq!(
        serde_json::to_value(retry).unwrap(),
        serde_json::to_value(decoded).unwrap()
    );
    assert!(RenewRequest::new("registration-a", "fixture-proof-a", offer, u64::MAX).is_err());
    let mut invalid = offer.clone();
    invalid["type"] = json!("job_control");
    assert!(RenewRequest::new("registration-a", "fixture-proof-a", &invalid, 0).is_err());
}

#[test]
fn continue_requires_live_expiry_and_exact_revision_successor() {
    let v = fixtures();
    let offer = &v["offer"];
    let continues = wire(&v["valid"]["continue"]);
    let control = LeaseControl::decode(&continues, offer, 0, NOW).unwrap();
    assert_eq!(control.action, LeaseAction::Continue);
    assert_eq!(control.revision, 1);
    assert_eq!(control.lease_expires_at, Some(NOW + 1));
    assert!(LeaseControl::decode(&continues, offer, 0, NOW + 1).is_err());
    assert!(LeaseControl::decode(&continues, offer, 1, NOW).is_err());
    assert!(LeaseControl::decode(&continues, offer, u64::MAX, NOW).is_err());
    assert!(LeaseControl::decode(&wire(&v["valid"]["cancel"]), offer, 0, NOW).is_err());
}

#[test]
fn cancel_and_fence_never_carry_expiry_even_if_null() {
    let v = fixtures();
    let offer = &v["offer"];
    for (key, action) in [
        ("cancel", LeaseAction::Cancel),
        ("fence", LeaseAction::Fence),
    ] {
        let body = &v["valid"][key];
        let parsed = LeaseControl::decode(&wire(body), offer, 1, NOW).unwrap();
        assert_eq!(parsed.revision, 2);
        assert_eq!(parsed.action, action);
        assert_eq!(parsed.lease_expires_at, None);
        assert_eq!(serde_json::to_value(parsed).unwrap(), *body);
        let mut changed = body.clone();
        changed["lease_expires_at"] = json!(NOW + 30);
        assert!(LeaseControl::decode(&wire(&changed), offer, 1, NOW).is_err());
        changed["lease_expires_at"] = Value::Null;
        assert!(LeaseControl::decode(&wire(&changed), offer, 1, NOW).is_err());
    }
}

#[test]
fn control_rejects_mismatch_and_ambiguous_or_invalid_shapes() {
    let v = fixtures();
    let offer = &v["offer"];
    for entry in v["invalid"].as_array().unwrap() {
        assert!(
            LeaseControl::decode(&wire(&entry["value"]), offer, 0, NOW).is_err(),
            "accepted {}",
            entry["name"]
        );
    }
    let body = v["valid"]["continue"]
        .to_string()
        .replacen('{', "{\"revision\":1,", 1);
    assert!(LeaseControl::decode(body.as_bytes(), offer, 0, NOW).is_err());
}
