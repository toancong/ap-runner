use ap_runner::controller::{Heartbeat, HeartbeatAck};
use serde_json::json;

#[test]
fn heartbeat_payload_does_not_claim_unverified_execution_or_include_credentials() {
    let payload = Heartbeat::registration_only("alpha-registration", "0.1.0").unwrap();
    let wire = serde_json::to_value(payload).unwrap();
    assert_eq!(
        wire,
        json!({
            "version": 1, "registration_id": "alpha-registration",
            "runner_version": "0.1.0", "capacity": 0, "active": 0, "providers": []
        })
    );
    assert!(Heartbeat::registration_only("", "0.1.0").is_err());
}

#[test]
fn heartbeat_ack_rejects_another_registration_and_invalid_poll_bounds() {
    let ack: HeartbeatAck = serde_json::from_value(json!({
        "version": 1, "registration_id": "alpha-registration", "poll_after_seconds": 30
    }))
    .unwrap();
    assert!(ack.validate("alpha-registration").is_ok());
    assert!(ack.validate("beta-registration").is_err());
    let bogus: HeartbeatAck = serde_json::from_value(json!({
        "version": 1, "registration_id": "alpha-registration", "poll_after_seconds": 0
    }))
    .unwrap();
    assert!(bogus.validate("alpha-registration").is_err());
}

#[test]
fn runtime_heartbeat_can_report_draining_above_reduced_capacity() {
    let wire = serde_json::to_value(Heartbeat::runtime("alpha-registration", "0.1.0", 2, 4).unwrap()).unwrap();
    assert_eq!(wire["capacity"], 2);
    assert_eq!(wire["active"], 4);
    assert_eq!(wire["providers"], json!([]));
    assert!(Heartbeat::runtime("alpha", "0.1.0", 257, 0).is_err());
}
