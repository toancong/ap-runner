use ap_runner::controller_jobs::{ControllerScope, JobLedger};
use ring::digest::{SHA256, digest};
use serde_json::{Value, json};

fn fixtures() -> Value {
    serde_json::from_str(include_str!("../contracts/v1/execution-fixtures.json")).unwrap()
}

fn scope(alias: &str, registration_id: &str) -> ControllerScope {
    ControllerScope::new(alias, registration_id).unwrap()
}

fn offer_with_request(offer: &Value, request: &str) -> Value {
    let mut offer = offer.clone();
    offer["request_json"] = json!(request);
    let hex = digest(&SHA256, request.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    offer["request_sha256"] = json!(hex);
    offer
}

#[test]
fn lost_ack_reopens_to_same_durable_job() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("private");
    let binding = scope("alpha", "registration-alpha");
    let fixture = fixtures();
    let offer = &fixture["valid"]["api_lease"];
    let id = JobLedger::open(&root)
        .unwrap()
        .accept_offer(&binding, offer)
        .unwrap()
        .id()
        .to_owned();
    let ledger = JobLedger::open(&root).unwrap();
    let repeated = ledger.accept_offer(&binding, offer).unwrap();
    assert_eq!(repeated.id(), id);
    assert!(repeated.receipt().is_none());
}

#[test]
fn same_key_with_new_digest_or_attempt_is_not_a_retry() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&temp.path().join("private")).unwrap();
    let binding = scope("alpha", "registration-alpha");
    let fixture = fixtures();
    let offer = &fixture["valid"]["api_lease"];
    let id = ledger
        .accept_offer(&binding, offer)
        .unwrap()
        .id()
        .to_owned();

    let mut different_digest = offer["request_json"].as_str().unwrap().to_owned();
    different_digest.push('\n');
    assert!(
        ledger
            .accept_offer(&binding, &offer_with_request(offer, &different_digest))
            .is_err()
    );

    let mut other_attempt = offer.clone();
    other_attempt["attempt_id"] = json!("attempt-2");
    assert!(ledger.accept_offer(&binding, &other_attempt).is_err());

    other_attempt["job_key"] = json!("job-184-retry");
    assert_ne!(
        ledger.accept_offer(&binding, &other_attempt).unwrap().id(),
        id
    );
    assert_eq!(ledger.accept_offer(&binding, offer).unwrap().id(), id);
}

#[test]
fn exact_hash_and_unambiguous_object_are_required_before_persisting() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&temp.path().join("private")).unwrap();
    let binding = scope("alpha", "registration-alpha");
    let fixture = fixtures();
    let offer = &fixture["valid"]["api_lease"];

    let mut bad_digest = offer.clone();
    bad_digest["request_sha256"] = json!("a".repeat(64));
    assert!(ledger.accept_offer(&binding, &bad_digest).is_err());
    assert!(
        ledger
            .accept_offer(&binding, &offer_with_request(offer, "[]"))
            .is_err()
    );
    let duplicate_key = format!(
        "{},\"mode\":\"api_inference\"}}",
        offer["request_json"]
            .as_str()
            .unwrap()
            .strip_suffix('}')
            .unwrap()
    );
    assert!(
        ledger
            .accept_offer(&binding, &offer_with_request(offer, &duplicate_key))
            .is_err()
    );
    assert!(ledger.get(&binding, "job-184").unwrap().is_none());

    assert!(ledger.accept_offer(&binding, offer).is_ok());
}

#[test]
fn receipts_are_scoped_fenced_and_immutable_across_restart() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("private");
    let ledger = JobLedger::open(&root).unwrap();
    let alpha = scope("both", "registration-alpha");
    let beta = scope("both", "registration-beta");
    let fixture = fixtures();
    let offer = &fixture["valid"]["cli_agent"];
    let complete = &fixture["valid"]["completed"];

    let id = ledger.accept_offer(&alpha, offer).unwrap().id().to_owned();
    assert!(ledger.get(&beta, "job-186").unwrap().is_none());
    assert!(ledger.commit_receipt(&beta, complete).is_err());
    let mut stale = complete.clone();
    stale["attempt_id"] = json!("attempt-superseded");
    assert!(ledger.commit_receipt(&alpha, &stale).is_err());
    let applied = ledger.commit_receipt(&alpha, complete).unwrap();
    assert_eq!(applied.id(), id);
    assert_eq!(applied.receipt(), Some(complete));

    let restarted = JobLedger::open(&root).unwrap();
    let retried_offer = restarted.accept_offer(&alpha, offer).unwrap();
    assert_eq!(retried_offer.receipt(), Some(complete));
    assert_eq!(restarted.commit_receipt(&alpha, complete).unwrap().id(), id);
    let mut changed = complete.clone();
    changed["duration_ms"] = json!(9999);
    assert!(restarted.commit_receipt(&alpha, &changed).is_err());
    assert_eq!(
        restarted.get(&alpha, "job-186").unwrap().unwrap().receipt(),
        Some(complete)
    );

    let beta_job = restarted.accept_offer(&beta, offer).unwrap();
    assert_ne!(beta_job.id(), id);
    assert!(beta_job.receipt().is_none());
}

