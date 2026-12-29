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

#[test]
fn structured_profile_accepts_only_bounded_single_step_json_inference() {
    let policy = ProbePolicy {
        profile: "fixture-a",
        driver: "openai-compatible",
        model: "fixture-model",
    };
    let request = json!({
        "mode":"api_inference",
        "provider":{"driver":"openai-compatible","model":"fixture-model","resolution":{"type":"local_profile","ref":"fixture-a"}},
        "input":"Classify the item.",
        "instructions":"Use the provided categories.",
        "limits":{"timeout_ms":120000,"max_steps":1,"max_output_tokens":8192},
        "output":{"kind":"json","json_schema":{"type":"object","properties":{"category":{"enum":["A","B"]}},"required":["category"]}}
    });
    let offer = |req: &serde_json::Value| json!({"request_json":req.to_string()});
    let job = policy.prepare_json(&offer(&request), 125).unwrap();
    assert_eq!(
        (job.provider.as_str(), job.model.as_str()),
        ("fixture-a", "fixture-model")
    );
    assert_eq!(
        (job.timeout, job.max_steps, job.max_tokens),
        (120, 1, Some(8192))
    );
    assert!(job.tools.is_empty() && job.native_tools.is_empty() && !job.external_inference);
    assert!(job.instructions.contains("\"category\""));
    assert!(policy.prepare_json(&offer(&request), 124).is_err());
    assert!(policy.prepare(&offer(&request), 125).is_err());

    for (key, value) in [
        ("tool_grant_refs", json!([])),
        ("tool_grants", json!(["not_granted"])),
        ("workspace", json!({"ref":"fixture-b","access":"read_only"})),
        ("input_artifacts", json!([])),
        ("output", json!({"kind":"text"})),
        ("output", json!({"kind":"json","json_schema":false})),
        ("input", json!("a".repeat(65537))),
        (
            "limits",
            json!({"timeout_ms":121000,"max_steps":1,"max_output_tokens":200}),
        ),
        (
            "limits",
            json!({"timeout_ms":120000,"max_steps":2,"max_output_tokens":200}),
        ),
        (
            "limits",
            json!({"timeout_ms":120000,"max_steps":1,"max_output_tokens":8193}),
        ),
        (
            "output",
            json!({"kind":"json","json_schema":{"description":"a".repeat(16385)}}),
        ),
    ] {
        let mut changed = request.clone();
        changed[key] = value;
        assert!(
            policy.prepare_json(&offer(&changed), 125).is_err(),
            "accepted invalid {key}"
        );
    }
    let mut changed = request.clone();
    changed["provider"]["resolution"]["type"] = json!("lease_reference");
    assert!(policy.prepare_json(&offer(&changed), 125).is_err());
    changed = request.clone();
    changed["provider"]["resolution"]["ref"] = json!("fixture-b");
    assert!(policy.prepare_json(&offer(&changed), 125).is_err());
    changed = request.clone();
    changed["provider"]["model"] = json!("fixture-other");
    assert!(policy.prepare_json(&offer(&changed), 125).is_err());
}

#[test]
fn text_probe_also_rejects_current_wire_grant_field() {
    let policy = ProbePolicy {
        profile: "fixture-a",
        driver: "openai-compatible",
        model: "fixture-model",
    };
    let req = json!({"mode":"api_inference",
        "provider":{"driver":"openai-compatible","model":"fixture-model","resolution":{"type":"local_profile","ref":"fixture-a"}},
        "input":"synthetic test", "limits":{"timeout_ms":15000,"max_steps":1,"max_output_tokens":50},
        "tool_grant_refs": ["unavailable"],
        "output":{"kind":"text"}});
    assert!(
        policy
            .prepare(&json!({"request_json":req.to_string()}), 30)
            .is_err()
    );
}

