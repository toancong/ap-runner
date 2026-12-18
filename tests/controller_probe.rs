use ap_runner::controller_probe::{ProbePolicy, RestartState, reserve_probe};
use serde_json::json;

#[test]
fn only_explicit_bounded_text_inference_is_mapped() {
    let policy = ProbePolicy {
        profile: "test",
        driver: "openai-compatible",
        model: "test-model",
    };
    let mut req = json!({"mode":"api_inference",
        "provider":{"driver":"openai-compatible","model":"test-model","resolution":{"type":"local_profile","ref":"test"}},
        "input":"synthetic test", "limits":{"timeout_ms":15000,"max_steps":1,"max_output_tokens":50},
        "output":{"kind":"text"}});
    let offer = |req: &serde_json::Value| json!({"request_json":req.to_string()});
    let job = policy.prepare(&offer(&req), 30).unwrap();
    assert_eq!(
        (job.timeout, job.max_steps, job.max_tokens),
        (15, 1, Some(50))
    );
    assert!(policy.prepare(&offer(&req), 15).is_err());
    for (key, bad) in [
        ("mode", json!("cli_agent")),
        ("workspace", json!({"ref":"other","access":"read_only"})),
        ("tool_grants", json!(["tool"])),
        (
            "output",
            json!({"kind":"artifacts","artifact_paths":["out.txt"]}),
        ),
    ] {
        let mut changed = req.clone();
        changed[key] = bad;
        assert!(policy.prepare(&offer(&changed), 30).is_err());
    }
    req["provider"]["model"] = json!("other");
    assert!(policy.prepare(&offer(&req), 30).is_err());
}

#[test]
fn persisted_start_is_not_replayed_after_restart() {
    let root = tempfile::tempdir().unwrap();
    let work = root.path().join("state");
    let id = "9cc3ee3f-a8c4-4fbd-b5bc-e603a860eb1e";
    assert_eq!(reserve_probe(&work, id).unwrap(), RestartState::New);
    assert_eq!(reserve_probe(&work, id).unwrap(), RestartState::Uncertain);
    assert!(reserve_probe(&work, "../elsewhere").is_err());
}

#[test]
fn pending_claim_keeps_its_original_lease_proof_across_restart() {
    use ap_runner::controller_probe::ProbeOutbox;
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("state");
    let offer = json!({"version":1,"type":"job_offer","job_key":"fixture","attempt_id":"a","request_sha256":"abcd","request_json":"{}"});
    let store = ProbeOutbox::open(&path).unwrap();
    store
        .save(
            "alpha",
            "registration-1",
            &offer,
            "synthetic-proof",
            2_000_000_000,
        )
        .unwrap();
    drop(store);
    let restarted = ProbeOutbox::open(&path).unwrap();
    let ticket = restarted.load("alpha", "registration-1").unwrap().unwrap();
    assert_eq!(ticket.lease_token, "synthetic-proof");
    assert_eq!(ticket.offer, offer);
    assert!(restarted.load("alpha", "other-registration").is_err());
    assert!(restarted.load("beta", "registration-1").unwrap().is_none());
    restarted.clear("alpha").unwrap();
    assert!(restarted.load("alpha", "registration-1").unwrap().is_none());
}