#[test]
fn unknown_outcomes_cannot_promote_results_and_remain_unknown() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&temp.path().join("private")).unwrap();
    let binding = scope("alpha", "registration-alpha");
    let fixture = fixtures();
    ledger
        .accept_offer(&binding, &fixture["valid"]["cli_agent"])
        .unwrap();
    let unknown = &fixture["valid"]["unknown"];
    let mut contradiction = unknown.clone();
    contradiction["result"] = fixture["valid"]["completed"]["result"].clone();
    assert!(ledger.commit_receipt(&binding, &contradiction).is_err());

    assert_eq!(
        ledger.commit_receipt(&binding, unknown).unwrap().receipt(),
        Some(unknown)
    );
    assert!(
        ledger
            .commit_receipt(&binding, &fixture["valid"]["completed"])
            .is_err()
    );
}

#[test]
fn raw_offer_rejects_duplicate_outer_fields_before_admission() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&temp.path().join("private")).unwrap();
    let binding = scope("alpha", "registration-alpha");
    let fixture = fixtures();
    let offer = fixture["valid"]["api_lease"].to_string();
    let duplicate = format!(r#"{{"version":1,{}"#, &offer[1..]);
    assert!(
        ledger
            .accept_wire_offer(&binding, duplicate.as_bytes())
            .is_err()
    );
    assert!(ledger.accept_wire_offer(&binding, offer.as_bytes()).is_ok());
}

#[test]
fn durable_ledger_does_not_stop_at_the_old_lifetime_job_cap() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&temp.path().join("state")).unwrap();
    let scope = scope("continuous", "registration-continuous");
    let original = fixtures()["valid"]["api_lease"].clone();
    let first = ledger.accept_offer(&scope, &original).unwrap();
    for index in 0..130 {
        let mut offer = original.clone();
        offer["job_key"] = json!(format!("continuous-{index}"));
        assert!(ledger.accept_offer(&scope, &offer).is_ok());
    }
    assert_eq!(ledger.accept_offer(&scope, &original).unwrap().id(), first.id());
}

#[test]
fn local_binding_incarnation_preserves_legacy_scope_and_isolates_replacements() {
    let temp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&temp.path().join("private")).unwrap();
    let legacy = ControllerScope::new("alias", "registration-shared").unwrap();
    let a = ControllerScope::with_incarnation("alias", "registration-shared", Some("incarnation-1")).unwrap();
    let b = ControllerScope::with_incarnation("alias", "registration-shared", Some("incarnation-2")).unwrap();
    let wire = serde_json::to_value(&a).unwrap();
    assert_eq!(wire["alias"], "alias");
    assert_eq!(wire["incarnation"], "incarnation-1");
    assert!(serde_json::to_value(&legacy).unwrap().get("incarnation").is_none());
    let fixture = fixtures();
    let offer = &fixture["valid"]["cli_agent"];
    let receipt = &fixture["valid"]["completed"];
    let old = ledger.accept_offer(&legacy, offer).unwrap();
    let first = ledger.accept_offer(&a, offer).unwrap();
    ledger.commit_receipt(&a, receipt).unwrap();
    assert!(ledger.get(&b, "job-186").unwrap().is_none());
    let second = ledger.accept_offer(&b, offer).unwrap();
    assert_ne!(old.id(), first.id());
    assert_ne!(first.id(), second.id());
    assert!(second.receipt().is_none());
    assert_eq!(ledger.get(&a, "job-186").unwrap().unwrap().receipt(), Some(receipt));
}