#[test]
fn renewable_json_job_uses_operator_deadline_not_single_lease_length() {
    let policy = ProbePolicy { profile: "work", driver: "codex", model: "fixture-model" };
    let mut request = json!({
        "mode":"cli_agent",
        "provider":{"driver":"codex","model":"fixture-model","resolution":{"type":"local_profile","ref":"work"}},
        "input":"Long running workspace job.", "workspace":{"ref":"job-scratch","access":"read_write"},
        "limits":{"timeout_ms":900000,"max_steps":1,"max_output_tokens":1024},
        "output":{"kind":"json","json_schema":{"type":"object"}}
    });
    let offer = |r: &serde_json::Value| json!({"request_json":r.to_string()});
    let job = policy.prepare_renewable_json(&offer(&request), 30, 1200).unwrap();
    assert_eq!(job.timeout, 900);
    assert!(policy.prepare_renewable_json(&offer(&request), 30, 899).is_err());
    assert!(policy.prepare_renewable_json(&offer(&request), 5, 1200).is_err());
    request["limits"]["timeout_ms"] = json!(3601000);
    assert!(policy.prepare_renewable_json(&offer(&request), 30, 3600).is_err());
}

#[test]
fn dispatch_selects_only_an_exact_operator_approved_profile_driver_model() {
    use ap_runner::controller_probe::select_policy;
    let choices = [
        ProbePolicy { profile: "api", driver: "openai-compatible", model: "api-model" },
        ProbePolicy { profile: "workspace", driver: "codex", model: "cli-model" },
    ];
    let mut request = json!({"provider":{"driver":"codex","model":"cli-model","resolution":{"type":"local_profile","ref":"workspace"}}});
    assert_eq!(select_policy(&choices, &request).unwrap().profile, "workspace");
    request["provider"]["model"] = json!("api-model");
    assert!(select_policy(&choices, &request).is_none());
    request["provider"] = json!({"driver":"openai-compatible","model":"api-model","resolution":{"type":"local_profile","ref":"api"}});
    assert_eq!(select_policy(&choices, &request).unwrap().profile, "api");
    request["provider"]["resolution"]["type"] = json!("lease_reference");
    assert!(select_policy(&choices, &request).is_none());
    request["provider"]["resolution"]["type"] = json!("local_profile");
    request["provider"]["resolution"]["ref"] = json!("external");
    assert!(select_policy(&choices, &request).is_none());
}

#[test]
fn explicit_profile_model_wildcard_selects_the_actual_requested_model() {
    use ap_runner::controller_probe::select_policy;
    let choices = [ProbePolicy { profile:"approved", driver:"codex", model:"*" }];
    let mut request = json!({"provider":{"driver":"codex","model":"new-model","resolution":{"type":"local_profile","ref":"approved"}}});
    let selected = select_policy(&choices, &request).unwrap();
    assert_eq!(selected.model,"new-model");
    request["provider"]["resolution"]["ref"] = json!("another");
    assert!(select_policy(&choices, &request).is_none());
}

#[test]
fn native_workspace_artifacts_are_admitted_only_for_renewable_local_profile() {
    let policy = ProbePolicy { profile:"work", driver:"codex", model:"fixture-model" };
    let mut request = json!({
        "mode":"cli_agent",
        "provider":{"driver":"codex","model":"fixture-model","resolution":{"type":"local_profile","ref":"work"}},
        "input":"Create an output from the supplied input.",
        "workspace":{"ref":"job-scratch","access":"read_write"},
        "input_artifacts":[{"path":"source/data.bin","bytes":3,"sha256":"26a66b061e8f48f39927c312f25293959729eee95978e2892d49d3512a5cc092","content_type":"application/octet-stream"}],
        "limits":{"timeout_ms":120000,"max_steps":1,"max_output_tokens":100},
        "output":{"kind":"artifacts","artifact_paths":["nested/out.bin"]}
    });
    let offer = |request:&serde_json::Value| json!({"request_json":request.to_string()});
    assert!(policy.prepare_renewable_json(&offer(&request),30,120).is_ok());
    assert!(policy.prepare_json(&offer(&request),125).is_err());
    request["workspace"]["access"]=json!("read_only");
    assert!(policy.prepare_renewable_json(&offer(&request),30,120).is_err());
}

