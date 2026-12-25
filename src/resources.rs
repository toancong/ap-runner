//! Operator-owned admission thresholds. A pressure gate never lends slots
//! across aliases or reserves a global pool; durable receipt delivery continues.
use anyhow::{Context, Result, ensure};
use std::{fs, path::Path, os::unix::ffi::OsStrExt};

pub(crate) fn env_limit(name: &str, default: u64, ceiling: u64) -> Result<u64> {
    let limit = match std::env::var(name) {
        Ok(value) => value.parse::<u64>().context("invalid resource limit")?,
        Err(std::env::VarError::NotPresent) => default,
        Err(_) => anyhow::bail!("invalid resource limit"),
    };
    ensure!((1..=ceiling).contains(&limit), "invalid resource limit");
    Ok(limit)
}

fn disk_free(path: &Path) -> Result<u64> {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let info = unsafe { info.assume_init() };
    Ok(info.f_bavail.saturating_mul(info.f_frsize))
}

fn headroom(maximum: &str, current: &str) -> Result<Option<u64>> {
    if maximum.trim() == "max" { return Ok(None); }
    Ok(Some(maximum.trim().parse::<u64>()?.saturating_sub(current.trim().parse()?)))
}

fn cgroup_headroom(resource: &str) -> Result<Option<u64>> {
    let groups = fs::read_to_string("/proc/self/cgroup")?;
    let Some(relative) = groups.lines().find_map(|line| line.strip_prefix("0::/")) else { return Ok(None); };
    let root = Path::new("/sys/fs/cgroup");
    let group = root.join(relative);
    let mut minimum = None::<u64>;
    for dir in group.ancestors().take_while(|p| p.starts_with(root)) {
        let max = dir.join(format!("{resource}.max"));
        let current = dir.join(format!("{resource}.current"));
        // A controller not enabled at this level has no local cap.
        match fs::read_to_string(max) {
            Ok(max) => if let Some(remaining) = headroom(&max, &fs::read_to_string(current)?)? {
                minimum = Some(minimum.map_or(remaining, |n| n.min(remaining)));
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
            Err(error) => return Err(error.into()),
        }
    }
    Ok(minimum)
}

fn memory_free() -> Result<u64> {
    let info = fs::read_to_string("/proc/meminfo")?;
    let kb = info.lines().find_map(|line| line.strip_prefix("MemAvailable:"))
        .and_then(|value| value.split_whitespace().next())
        .context("missing host memory telemetry")?.parse::<u64>()?;
    let host = kb.saturating_mul(1024);
    Ok(cgroup_headroom("memory")?.map_or(host, |n| n.min(host)))
}

pub(crate) fn admission_ready(state: &Path) -> bool {
    (|| -> Result<bool> {
        let disk = env_limit("RUNNER_MIN_FREE_DISK_BYTES", 64*1024*1024, u64::MAX)?;
        let memory = env_limit("RUNNER_MIN_FREE_MEMORY_BYTES", 128*1024*1024, u64::MAX)?;
        let pids = env_limit("RUNNER_MIN_FREE_PIDS", 8, 65536)?;
        Ok(disk_free(state)? >= disk && disk_free(Path::new("/tmp"))? >= disk
            && memory_free()? >= memory && cgroup_headroom("pids")?.is_none_or(|n| n >= pids))
    })().unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn resource_limits_use_saturating_headroom_and_do_not_invent_capacity() {
        assert_eq!(headroom("100", "120").unwrap(), Some(0));
        assert_eq!(headroom("100", "90").unwrap(), Some(10));
        assert_eq!(headroom("max", "900").unwrap(), None);
        assert!(headroom("invalid", "0").is_err());
        let dir = tempfile::tempdir().unwrap();
        assert!(disk_free(dir.path()).unwrap() > 0);
        assert!(disk_free(&dir.path().join("not-present")).is_err());
    }
}

/// Count logical bytes and bound directory traversal. Descend only through
/// opened, non-symlink directory descriptors; a job cannot turn a scan into
/// a read of its host's filesystem by renaming a path or inserting a symlink.
fn workspace_usage(root: &Path, quota: u64) -> Result<u64> {
    use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
    fn visit(dir: fs::File, depth: usize, remaining: &mut u64, entries: &mut usize) -> Result<()> {
        ensure!(depth <= 64, "workspace nesting exceeds limit");
        let path = format!("/proc/self/fd/{}", dir.as_raw_fd());
        for item in fs::read_dir(path)? {
            let item = item?;
            *entries = entries.checked_sub(1).context("workspace entry limit exceeded")?;
            let path = item.path();
            let m = match fs::symlink_metadata(&path) {
                Ok(m) => m,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
            };
            if m.is_dir() {
                let child = match fs::OpenOptions::new().read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC).open(path) {
                    Ok(f) => f,
                    Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)) => continue,
                    Err(e) => return Err(e.into()),
                };
                visit(child, depth + 1, remaining, entries)?;
            } else if m.is_file() {
                *remaining = remaining.checked_sub(m.len()).context("workspace byte limit exceeded")?;
            }
        }
        Ok(())
    }
    let root = fs::OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC).open(root)?;
    let mut remaining = quota;
    visit(root, 0, &mut remaining, &mut 100_000)?;
    Ok(quota - remaining)
}