#[test]
fn artifact_receipt_cannot_settle_missing_or_unlisted_output() {
    let dir=tempfile::tempdir().unwrap();
    let ledger=JobLedger::open(&dir.path().join("state")).unwrap();
    let alpha=scope("a","registration-a");
    let fixture=fixtures();
    let offer=&fixture["valid"]["cli_agent"];
    let completed=&fixture["valid"]["completed"];
    ledger.accept_offer(&alpha,offer).unwrap();
    let mut missing=completed.clone();
    missing["result"]["artifacts"].as_array_mut().unwrap().pop();
    assert!(ledger.commit_receipt(&alpha,&missing).is_err());
    let mut extra=completed.clone();
    extra["result"]["artifacts"][0]["path"]=json!("unlisted.txt");
    assert!(ledger.commit_receipt(&alpha,&extra).is_err());
    assert!(ledger.commit_receipt(&alpha,completed).is_ok());
}

#[test]
fn acknowledged_retention_preserves_identity_and_never_compacts_unresolved() {
    let tmp = tempfile::tempdir().unwrap();
    let ledger = JobLedger::open(&tmp.path().join("state")).unwrap();
    let binding = scope("alpha", "registration-alpha");
    let fixture = fixtures();
    let offer = &fixture["valid"]["cli_agent"];
    let receipt = &fixture["valid"]["completed"];
    let id = ledger.accept_offer(&binding, offer).unwrap().id().to_owned();
    ledger.commit_receipt(&binding, receipt).unwrap();
    assert!(!ledger.compact_record(&binding, "job-186", 1000, 10).unwrap());
    let receipt_id = receipt["receipt_id"].as_str().unwrap();
    assert!(ledger.acknowledge(&binding, "job-186", "wrong", 100).is_err());
    ledger.acknowledge(&binding, "job-186", receipt_id, 100).unwrap();
    assert!(!ledger.compact_record(&binding, "job-186", 109, 10).unwrap());
    assert!(ledger.compact_record(&binding, "job-186", 110, 10).unwrap());
    let reopened = JobLedger::open(&tmp.path().join("state")).unwrap();
    let same = reopened.accept_offer(&binding, offer).unwrap();
    assert_eq!(same.id(), id);
    assert!(same.is_compacted());
    assert!(same.receipt().is_none());
    assert!(reopened.commit_receipt(&binding, receipt).unwrap().is_compacted());
    let mut changed = receipt.clone();
    changed["duration_ms"] = json!(99999);
    assert!(reopened.commit_receipt(&binding, &changed).is_err());
    let mut conflict = offer.clone();
    conflict["attempt_id"] = json!("another");
    assert!(reopened.accept_offer(&binding, &conflict).is_err());

    let other = scope("beta", "registration-beta");
    ledger.accept_offer(&other, offer).unwrap();
    let unknown = &fixture["valid"]["unknown"];
    ledger.commit_receipt(&other, unknown).unwrap();
    ledger.acknowledge(&other, "job-186", unknown["receipt_id"].as_str().unwrap(), 100).unwrap();
    assert!(!ledger.compact_record(&other, "job-186", 1000, 10).unwrap());
    assert_eq!(ledger.get(&other, "job-186").unwrap().unwrap().receipt(), Some(unknown));
}

#[test]
fn null_model_is_bound_to_native_offer_and_unknown_observation_is_not_a_fake_id() {
    let root=tempfile::tempdir().unwrap();
    let ledger=JobLedger::open(&root.path().join("private")).unwrap();
    let binding=scope("native", "native-registration");
    let fixtures=fixtures();
    let mut offer=fixtures["valid"]["cli_agent"].clone();
    let mut req:Value=serde_json::from_str(offer["request_json"].as_str().unwrap()).unwrap();
    req["provider"]["driver"]=json!("codex");
    req["provider"]["model"]=Value::Null;
    offer=offer_with_request(&offer,&req.to_string());
    ledger.accept_offer(&binding,&offer).unwrap();
    let mut receipt=fixtures["valid"]["completed"].clone();
    receipt["request_sha256"]=offer["request_sha256"].clone();
    receipt["provider_driver"]=json!("codex");
    receipt["model"]=Value::Null;
    assert!(ledger.commit_receipt(&binding,&receipt).is_ok());
    let pinned=scope("pinned", "pinned-registration");
    ledger.accept_offer(&pinned,&fixtures["valid"]["cli_agent"]).unwrap();
    receipt["request_sha256"]=fixtures["valid"]["cli_agent"]["request_sha256"].clone();
    assert!(ledger.commit_receipt(&pinned,&receipt).is_err());
    let mut api:Value=serde_json::from_str(fixtures["valid"]["api_lease"]["request_json"].as_str().unwrap()).unwrap();
    api["provider"]["model"]=Value::Null;
    assert!(ledger.accept_offer(&binding,&offer_with_request(&fixtures["valid"]["api_lease"],&api.to_string())).is_err());
}