#[test]
fn renewable_api_tools_allow_bounded_multi_step_text_and_json_only() {
    let policy=ProbePolicy{profile:"api",driver:"openai-compatible",model:"fixture"};
    let mut request=json!({"mode":"api_inference","provider":{"driver":"openai-compatible","model":"fixture","resolution":{"type":"local_profile","ref":"api"}},"input":"Use the authorized tools.","tool_grant_refs":["read-ref"],"limits":{"timeout_ms":120000,"max_steps":5,"max_output_tokens":2048},"output":{"kind":"text"}});
    let offer=|v:&serde_json::Value|json!({"request_json":v.to_string()});
    let job=policy.prepare_renewable_json(&offer(&request),30,120).unwrap();
    assert_eq!(job.max_steps,5);
    assert!(job.tools.is_empty(),"definitions are resolved from the controller, not the offer");
    assert!(!job.instructions.contains("Return exactly one JSON"));
    assert!(policy.prepare(&offer(&request),125).is_err());
    request["output"]=json!({"kind":"json","json_schema":{"type":"object"}});
    assert_eq!(policy.prepare_renewable_json(&offer(&request),30,120).unwrap().max_steps,5);
    request["tool_grants"]=json!([{"name":"forged"}]);
    assert!(policy.prepare_renewable_json(&offer(&request),30,120).is_err());
}

#[test]
fn lease_credential_resolves_only_one_operator_profile_and_preserves_reference() {
    use ap_runner::controller_probe::select_policy;
    let a=ProbePolicy{profile:"api-a",driver:"openai-compatible",model:"fixture"};
    let b=ProbePolicy{profile:"api-b",driver:"openai-compatible",model:"fixture"};
    let mut req=json!({"mode":"api_inference","provider":{"driver":"openai-compatible","model":"fixture","resolution":{"type":"lease_reference","ref":"opaque-job-ref"}},"input":"Classify.","limits":{"timeout_ms":30000,"max_steps":1,"max_output_tokens":128},"output":{"kind":"json","json_schema":{"type":"object"}}});
    assert_eq!(select_policy(&[a],&req).unwrap().profile,"api-a");
    let policies=[ProbePolicy{profile:"api-a",driver:"openai-compatible",model:"fixture"},b];
    assert!(select_policy(&policies,&req).is_none());
    req["provider"]["resolution"]["profile"]=json!("api-b");
    assert_eq!(select_policy(&policies,&req).unwrap().profile,"api-b");
    let offer=json!({"request_json":req.to_string()});
    assert!(policies[1].prepare_renewable_json(&offer,10,60).is_ok());
    assert!(policies[0].prepare_renewable_json(&offer,10,60).is_err());
    assert!(policies[1].prepare_json(&offer,60).is_err());
}

#[test]
fn native_workspace_grants_are_renewable_and_not_inference() {
    let p=ProbePolicy{profile:"fixture",driver:"codex",model:"test"};
    let mut request=json!({"mode":"cli_agent","provider":{"driver":"codex","model":"test","resolution":{"type":"local_profile","ref":"fixture"}},"input":"Use one authorized tool.","workspace":{"ref":"job-scratch","access":"read_write"},"tool_grant_refs":["ref"],"limits":{"timeout_ms":120000,"max_steps":1,"max_output_tokens":100},"output":{"kind":"json","json_schema":{"type":"object"}}});
    let offer=|r:&serde_json::Value|json!({"request_json":r.to_string()});
    assert!(p.prepare_renewable_json(&offer(&request),30,120).is_ok());
    assert!(p.prepare_json(&offer(&request),125).is_err());
    request["mode"]=json!("cli_inference");
    request.as_object_mut().unwrap().remove("workspace");
    assert!(p.prepare_renewable_json(&offer(&request),30,120).is_err());
}

#[test]
fn renewable_text_inference_keeps_legacy_probe_limits_separate() {
    let api=ProbePolicy{profile:"profile",driver:"openai-compatible",model:"fixture"};
    let cli=ProbePolicy{profile:"profile",driver:"codex",model:"fixture"};
    let mut request=json!({"mode":"api_inference","provider":{"driver":"openai-compatible","model":"fixture","resolution":{"type":"local_profile","ref":"profile"}},"input":"Explain.","limits":{"timeout_ms":60000,"max_steps":1,"max_output_tokens":1000},"output":{"kind":"text"}});
    let offer=|r:&serde_json::Value|json!({"request_json":r.to_string()});
    assert!(api.prepare(&offer(&request),90).is_err());
    assert!(api.prepare_renewable_json(&offer(&request),30,60).is_ok());
    request["mode"]=json!("cli_inference");request["provider"]["driver"]=json!("codex");
    assert!(cli.prepare_renewable_json(&offer(&request),30,60).is_ok());
    request["mode"]=json!("cli_agent");request["workspace"]=json!({"ref":"job-scratch","access":"read_write"});
    assert!(cli.prepare_renewable_json(&offer(&request),30,60).is_ok());
}

