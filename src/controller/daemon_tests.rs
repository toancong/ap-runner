use crate::controller::{AliasConfig, Client, OwnedPolicy, Session, Store};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}}, time::{Duration, SystemTime, UNIX_EPOCH}};
use tokio::{io::{AsyncReadExt, AsyncWriteExt}, net::{TcpListener, TcpStream}};

fn now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() }
fn seed(prefix: &str) -> Session {
    serde_json::from_value(session(prefix, "registration", 1)).unwrap()
}
fn session(prefix: &str, registration: &str, generation: usize) -> Value {
    json!({"version":1,"registration_id":registration,"credential_generation":generation,
        "token_type":"Bearer","access_token":format!("{prefix}-access-{generation}"),
        "refresh_token":format!("{prefix}-refresh-{generation}"),"access_expires_at":now()+600,"refresh_expires_at":now()+3600})
}
fn config(capacity: usize) -> AliasConfig {
    // Deliberately mismatched policy: exercise real protected claim, renewal,
    // durable failure receipt and delivery without invoking any provider.
    AliasConfig { capacity, interval_seconds:5,
        profiles:vec![OwnedPolicy { profile:"fixture-json".into(), driver:"openai-compatible".into(), model:"not-allowed".into() }],
        ..Default::default() }
}
#[derive(Default)]
struct Fake {
    generation: AtomicUsize,
    polls: AtomicUsize,
    receipts: AtomicUsize,
    in_receipt: AtomicUsize,
    peak: AtomicUsize,
    release: AtomicBool,
    enrolls: AtomicUsize,
    revoked: AtomicBool,
    legacy: AtomicBool,
    duplicate: AtomicBool,
    fail_receipt_once: AtomicBool,
    cancel_next_renewal: AtomicBool,
    expect_prestart_cancel: AtomicBool,
    receipt_ids: std::sync::Mutex<Vec<String>>,
    latest_capacity: AtomicUsize,
    execute: AtomicBool,
    scoped: AtomicBool,
    scoped_polls: AtomicUsize,
    cli: AtomicBool,
}
async fn http(mut stream: TcpStream, fake: Arc<Fake>, prefix: &'static str) {
    let mut headers = Vec::new();
    while !headers.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8;1];
        stream.read_exact(&mut byte).await.unwrap();
        headers.push(byte[0]);
        assert!(headers.len()<16384);
    }
    let headers = String::from_utf8(headers).unwrap();
    let endpoint = headers.split_whitespace().nth(1).unwrap().rsplit('/').next().unwrap();
    let len = headers.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length: ").map(str::to_owned)).unwrap().parse::<usize>().unwrap();
    let mut bytes=vec![0;len];
    stream.read_exact(&mut bytes).await.unwrap();
    let body: Value=serde_json::from_slice(&bytes).unwrap();
    if !matches!(endpoint,"session"|"enroll") {
        assert!(headers.to_ascii_lowercase().contains(&format!("authorization: bearer {prefix}-access-")));
    }
    let (status, reply) = match endpoint {
        "session" => {
            assert!(body["refresh_token"].as_str().unwrap().starts_with(&format!("{prefix}-refresh-")));
            if fake.revoked.load(Ordering::Acquire) { (403,json!({})) } else {
                let generation=fake.generation.fetch_add(1,Ordering::AcqRel)+2;
                (200,session(prefix,body["registration_id"].as_str().unwrap(),generation))
            }
        },
        "enroll" => {
            fake.enrolls.fetch_add(1,Ordering::AcqRel);
            if body["enrollment_token"]=="deny" {(403,json!({}))}
            else {(200,session(prefix,"replacement-registration",1))}
        },
        "heartbeat" => {
            let capacity=body["capacity"].as_u64().unwrap() as usize;
            if fake.legacy.load(Ordering::Acquire) && capacity>0 { (422,json!({})) }
            else {
                fake.latest_capacity.store(capacity,Ordering::Release);
                (200,json!({"version":1,"registration_id":body["registration_id"],"poll_after_seconds":5,"scoped_poll":fake.scoped.load(Ordering::Acquire)}))
            }
        },
        "poll" => {
            let n=fake.polls.fetch_add(1,Ordering::AcqRel);
            let index = if fake.cli.load(Ordering::Acquire) { 4 } else { 0 };
            let mut offer: Value=serde_json::from_str::<Value>(include_str!("../../tests/fixtures/controller_job_offers.json")).unwrap()[index].clone();
            if fake.scoped.load(Ordering::Acquire) && body.get("profiles").is_some() {
                fake.scoped_polls.fetch_add(1,Ordering::AcqRel);
                assert!(body["profiles"][0]["profile"].is_string());
            }
            let n = if fake.duplicate.load(Ordering::Acquire) { 0 } else { n };
            offer["job_key"]=json!(format!("same-across-origins-{n}"));
            (200,json!({"version":1,"claim":{"offer":offer,"lease_token":format!("proof-{prefix}-{n}"),"lease_expires_at":now()+120}}))
        },
        "renew" => {
            assert!(body["lease_token"].as_str().unwrap().starts_with(&format!("proof-{prefix}-")));
            let cancel=fake.cancel_next_renewal.swap(false,Ordering::AcqRel);
            let mut response=json!({"version":1,"type":"job_control","job_key":body["job_key"],"attempt_id":body["attempt_id"],
                "request_sha256":body["request_sha256"],"revision":body["revision"].as_u64().unwrap()+1,"action":if cancel{"cancel"}else{"continue"}});
            if !cancel {response["lease_expires_at"]=json!(now()+120);}
            (200,response)
        },
        "receipt" => {
            assert!(body["lease_token"].as_str().unwrap().starts_with(&format!("proof-{prefix}-")));
            if fake.expect_prestart_cancel.load(Ordering::Acquire) {
                assert_eq!(body["receipt"]["outcome"],"failed");
                assert_eq!(body["receipt"]["error"]["code"],"controller_cancelled_before_execution");
            } else if fake.execute.load(Ordering::Acquire) {
                assert_eq!(body["receipt"]["outcome"], "completed");
                assert_eq!(body["receipt"]["result"]["json_value"]["summary"], "fixture");
            } else {
                assert_eq!(body["receipt"]["outcome"],"failed");
                assert_eq!(body["receipt"]["error"]["code"],"probe_policy_denied");
            }
            fake.receipt_ids.lock().unwrap().push(body["receipt"]["receipt_id"].as_str().unwrap().to_owned());
            fake.receipts.fetch_add(1,Ordering::AcqRel);
            let active=fake.in_receipt.fetch_add(1,Ordering::AcqRel)+1;
            fake.peak.fetch_max(active,Ordering::AcqRel);
            while !fake.release.load(Ordering::Acquire) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            fake.in_receipt.fetch_sub(1,Ordering::AcqRel);
            if fake.fail_receipt_once.swap(false,Ordering::AcqRel) { (503,json!({})) }
            else { (200,json!({"version":1,"accepted":true})) }
        },
        _=>panic!("unexpected endpoint"),
    };
    let reply=reply.to_string();
    stream.write_all(format!("HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",reply.len()).as_bytes()).await.unwrap();
}
async fn server(prefix: &'static str) -> (String,Arc<Fake>,tokio::task::JoinHandle<()>) {
    let listener=TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url=format!("http://{}/runner/v1/",listener.local_addr().unwrap());
    let fake=Arc::new(Fake::default());
    let data=Arc::clone(&fake);
    let task=tokio::spawn(async move {
        loop {
            let (stream,_)=listener.accept().await.unwrap();
            tokio::spawn(http(stream,Arc::clone(&data),prefix));
        }
    });
    (url,fake,task)
}
async fn wait(mut predicate: impl FnMut()->bool) {
    tokio::time::timeout(Duration::from_secs(12),async {
        while !predicate() { tokio::time::sleep(Duration::from_millis(50)).await; }
    }).await.expect("controller fixture condition timed out");
}
fn daemon(path: PathBuf, alias: &'static str, stop: Arc<AtomicBool>) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    tokio::spawn(async move {
        let mut client=Client::new()?;
        client.1=Some(Arc::new(FixtureProvider::default()));
        let store=Store::open(&path)?;
        client.run_alias(&store,alias,stop).await
    })
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
async fn independent_capacity_shrink_drain_replace_and_other_alias() {
    let (a_url,a,a_server)=server("alpha").await;
    let (b_url,b,b_server)=server("beta").await;
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let store=Store::open(&path).unwrap();
    store.enroll("alpha",&a_url,&seed("alpha")).unwrap();
    store.enroll("beta",&b_url,&seed("beta")).unwrap();
    store.configure_alias("alpha",config(4)).unwrap();
    store.configure_alias("beta",config(2)).unwrap();
    let stop_a=Arc::new(AtomicBool::new(false));
    let stop_b=Arc::new(AtomicBool::new(false));
    let a_daemon=daemon(path.clone(),"alpha",stop_a.clone());
    let b_daemon=daemon(path.clone(),"beta",stop_b.clone());
    wait(||a.in_receipt.load(Ordering::Acquire)==4 && b.in_receipt.load(Ordering::Acquire)==2).await;
    assert_eq!(a.polls.load(Ordering::Acquire),4);
    assert_eq!(b.polls.load(Ordering::Acquire),2);
    assert_eq!(a.generation.load(Ordering::Acquire),1);
    assert_eq!(b.generation.load(Ordering::Acquire),1);
    wait(||store.alias_info("alpha").unwrap().active==4 && store.alias_info("beta").unwrap().active==2).await;
    store.configure_alias("alpha",config(1)).unwrap();
    wait(||a.latest_capacity.load(Ordering::Acquire)==1).await;
    assert_eq!(a.in_receipt.load(Ordering::Acquire),4);
    assert_eq!(a.polls.load(Ordering::Acquire),4);
    // Replacement fails atomically: it waits for old work to drain, then
    // uses the new token; the other origin's work remains untouched.
    let replacement_path=path.clone();
    let replace_url=a_url.clone();
    let replace=tokio::spawn(async move {
        Client::new()?.enroll_configured(&Store::open(&replacement_path)?,"alpha",&replace_url,"deny",config(1),true).await
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(a.enrolls.load(Ordering::Acquire),0);
    a.release.store(true,Ordering::Release);
    assert!(replace.await.unwrap().is_err());
    assert_eq!(store.alias_info("alpha").unwrap().registration_id,"registration");
    assert_eq!(store.alias_config("alpha").unwrap().capacity,1);
    assert_eq!(b.in_receipt.load(Ordering::Acquire),2);
    // After the failed replacement the same alias can be registered again.
    Client::new().unwrap().enroll_configured(&store,"alpha",&a_url,"new-token",config(1),true).await.unwrap();
    assert_eq!(store.alias_info("alpha").unwrap().registration_id,"replacement-registration");
    assert_eq!(store.alias_info("beta").unwrap().registration_id,"registration");
    assert_eq!(store.alias_config("alpha").unwrap().capacity,1);
    stop_a.store(true,Ordering::Release);
    stop_b.store(true,Ordering::Release);
    b.release.store(true,Ordering::Release);
    a_daemon.await.unwrap().unwrap();
    b_daemon.await.unwrap().unwrap();
    store.forget_drained("alpha").await.unwrap();
    assert_eq!(store.aliases().unwrap(),vec!["beta"]);
    assert_eq!(a.peak.load(Ordering::Acquire),4);
    assert_eq!(b.peak.load(Ordering::Acquire),2);
    a_server.abort(); b_server.abort();
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn legacy_heartbeat_keeps_single_claim_and_revoked_alias_stops() {
    let (url,fake,server)=server("legacy").await;
    fake.legacy.store(true,Ordering::Release);
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let store=Store::open(&path).unwrap();
    store.enroll("legacy",&url,&seed("legacy")).unwrap();
    store.configure_alias("legacy",config(4)).unwrap();
    let stop=Arc::new(AtomicBool::new(false));
    let service=daemon(path.clone(),"legacy",stop.clone());
    wait(||fake.in_receipt.load(Ordering::Acquire)==1).await;
    assert_eq!(fake.polls.load(Ordering::Acquire),1);
    let info=store.alias_info("legacy").unwrap();
    assert_eq!(info.status,"connected_legacy");
    assert_eq!(info.advertised_capacity,None);
    // Reset the service; rejection of the current refresh is terminal, not
    // an implicit re-enrollment with an already consumed secret.
    stop.store(true,Ordering::Release);
    fake.release.store(true,Ordering::Release);
    service.await.unwrap().unwrap();
    fake.revoked.store(true,Ordering::Release);
    let stop=Arc::new(AtomicBool::new(false));
    let service=daemon(path,"legacy",stop.clone());
    wait(||store.alias_info("legacy").unwrap().status=="registration_revoked_or_invalid").await;
    assert_eq!(fake.enrolls.load(Ordering::Acquire),0);
    stop.store(true,Ordering::Release);
    service.await.unwrap().unwrap();
    server.abort();
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
async fn duplicate_concurrent_claim_keeps_one_immutable_receipt() {
    let (url,fake,server)=server("duplicate").await;
    fake.duplicate.store(true,Ordering::Release);
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let store=Store::open(&path).unwrap();
    store.enroll("duplicate",&url,&seed("duplicate")).unwrap();
    store.configure_alias("duplicate",config(4)).unwrap();
    let stop=Arc::new(AtomicBool::new(false));
    let service=daemon(path,"duplicate",stop.clone());
    wait(||fake.polls.load(Ordering::Acquire)==4 && fake.in_receipt.load(Ordering::Acquire)==1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(fake.receipts.load(Ordering::Acquire),1);
    fake.release.store(true,Ordering::Release);
    wait(||fake.receipts.load(Ordering::Acquire)>=4).await;
    stop.store(true,Ordering::Release);
    service.await.unwrap().unwrap();
    let ids=fake.receipt_ids.lock().unwrap();
    assert!(ids.iter().all(|id| id==&ids[0]));
    server.abort();
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
async fn clearing_profiles_stops_new_claims_but_retained_receipt_is_delivered() {
    let (url,fake,server)=server("clear").await;
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let store=Store::open(&path).unwrap();
    store.enroll("clear",&url,&seed("clear")).unwrap();
    store.configure_alias("clear",config(1)).unwrap();
    let stop=Arc::new(AtomicBool::new(false));
    let service=daemon(path,"clear",stop.clone());
    wait(||fake.in_receipt.load(Ordering::Acquire)==1).await;
    let mut cleared=config(1);
    cleared.profiles.clear();
    store.configure_alias("clear",cleared).unwrap();
    wait(||store.alias_info("clear").unwrap().status=="needs_configuration").await;
    fake.fail_receipt_once.store(true,Ordering::Release);
    fake.release.store(true,Ordering::Release);
    wait(||fake.receipts.load(Ordering::Acquire)==2).await;
    stop.store(true,Ordering::Release);
    service.await.unwrap().unwrap();
    assert_eq!(fake.polls.load(Ordering::Acquire),1);
    let ids=fake.receipt_ids.lock().unwrap();
    assert_eq!(ids[0],ids[1]);
    server.abort();
}

#[test]
fn shared_provider_permissions_are_opt_in_and_alias_overrides_are_preserved() {
    let tmp = tempfile::tempdir().unwrap();
    let store = Store::open(&tmp.path().join("state")).unwrap();
    let shared = vec![OwnedPolicy { profile:"existing".into(), driver:"codex".into(), model:"*".into() }];
    store.configure_shared_profiles(shared.clone()).unwrap();
    assert_eq!(store.resolved_profiles(&AliasConfig::default()).unwrap(), shared);
    let isolated = AliasConfig { inherit_shared:false, ..Default::default() };
    assert!(store.resolved_profiles(&isolated).unwrap().is_empty());
    let explicit = config(2);
    assert_eq!(store.resolved_profiles(&explicit).unwrap(), explicit.profiles);
}


/// Only available in the unit-test binary. Launch a real child under the same
/// Process guard as provider adapters, then keep its stdin open until release.
/// No credentials, sandbox bypass in production, or model requests.
#[derive(Default)]
pub(super) struct FixtureProvider {
    active: AtomicUsize,
    peak: AtomicUsize,
    release: AtomicBool,
}

impl FixtureProvider {
    pub(super) async fn execute(&self, job: &crate::execution::Job) -> anyhow::Result<Value> {
        let scratch = tempfile::tempdir()?;
        let mut command = tokio::process::Command::new("/bin/sh");
        command.args(["-ec", "printf ready > started; read line; test \"$line\" = release; printf '{\"summary\":\"fixture\"}' > result.json"])
            .current_dir(scratch.path()).stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null())
            .process_group(0).kill_on_drop(true);
        let mut child = crate::managed_jail::Process::start(&mut command)?;
        let mut input = child.take_stdin().unwrap();
        wait(||scratch.path().join("started").is_file()).await;
        let active = self.active.fetch_add(1, Ordering::AcqRel) + 1;
        self.peak.fetch_max(active, Ordering::AcqRel);
        struct Running<'a>(&'a AtomicUsize);
        impl Drop for Running<'_> { fn drop(&mut self) { self.0.fetch_sub(1, Ordering::AcqRel); } }
        let _running = Running(&self.active);
        while !self.release.load(Ordering::Acquire) { tokio::time::sleep(Duration::from_millis(20)).await; }
        input.write_all(b"release\n").await?;
        input.shutdown().await?;
        anyhow::ensure!(child.wait().await?.success(), "fixture child failed");
        let text = std::fs::read_to_string(scratch.path().join("result.json"))?;
        Ok(json!({"outcome":"completed","text":text,"meta":{"model":job.model}}))
    }
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
async fn six_provider_processes_overlap_before_any_receipt() {
    let (a_url,a,a_server)=server("overlap-a").await;
    let (b_url,b,b_server)=server("overlap-b").await;
    for fake in [&a,&b] { fake.execute.store(true,Ordering::Release); fake.scoped.store(true,Ordering::Release); fake.release.store(true,Ordering::Release); }
    let tmp=tempfile::tempdir().unwrap();
    let store=Store::open(&tmp.path().join("state")).unwrap();
    let fixture=Arc::new(FixtureProvider::default());
    let mut client=Client::new().unwrap();
    client.1=Some(fixture.clone());
    let stop_a=Arc::new(AtomicBool::new(false));
    let stop_b=Arc::new(AtomicBool::new(false));
    for (alias,url,capacity) in [("overlap-a",&a_url,4),("overlap-b",&b_url,2)] {
        store.enroll(alias,url,&seed(alias)).unwrap();
        let mut config=config(capacity);
        config.profiles[0].model="*".into();
        store.configure_alias(alias,config).unwrap();
    }
    let run=|alias:&'static str,stop:Arc<AtomicBool>| {
        let path=store.state.root().to_owned();
        let client=client.clone();
        tokio::spawn(async move { client.run_alias(&Store::open(&path)?,alias,stop).await })
    };
    let first=run("overlap-a",stop_a.clone());
    let second=run("overlap-b",stop_b.clone());
    wait(||fixture.active.load(Ordering::Acquire)==6).await;
    assert_eq!(fixture.peak.load(Ordering::Acquire),6);
    wait(||store.alias_info("overlap-a").unwrap().executing == 4 && store.alias_info("overlap-b").unwrap().executing == 2).await;
    assert_eq!(a.polls.load(Ordering::Acquire),4);
    assert_eq!(b.polls.load(Ordering::Acquire),2);
    assert_eq!(a.scoped_polls.load(Ordering::Acquire),4);
    assert_eq!(b.scoped_polls.load(Ordering::Acquire),2);
    assert_eq!(a.receipts.load(Ordering::Acquire)+b.receipts.load(Ordering::Acquire),0);

    // Status is an observation, not execution authority. A failed atomic
    // status replacement must not kill in-flight provider processes.
    let status_path = store.status_path("overlap-a").unwrap();
    let mut unavailable = false;
    for _ in 0..20 {
        match std::fs::remove_file(&status_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("remove fixture status: {e}"),
        }
        match std::fs::create_dir(&status_path) {
            Ok(()) => { unavailable = true; break; }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => panic!("make unavailable fixture status: {e}"),
        }
    }
    assert!(unavailable, "could not inject unavailable status file");
    tokio::time::sleep(Duration::from_millis(650)).await;
    assert!(!first.is_finished());
    assert_eq!(fixture.active.load(Ordering::Acquire),6);
    std::fs::remove_dir(&status_path).unwrap();
    wait(||store.alias_info("overlap-a").unwrap().executing==4).await;

    // A stale/corrupt durable ticket in another slot must stop new admission
    // for its controller, not drop the JoinSet and terminate live processes.
    let binding = store.binding("overlap-a").unwrap();
    let dir = store.state.root().join("controller-outboxes").join("overlap-a")
        .join(binding.incarnation.as_deref().unwrap()).join(&binding.registration_id).join("slot-255");
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let ticket = dir.join("probe-outbox-overlap-a.json");
    crate::state::State::write(&ticket, &json!({"damaged_ticket":true})).unwrap();
    wait(||store.alias_info("overlap-a").unwrap().status=="recovery_unavailable").await;
    assert!(!first.is_finished());
    assert!(!second.is_finished());
    assert_eq!(fixture.active.load(Ordering::Acquire),6);
    assert_eq!(a.polls.load(Ordering::Acquire),4);
    assert_eq!(b.polls.load(Ordering::Acquire),2);
    assert_eq!(store.alias_info("overlap-b").unwrap().status,"connected");
    let mut expanded = store.alias_config("overlap-a").unwrap();
    expanded.capacity=5;
    store.configure_alias("overlap-a",expanded.clone()).unwrap();
    wait(||store.alias_info("overlap-a").unwrap().config.capacity==5
        && store.alias_info("overlap-a").unwrap().advertised_capacity==Some(4)).await;
    assert_eq!(a.polls.load(Ordering::Acquire),4, "corrupt recovery must not claim spare capacity");
    expanded.capacity=4;
    store.configure_alias("overlap-a",expanded).unwrap();
    // External repair of the fixture only; production does not discard an
    // unreadable durable ticket, and resumes only after it is readable.
    std::fs::remove_file(ticket).unwrap();
    wait(||store.alias_info("overlap-a").unwrap().status=="connected").await;
    stop_a.store(true,Ordering::Release);
    stop_b.store(true,Ordering::Release);
    fixture.release.store(true,Ordering::Release);
    first.await.unwrap().unwrap(); second.await.unwrap().unwrap();
    assert_eq!(a.receipts.load(Ordering::Acquire),4);
    assert_eq!(b.receipts.load(Ordering::Acquire),2);
    a_server.abort(); b_server.abort();
}

#[tokio::test(flavor="multi_thread",worker_threads=4)]
async fn same_native_account_is_reserved_before_poll_across_aliases() {
    let (a_url,a,a_server)=server("serial-a").await;
    let (b_url,b,b_server)=server("serial-b").await;
    for fake in [&a,&b] { fake.execute.store(true,Ordering::Release); fake.cli.store(true,Ordering::Release); fake.release.store(true,Ordering::Release); }
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let store=Store::open(&path).unwrap();
    crate::state::State::write(&store.state.path("cli-providers","fixture-json").unwrap(),
        &json!({"driver":"codex","home":"/home/provider","executable":"/usr/local/bin/codex","version":"codex-cli 0.180.0"})).unwrap();
    for (alias,url) in [("serial-a",&a_url),("serial-b",&b_url)] {
        store.enroll(alias,url,&seed(alias)).unwrap();
        let mut config=config(4);
        config.profiles[0].driver="codex".into(); config.profiles[0].model="fixture-model".into();
        store.configure_alias(alias,config).unwrap();
    }
    let fixture=Arc::new(FixtureProvider::default());
    let mut client=Client::new().unwrap(); client.1=Some(fixture.clone());
    let run=|alias:&'static str,stop:Arc<AtomicBool>| {
        let path=path.clone(); let client=client.clone();
        tokio::spawn(async move { client.run_alias(&Store::open(&path)?,alias,stop).await })
    };
    let stop_a=Arc::new(AtomicBool::new(false)); let stop_b=Arc::new(AtomicBool::new(false));
    let first=run("serial-a",stop_a.clone()); let second=run("serial-b",stop_b.clone());
    wait(||fixture.active.load(Ordering::Acquire)==1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(a.polls.load(Ordering::Acquire)+b.polls.load(Ordering::Acquire),1);
    assert_eq!(fixture.peak.load(Ordering::Acquire),1);
    assert!(store.state.lock("cli-subscription").is_err(),"auth mutation cannot race a live job");
    stop_a.store(true,Ordering::Release); stop_b.store(true,Ordering::Release);
    fixture.release.store(true,Ordering::Release);
    first.await.unwrap().unwrap(); second.await.unwrap().unwrap();
    assert_eq!(a.receipts.load(Ordering::Acquire)+b.receipts.load(Ordering::Acquire),1);
    a_server.abort(); b_server.abort();
}

#[tokio::test]
async fn configured_but_missing_provider_never_advertises_or_polls() {
    let (url,fake,server)=server("not-ready").await;
    let tmp=tempfile::tempdir().unwrap();
    let store=Store::open(&tmp.path().join("state")).unwrap();
    store.enroll("not-ready",&url,&seed("not-ready")).unwrap();
    let mut configuration=config(4);
    configuration.profiles[0].profile=format!("missing-{}",uuid::Uuid::new_v4());
    store.configure_alias("not-ready",configuration).unwrap();
    let stop=Arc::new(AtomicBool::new(false));
    let signal=stop.clone(); let path=store.state.root().to_owned();
    let service=tokio::spawn(async move { Client::new()?.run_alias(&Store::open(&path)?,"not-ready",signal).await });
    wait(||store.alias_info("not-ready").unwrap().status=="provider_unavailable").await;
    let info=store.alias_info("not-ready").unwrap();
    assert_eq!(info.config.capacity,4);
    assert_eq!(info.effective_capacity,0);
    assert_eq!(info.advertised_capacity,Some(0));
    assert_eq!(fake.polls.load(Ordering::Acquire),0);
    stop.store(true,Ordering::Release); service.await.unwrap().unwrap(); server.abort();
}

#[test]
fn scoped_rejection_survives_restart_before_any_provider_start() {
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let outbox=crate::controller_probe::ProbeOutbox::open(&path).unwrap();
    let offer=serde_json::from_str::<Value>(include_str!("../../tests/fixtures/controller_job_offers.json")).unwrap()[0].clone();
    outbox.save_scoped("alias","registration",&offer,"proof",now()+120,true).unwrap();
    drop(outbox);
    let pending=crate::controller_probe::ProbeOutbox::open(&path).unwrap().load("alias","registration").unwrap().unwrap();
    assert!(pending.scope_denied);
}

#[tokio::test]
async fn scope_aware_controller_cannot_choose_another_allowed_but_unreserved_profile() {
    let (url,fake,server)=server("scope-denied").await;
    fake.scoped.store(true,Ordering::Release);
    let tmp=tempfile::tempdir().unwrap();
    let store=Store::open(&tmp.path().join("state")).unwrap();
    store.enroll("scope-denied",&url,&seed("scope-denied")).unwrap();
    let mut cfg=config(1);
    cfg.profiles[0].profile="other-profile".into();
    cfg.profiles[0].model="*".into();
    cfg.profiles.push(OwnedPolicy { profile:"fixture-json".into(),driver:"openai-compatible".into(),model:"fixture-model".into() });
    store.configure_alias("scope-denied",cfg).unwrap();
    let stop=Arc::new(AtomicBool::new(false));
    let signal=stop.clone(); let path=store.state.root().to_owned();
    let fixture=Arc::new(FixtureProvider::default());
    let mut client=Client::new().unwrap(); client.1=Some(fixture.clone());
    let service=tokio::spawn(async move { client.run_alias(&Store::open(&path)?,"scope-denied",signal).await });
    wait(||fake.in_receipt.load(Ordering::Acquire)==1).await;
    assert_eq!(fake.scoped_polls.load(Ordering::Acquire),1);
    assert_eq!(fixture.peak.load(Ordering::Acquire),0);
    stop.store(true,Ordering::Release); fake.release.store(true,Ordering::Release);
    service.await.unwrap().unwrap(); server.abort();
}

#[tokio::test]
async fn prestart_authoritative_cancellation_survives_duplicate_offer_and_restart() {
    let (url,fake,server)=server("cancel").await;
    fake.duplicate.store(true,Ordering::Release);
    fake.cancel_next_renewal.store(true,Ordering::Release);
    fake.expect_prestart_cancel.store(true,Ordering::Release);
    fake.release.store(true,Ordering::Release);
    let temp=tempfile::tempdir().unwrap();
    let path=temp.path().join("state");
    let store=Store::open(&path).unwrap();
    store.enroll("cancel",&url,&seed("cancel")).unwrap();
    let offer:Value=serde_json::from_str::<Value>(include_str!("../../tests/fixtures/controller_job_offers.json")).unwrap()[0].clone();
    let request:Value=serde_json::from_str(offer["request_json"].as_str().unwrap()).unwrap();
    let policy=crate::controller_probe::ProbePolicy {
        profile:request["provider"]["resolution"]["ref"].as_str().unwrap(),
        driver:request["provider"]["driver"].as_str().unwrap(),
        model:request["provider"]["model"].as_str().unwrap(),
    };
    let fixture=Arc::new(FixtureProvider::default());
    fixture.release.store(true,Ordering::Release);
    let mut client=Client::new().unwrap();
    client.1=Some(fixture.clone());
    assert!(client.run_json_job(&store,"cancel",&policy).await.is_err());
    let ledger=crate::controller_jobs::JobLedger::open(&path).unwrap();
    let scope=store.job_scope("cancel").unwrap();
    let record=ledger.get(&scope,"same-across-origins-0").unwrap().unwrap();
    assert_eq!(record.receipt().unwrap()["error"]["code"],"controller_cancelled_before_execution");
    let id=record.receipt().unwrap()["receipt_id"].as_str().unwrap().to_owned();
    // Reconstruct client/store, then deliberately re-offer a cancelled identity:
    // settlement may be replayed, provider execution may not.
    let mut client=Client::new().unwrap();
    client.1=Some(fixture.clone());
    let store=Store::open(&path).unwrap();
    assert!(client.run_json_job(&store,"cancel",&policy).await.unwrap());
    assert_eq!(fixture.peak.load(Ordering::Acquire),0);
    assert_eq!(*fake.receipt_ids.lock().unwrap(),vec![id]);
    server.abort();
}

#[test]
fn resource_pressure_regression_runs_in_isolated_process() {
    let status=std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored","--exact","controller::daemon_tests::resource_pressure_helper","--nocapture"])
        .env("RUNNER_MIN_FREE_DISK_BYTES",u64::MAX.to_string()).status().unwrap();
    assert!(status.success());
}

#[tokio::test(flavor="multi_thread",worker_threads=2)]
#[ignore="executed by resource_pressure_regression_runs_in_isolated_process with private environment"]
async fn resource_pressure_helper() {
    let (url,fake,server)=server("pressure").await;
    fake.release.store(true,Ordering::Release);
    let tmp=tempfile::tempdir().unwrap();
    let path=tmp.path().join("state");
    let store=Store::open(&path).unwrap();
    store.enroll("pressure",&url,&seed("pressure")).unwrap();
    store.configure_alias("pressure",config(2)).unwrap();
    // Prepare an already settled job with an unacknowledged ticket. Resource
    // pressure must not block transmission of its durable receipt.
    let binding=store.binding("pressure").unwrap();
    let mut offer:Value=serde_json::from_str::<Value>(include_str!("../../tests/fixtures/controller_job_offers.json")).unwrap()[0].clone();
    offer["job_key"]=json!("pressure-settled");
    let scope=store.job_scope("pressure").unwrap();
    let ledger=crate::controller_jobs::JobLedger::open(&path).unwrap();
    ledger.accept_offer(&scope,&offer).unwrap();
    let receipt=crate::controller_probe::error_receipt(&offer,"failed","probe_policy_denied","validation","operator_action");
    ledger.commit_receipt(&scope,&receipt).unwrap();
    let outbox=crate::controller_probe::ProbeOutbox::for_slot(&path,"pressure",&binding.registration_id,binding.incarnation.as_deref(),0).unwrap();
    outbox.save("pressure",&binding.registration_id,&offer,"proof-pressure-0",now()+120).unwrap();
    let stop=Arc::new(AtomicBool::new(false));
    let service=daemon(path.clone(),"pressure",stop.clone());
    wait(||store.alias_info("pressure").is_ok_and(|info|info.status=="resource_unavailable")).await;
    wait(||fake.receipts.load(Ordering::Acquire)==1).await;
    assert_eq!(fake.latest_capacity.load(Ordering::Acquire),0);
    assert_eq!(fake.polls.load(Ordering::Acquire),0);
    stop.store(true,Ordering::Release);
    service.await.unwrap().unwrap();
    server.abort();
}
