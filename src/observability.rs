//! Sanitized, bounded operator observations, not an execution scheduler.
use crate::state::State;
use anyhow::{Result, Context};
use serde::{Deserialize, Serialize};
use serde_json::{Value,json};
use std::{fs,time::Duration};

#[derive(Serialize, Deserialize)]
struct DaemonIdentity { pid:u32, start_ticks:u64 }

fn process_start(pid:u32)->Option<u64> {
    let text=fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    text.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

pub(crate) fn record_daemon(state:&State)->Result<()> {
    let pid=std::process::id();
    let start_ticks=process_start(pid).context("cannot observe daemon process identity")?;
    State::write(&state.root().join("daemon-observation.json"), &DaemonIdentity{pid,start_ticks})
}

pub(crate) fn daemon_uptime(state:&State,running:bool)->(Option<u32>,Option<u64>) {
    if !running {return (None,None);}
    let Some(identity)=State::read::<DaemonIdentity>(&state.root().join("daemon-observation.json")).ok() else {return (None,None);};
    if process_start(identity.pid)!=Some(identity.start_ticks) {return (None,None);}
    let ticks=unsafe{libc::sysconf(libc::_SC_CLK_TCK)};
    let up=fs::read_to_string("/proc/uptime").ok().and_then(|s|s.split_whitespace().next()?.parse::<f64>().ok());
    let uptime=up.filter(|_|ticks>0).map(|up|(up-identity.start_ticks as f64/ticks as f64).max(0.0) as u64);
    (Some(identity.pid),uptime)
}

pub(crate) async fn service_status()->Value {
    let result=tokio::time::timeout(Duration::from_secs(2),tokio::process::Command::new("/usr/bin/systemctl")
        .args(["show","ap-runner-native.service","--property=LoadState","--property=ActiveState","--property=SubState"])
        .kill_on_drop(true).output()).await;
    let Ok(Ok(output))=result else {return Value::Null;};
    if !output.status.success() || output.stdout.len()>4096 {return Value::Null;}
    let Ok(text)=std::str::from_utf8(&output.stdout) else {return Value::Null;};
    let mut status=json!({});
    for line in text.lines() {
        let Some((field,value))=line.split_once('=') else {continue;};
        if matches!(field,"LoadState"|"ActiveState"|"SubState") && value.len()<=64
            && value.bytes().all(|b|b.is_ascii_alphanumeric()||b==b'-') {
            status[field]=json!(value);
        }
    }
    if status.as_object().is_none_or(|m|m.is_empty()) {Value::Null} else {status}
}

/// Correlate only validated opaque IDs and fixed stage labels; no provider
/// payload, bearer, lease, local path, prompt, tool args or vendor messages.
pub(crate) fn job_log(alias:&str, registration:&str, offer:&Value, stage:&str) {
    if State::validate_id(alias).is_err() || !crate::controller_jobs::opaque(registration) {return;}
    let Some(job)=offer["job_key"].as_str().filter(|s|crate::controller_jobs::opaque(s)) else {return;};
    let Some(attempt)=offer["attempt_id"].as_str().filter(|s|crate::controller_jobs::opaque(s)) else {return;};
    let driver=offer["request_json"].as_str().and_then(|s|crate::controller_jobs::parse_unique(s).ok())
        .and_then(|v|v["provider"]["driver"].as_str().filter(|s|crate::controller_jobs::opaque(s)).map(str::to_owned));
    eprintln!("[alias:{alias}] {}",json!({"registration":registration,"job_key":job,"attempt_id":attempt,
        "provider":driver,"stage":stage}));
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn daemon_uptime_validates_process_identity_and_never_invents_stale_uptime() {
        let dir=tempfile::tempdir().unwrap();
        let state=State::open(&dir.path().join("state")).unwrap();
        assert_eq!(daemon_uptime(&state,true),(None,None));
        record_daemon(&state).unwrap();
        let (pid,up)=daemon_uptime(&state,true);
        assert_eq!(pid,Some(std::process::id()));
        assert!(up.is_some());
        assert_eq!(daemon_uptime(&state,false),(None,None));
        State::write(&state.root().join("daemon-observation.json"),&DaemonIdentity{pid:std::process::id(),start_ticks:0}).unwrap();
        assert_eq!(daemon_uptime(&state,true),(None,None));
    }
}
