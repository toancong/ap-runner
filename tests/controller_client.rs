use ap_runner::controller::{Client, Store};

#[tokio::test]
async fn unsupported_controller_never_persists_a_registration() {
    let temp = tempfile::tempdir().unwrap();
    let store = Store::open(&temp.path().join("identities")).unwrap();
    let client = Client::new().unwrap();
    let rejected = client
        .enroll(
            &store,
            "alpha",
            "http://192.0.2.1:1/runner/v1/",
            "safe-fixture-token",
        )
        .await
        .unwrap_err();
    assert!(rejected.to_string().contains("HTTPS"));
    assert!(!rejected.to_string().contains("safe-fixture-token"));
    assert!(store.begin_refresh("alpha").is_err());
}