#[test]
fn renewable_inference_manifests_use_existing_contract_without_workspace() {
    let offer = |req: &serde_json::Value| json!({"request_json":req.to_string()});
    for (mode,driver) in [("api_inference","openai"),("cli_inference","codex"),("cli_inference","claude")] {
        let policy=ProbePolicy{profile:"fixture",driver,model:"fixture-model"};
        let req=json!({"mode":mode,"provider":{"driver":driver,"model":"fixture-model",
            "resolution":{"type":"local_profile","ref":"fixture"}},
            "input":"Read the file","limits":{"timeout_ms":45000,"max_steps":1,"max_output_tokens":128},
            "output":{"kind":"json","json_schema":{"type":"object"}},
            "input_artifacts":[{"path":"test.png","bytes":3,
                "sha256":"26a66b061e8f48f39927c312f25293959729eee95978e2892d49d3512a5cc092","content_type":"image/png"}]});
        assert!(policy.prepare_renewable_json(&offer(&req),30,120).is_ok());
        assert!(policy.prepare_json(&offer(&req),120).is_err(),"old nonrenewable offers cannot transfer files");
    }
}

#[test]
fn native_default_requires_explicit_wildcard_cli_permission_and_never_api() {
    use ap_runner::controller_probe::select_policy;
    let mut req = json!({"mode":"cli_inference","provider":{"driver":"codex","model":null,"resolution":{"type":"local_profile","ref":"native"}},"input":"Reply OK","limits":{"timeout_ms":15000,"max_steps":1,"max_output_tokens":50},"output":{"kind":"text"}});
    let pinned = ProbePolicy { profile:"native",driver:"codex",model:"fixture-model" };
    assert!(select_policy(&[pinned],&req).is_none());
    let delegated = ProbePolicy { profile:"native",driver:"codex",model:"*" };
    let chosen = select_policy(&[delegated],&req).expect("wildcard authorizes native default");
    let offer=json!({"request_json":req.to_string()});
    assert_eq!(chosen.prepare_renewable_json(&offer,30,120).unwrap().model, "");
    req["mode"]=json!("api_inference");
    assert!(select_policy(&[ProbePolicy { profile:"native",driver:"codex",model:"*" }],&req).is_none());
    req["mode"]=json!("cli_inference");
    req["provider"]["model"]=json!("");
    assert!(select_policy(&[ProbePolicy { profile:"native",driver:"codex",model:"*" }],&req).is_none());
}

#[test]
fn concurrent_outbox_observation_tolerates_receipt_settlement_without_hiding_corruption() {
    use ap_runner::controller_probe::ProbeOutbox;
    use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
    let root = tempfile::tempdir().unwrap();
    let state = root.path().join("state");
    let reader = ProbeOutbox::open(&state).unwrap();
    let writer = ProbeOutbox::open(&state).unwrap();
    let done = Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let done_writer = done.clone();
        let handle = scope.spawn(move || {
            for _ in 0..200 {
                writer.save("alpha", "registration", &json!({"job_key":"fixture"}),
                    "synthetic-proof", 2_000_000_000).unwrap();
                writer.clear("alpha").unwrap();
            }
            done_writer.store(true, Ordering::Release);
        });
        while !done.load(Ordering::Acquire) {
            let snapshot = reader.load("alpha", "registration");
            // No NotFound error is allowed when the old ticket disappears
            // between observing its pathname and opening its receipt.
            assert!(snapshot.is_ok(), "concurrent settlement observation: {:?}",snapshot.err());
            if let Some(ticket) = snapshot.unwrap() {
                assert_eq!(ticket.lease_token, "synthetic-proof");
            }
        }
        handle.join().unwrap();
    });
    std::fs::write(state.join("probe-outbox-alpha.json"), b"invalid JSON").unwrap();
    assert!(reader.load("alpha","registration").is_err());
}
