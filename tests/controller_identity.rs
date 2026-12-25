use ap_runner::controller::{Session, Store};
use serde_json::json;
use std::path::Path;

fn session(id: &str, generation: u64) -> Session {
    serde_json::from_value(json!({
        "version": 1, "registration_id": id, "credential_generation": generation,
        "token_type": "Bearer", "access_token": format!("test-access-{generation}"),
        "refresh_token": format!("test-refresh-{generation}"),
        "access_expires_at": 1810000100, "refresh_expires_at": 1810010000
    }))
    .unwrap()
}
fn open(path: &Path) -> Store {
    Store::open(path).unwrap()
}

#[test]
fn lost_response_reuses_request_after_restart_and_publishes_successor() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("state");
    let first_id = {
        let store = open(&path);
        store
            .enroll(
                "alpha",
                "https://alpha.example/runner/v1/",
                &session("alpha-1", 1),
            )
            .unwrap();
        let refresh = store.begin_refresh("alpha").unwrap();
        assert_eq!(refresh.registration_id, "alpha-1");
        refresh.request_id
    };
    let store = open(&path);
    let retry = store.begin_refresh("alpha").unwrap();
    assert_eq!(retry.request_id, first_id);
    assert_eq!(retry.refresh_token, "test-refresh-1");
    store
        .finish_refresh("alpha", &retry, &session("alpha-1", 2))
        .unwrap();
    let next = store.begin_refresh("alpha").unwrap();
    assert_ne!(next.request_id, first_id);
    assert_eq!(next.refresh_token, "test-refresh-2");
    assert!(
        store
            .finish_refresh("alpha", &retry, &session("alpha-1", 2))
            .is_err()
    );
}

#[test]
fn two_controllers_can_re_enroll_independently_and_old_response_is_fenced() {
    let temp = tempfile::tempdir().unwrap();
    let store = open(&temp.path().join("state"));
    store
        .enroll(
            "alpha",
            "https://alpha.example/runner/v1/",
            &session("alpha-1", 1),
        )
        .unwrap();
    store
        .enroll("beta", "https://beta.example/runner/v1/", &session("beta-1", 1))
        .unwrap();
    let alpha = store.begin_refresh("alpha").unwrap();
    let beta = store.begin_refresh("beta").unwrap();
    store.forget("alpha").unwrap();
    assert!(store.begin_refresh("alpha").is_err());
    store
        .enroll(
            "alpha",
            "https://alpha.example/runner/v1/",
            &session("alpha-2", 1),
        )
        .unwrap();
    assert!(
        store
            .finish_refresh("alpha", &alpha, &session("alpha-1", 2))
            .is_err()
    );
    assert_eq!(store.begin_refresh("beta").unwrap().request_id, beta.request_id);
    assert!(
        store
            .finish_refresh("beta", &beta, &session("alpha-2", 2))
            .is_err()
    );
    assert!(
        store
            .finish_refresh("beta", &beta, &session("beta-1", 1))
            .is_err()
    );
    store
        .finish_refresh("beta", &beta, &session("beta-1", 2))
        .unwrap();
    assert!(
        store
            .enroll(
                "beta",
                "https://other.example/runner/v1/",
                &session("beta-2", 1)
            )
            .is_err()
    );
}

#[test]
fn versioned_session_rejects_unknown_version_and_secrets_do_not_appear_in_debug() {
    let sample = include_str!("../contracts/v1/session-example.json");
    let good: Session = serde_json::from_str(sample).unwrap();
    assert!(good.validate().is_ok());
    assert!(!format!("{good:?}").contains("fixture-"));
    let mut wrong: serde_json::Value = serde_json::from_str(sample).unwrap();
    wrong["version"] = json!(2);
    assert!(
        serde_json::from_value::<Session>(wrong)
            .unwrap()
            .validate()
            .is_err()
    );
    let temp = tempfile::tempdir().unwrap();
    let store = open(&temp.path().join("state"));
    assert!(
        store
            .enroll("../escape", "https://alpha.example/runner/v1/", &good)
            .is_err()
    );
    assert!(
        store
            .enroll("cleartext", "http://alpha.example/runner/v1/", &good)
            .is_err()
    );
    assert!(
        store
            .enroll(
                "credentials",
                "https://user:secret@alpha.example/runner/v1/",
                &good
            )
            .is_err()
    );
}


#[test]
fn old_binding_without_alias_policy_keeps_single_job_default() {
    let temp=tempfile::tempdir().unwrap();
    let root=temp.path().join("state");
    let store=open(&root);
    store.enroll("legacy","https://alpha.example/runner/v1/",&session("alpha",1)).unwrap();
    let path=root.join("binding-legacy.json");
    let mut saved: serde_json::Value=serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    saved.as_object_mut().unwrap().remove("config");
    saved.as_object_mut().unwrap().remove("incarnation");
    std::fs::write(path,serde_json::to_vec(&saved).unwrap()).unwrap();
    assert_eq!(store.alias_config("legacy").unwrap().capacity,1);
    assert!(store.alias_config("legacy").unwrap().profiles.is_empty());
    assert_eq!(store.begin_refresh("legacy").unwrap().refresh_token,"test-refresh-1");
}