pub(crate) fn workspace_limit() -> Result<u64> {
    env_limit("RUNNER_WORKSPACE_MAX_BYTES", 768 * 1024 * 1024, 32 * 1024 * 1024 * 1024)
}

pub(crate) fn check_workspace(path: &Path) -> Result<()> {
    workspace_usage(path, workspace_limit()?)?;
    Ok(())
}

/// A checked per-attempt quota, not a filesystem reservation. The host/service
/// filesystem remains hard-bounded separately. A quota breach drops execution
/// through the same owned-process and lease guard; it never retries a provider.
pub(crate) async fn guard_workspace<T>(path: &Path, work: impl std::future::Future<Output=Result<T>>) -> Result<T> {
    guard_workspace_limit(path,workspace_limit()?,work).await
}

pub(crate) async fn guard_workspace_limit<T>(path:&Path, limit:u64, work:impl std::future::Future<Output=Result<T>>)->Result<T> {
    workspace_usage(path,limit)?;
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    tokio::pin!(work);
    loop {
        tokio::select! {
            result = &mut work => {
                workspace_usage(path,limit)?;
                return result;
            }
            _ = tick.tick() => {
                let path = path.to_owned();
                tokio::task::spawn_blocking(move || workspace_usage(&path,limit)).await??;
            }
        }
    }
}

pub(crate) fn output_limit(default: usize) -> Result<usize> {
    Ok(env_limit("RUNNER_MAX_OUTPUT_BYTES", default as u64, 1024 * 1024)?.min(default as u64) as usize)
}

#[cfg(test)]
#[test]
fn checked_workspace_quota_does_not_follow_host_links() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("work");
    fs::create_dir(&workspace).unwrap();
    fs::write(tmp.path().join("outside"), vec![0; 100]).unwrap();
    fs::create_dir(workspace.join("nested")).unwrap();
    fs::write(workspace.join("nested/file"), b"1234").unwrap();
    std::os::unix::fs::symlink(tmp.path(), workspace.join("link")).unwrap();
    assert_eq!(workspace_usage(&workspace, 4).unwrap(), 4);
    assert!(workspace_usage(&workspace, 3).is_err());
}

#[cfg(test)]
#[tokio::test]
async fn growing_workspace_interrupts_owned_attempt_instead_of_returning_success() {
    use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
    struct Flag(Arc<AtomicBool>);
    impl Drop for Flag { fn drop(&mut self){self.0.store(true,Ordering::Release);} }
    let dir=tempfile::tempdir().unwrap();
    let flag=Arc::new(AtomicBool::new(false));
    let owned=Flag(flag.clone());
    let result=guard_workspace_limit(dir.path(),64,async {
        let _owned=owned;
        fs::write(dir.path().join("large"),vec![0;65])?;
        std::future::pending::<()>().await;
        Ok(())
    }).await;
    assert!(result.is_err() && flag.load(Ordering::Acquire));
}

fn cpu_ticks()->Option<(u64,u64)> {
    let stat=fs::read_to_string("/proc/stat").ok()?;
    let line=stat.lines().next()?.strip_prefix("cpu ")?;
    let values=line.split_whitespace().take(8).map(str::parse::<u64>).collect::<std::result::Result<Vec<_>,_>>().ok()?;
    if values.len()<5 {return None;}
    let total=values.iter().try_fold(0u64,|total,n|total.checked_add(*n))?;
    Some((total,values[3].checked_add(values[4])?))
}

fn disk_snapshot(path:&Path)->Option<serde_json::Value> {
    let path=std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut info=std::mem::MaybeUninit::<libc::statvfs>::uninit();
    if unsafe{libc::statvfs(path.as_ptr(),info.as_mut_ptr())}!=0{return None;}
    let info=unsafe{info.assume_init()};
    Some(serde_json::json!({"total_bytes":info.f_blocks.saturating_mul(info.f_frsize),
        "used_bytes":info.f_blocks.saturating_sub(info.f_bfree).saturating_mul(info.f_frsize),
        "available_bytes":info.f_bavail.saturating_mul(info.f_frsize)}))
}

fn host_memory()->Option<serde_json::Value> {
    let info=fs::read_to_string("/proc/meminfo").ok()?;
    let value=|key:&str|info.lines().find_map(|line|line.strip_prefix(key))
        .and_then(|line|line.split_whitespace().next())?.parse::<u64>().ok()?.checked_mul(1024);
    let total=value("MemTotal:")?;
    let free=value("MemAvailable:")?;
    Some(serde_json::json!({"total_bytes":total,"available_bytes":free,"used_bytes":total.saturating_sub(free)}))
}

pub(crate) async fn status_snapshot(root:&Path)->serde_json::Value {
    let first=cpu_ticks();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let busy=first.zip(cpu_ticks()).and_then(|((a,idle_a),(b,idle_b))|{
        let elapsed=b.checked_sub(a).filter(|n|*n>0)?;
        let idle=idle_b.checked_sub(idle_a)?;
        Some((100.0*elapsed.saturating_sub(idle) as f64/elapsed as f64).clamp(0.0,100.0))
    });
    serde_json::json!({"scope":"host","cpu_busy_percent_sample":busy,"memory":host_memory(),
        "state_disk":disk_snapshot(root),"scratch_disk":disk_snapshot(Path::new("/tmp"))})
}
