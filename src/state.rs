use anyhow::{Result, ensure};
use fs2::FileExt;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;

/// Explicitly unlock on drop rather than relying on the last inherited file
/// descriptor closing. Concurrent Command::spawn can fork during the tiny
/// interval between acquiring the lock and dropping it in another worker.
pub struct StateLock(pub(crate) File);
impl Drop for StateLock {
    fn drop(&mut self) { let _ = FileExt::unlock(&self.0); }
}

#[derive(Clone)]
pub struct State {
    root: PathBuf,
}

impl State {
    pub fn open(root: &Path) -> Result<Self> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(root)?;
        let meta = fs::symlink_metadata(root)?;
        ensure!(meta.is_dir() && !meta.file_type().is_symlink(), "invalid state directory");
        ensure!(meta.uid() == unsafe { libc::geteuid() } && meta.permissions().mode() & 0o077 == 0, "state directory must be private and owned by the runner");
        let root = root.canonicalize()?;
        let state = Self { root };
        for name in ["queue", "running", "results", "providers", "cli-providers"] {
            let path = state.root.join(name);
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&path)?;
            let meta = fs::symlink_metadata(&path)?;
            ensure!(meta.is_dir() && !meta.file_type().is_symlink() && meta.uid() == unsafe { libc::geteuid() } && meta.permissions().mode() & 0o077 == 0, "invalid state subdirectory");
        }
        Ok(state)
    }

    pub fn root(&self) -> &Path { &self.root }

    pub fn validate_id(id: &str) -> Result<()> {
        ensure!(!id.is_empty() && id.len() <= 128 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'), "invalid identifier");
        Ok(())
    }

    pub fn path(&self, directory: &str, id: &str) -> Result<PathBuf> {
        ensure!(matches!(directory, "queue" | "running" | "results" | "providers" | "cli-providers"), "invalid directory");
        Self::validate_id(id)?;
        Ok(self.root.join(directory).join(format!("{id}.json")))
    }

    pub fn lock(&self, name: &str) -> Result<StateLock> { self.lock_mode(name, false) }

    pub(crate) fn lock_shared(&self, name: &str) -> Result<StateLock> { self.lock_mode(name, true) }

    fn lock_mode(&self, name: &str, shared: bool) -> Result<StateLock> {
        Self::validate_id(name)?;
        let f = open_private_lock(&self.root.join(format!("{name}.lock")))?;
        if shared { FileExt::try_lock_shared(&f)?; } else { FileExt::try_lock_exclusive(&f)?; }
        Ok(StateLock(f))
    }

    pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
        // Check the descriptor actually opened, never a separately looked-up path.
        // NONBLOCK avoids hanging on unexpected FIFOs before the type check.
        let file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let m = file.metadata()?;
        // The file may have been atomically removed after open but before
        // fstat (e.g. a receipt's outbox ticket during settlement). Report
        // that vanished entry as absence; do not use the detached contents.
        // A nonregular descriptor or multiple hard links are still invalid.
        if m.is_file() && m.nlink() == 0 {
            return Err(io::Error::from(io::ErrorKind::NotFound).into());
        }
        ensure!(m.is_file() && m.nlink() == 1 && m.len() <= MAX_STATE_BYTES, "invalid state file");
        let mut bytes = Vec::new();
        file.take(MAX_STATE_BYTES + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_STATE_BYTES, "state file too large");
        Ok(serde_json::from_slice(&bytes)?)
    }

    pub fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
        let parent = path.parent().ok_or_else(|| anyhow::anyhow!("invalid state path"))?;
        let temp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
            // An aged temporary file may be collected only when this writer
            // no longer owns its lock (including after crash).
            FileExt::try_lock_exclusive(&f)?;
            {
                let mut writer = io::BufWriter::new(BoundedWrite { inner: &mut f, remaining: MAX_STATE_BYTES });
                serde_json::to_writer(&mut writer, value)?;
                writer.flush()?;
            }
            f.sync_all()?;
            fs::rename(&temp, path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() { let _ = fs::remove_file(temp); }
        result
    }

    pub fn ids(&self, directory: &str) -> Result<Vec<String>> {
        let mut ids = Vec::new();
        for entry in fs::read_dir(self.root.join(directory))? {
            let entry = entry?;
            if !entry.file_type()?.is_file() { continue; }
            let file = entry.file_name();
            if let Some(id) = file.to_str().and_then(|s| s.strip_suffix(".json")) {
                if Self::validate_id(id).is_ok() { ids.push(id.to_owned()); }
            }
        }
        ids.sort();
        Ok(ids)
    }

    pub fn claim(&self, id: &str) -> Result<PathBuf> {
        let source = self.path("queue", id)?;
        let target = self.path("running", id)?;
        ensure!(!target.exists() && !self.path("results", id)?.exists(), "job already claimed");
        // The destination must never be replaced by a concurrent claimant.
        use std::os::unix::ffi::OsStrExt;
        let from = std::ffi::CString::new(source.as_os_str().as_bytes())?;
        let to = std::ffi::CString::new(target.as_os_str().as_bytes())?;
        let rc = unsafe { libc::renameat2(libc::AT_FDCWD, from.as_ptr(), libc::AT_FDCWD, to.as_ptr(), libc::RENAME_NOREPLACE) };
        if rc != 0 { return Err(io::Error::last_os_error().into()); }
        File::open(self.root.join("running"))?.sync_all()?;
        File::open(self.root.join("queue"))?.sync_all()?;
        Ok(target)
    }
}

/// Private lock files are also state: never follow a link to an unrelated inode.
pub(crate) fn open_private_lock(path: &Path) -> Result<File> {
    let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path)?;
    let m = f.metadata()?;
    ensure!(m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() }
        && m.mode() & 0o077 == 0, "invalid private lock");
    Ok(f)
}

struct BoundedWrite<W> { inner: W, remaining: u64 }
impl<W: Write> Write for BoundedWrite<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() as u64 > self.remaining {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "state file too large"));
        }
        let n = self.inner.write(bytes)?;
        self.remaining -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> { self.inner.flush() }
}

/// Walk private state in bounded batches. Do not follow directory symlinks or
/// touch ordinary records, receipts, tickets, locks, or operator files.
pub(crate) struct TempCleanup { dirs: Vec<fs::ReadDir> }
impl TempCleanup {
    pub(crate) fn new(root: &Path) -> Result<Self> { Ok(Self { dirs: vec![fs::read_dir(root)?] }) }
    pub(crate) fn step(&mut self, budget: usize, age: std::time::Duration) -> bool {
        for _ in 0..budget {
            let Some(dir) = self.dirs.last_mut() else { return true; };
            match dir.next() {
                None => { self.dirs.pop(); }
                Some(Ok(entry)) => {
                    let path = entry.path();
                    if let Ok(m) = fs::symlink_metadata(&path) {
                        if m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0 { continue; }
                        if m.is_dir() && self.dirs.len() < 16 {
                            if let Ok(dir) = fs::read_dir(path) { self.dirs.push(dir); }
                        } else if m.is_file() && entry.file_name().to_str().and_then(|n| n.strip_prefix(".tmp-"))
                            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok()) {
                            let _ = remove_stale_temp(&path, age);
                        }
                    }
                }
                Some(Err(_)) => {}
            }
        }
        self.dirs.is_empty()
    }
}

fn remove_stale_temp(path: &Path, age: std::time::Duration) -> Result<()> {
    let f = OpenOptions::new().read(true).write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC).open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || m.nlink() != 1 || m.uid() != unsafe { libc::geteuid() } || m.mode() & 0o077 != 0
        || !m.modified()?.elapsed().is_ok_and(|n| n >= age) { return Ok(()); }
    if FileExt::try_lock_exclusive(&f).is_err() { return Ok(()); }
    let current = fs::symlink_metadata(path)?;
    if (m.dev(), m.ino()) == (current.dev(), current.ino()) { fs::remove_file(path)?; }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn atomic_claim_and_private_state() {
        let temp = tempfile::tempdir().unwrap();
        let state = State::open(&temp.path().join("private")).unwrap();
        let _lock = state.lock("manager").unwrap();
        assert!(state.lock("manager").is_err());
        assert!(state.path("queue", "../escape").is_err());
        State::write(&state.path("queue", "job-1").unwrap(), &json!({"input":"test"})).unwrap();
        let claimed = state.claim("job-1").unwrap();
        assert_eq!(State::read::<serde_json::Value>(&claimed).unwrap()["input"], "test");
        assert!(state.claim("job-1").is_err());
    }
}


#[cfg(test)]
#[test]
fn lock_drop_releases_even_if_child_temporarily_inherits_descriptor() {
    let tmp = tempfile::tempdir().unwrap();
    let state = State::open(&tmp.path().join("private")).unwrap();
    let guard = state.lock("binding").unwrap();
    let inherited = guard.0.try_clone().unwrap();
    assert!(state.lock("binding").is_err());
    drop(guard);
    assert!(state.lock("binding").is_ok());
    drop(inherited);
}

#[cfg(test)]
mod boundary_tests {
    use super::*;
    use serde_json::{Value, json};
    use std::os::unix::fs::symlink;

    #[test]
    fn oversized_update_preserves_previous_state_and_removes_temp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("record.json");
        State::write(&path, &json!({"old":true})).unwrap();
        assert!(State::write(&path, &json!({"large":"x".repeat(16*1024*1024)})).is_err());
        assert_eq!(State::read::<Value>(&path).unwrap(), json!({"old":true}));
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn locks_reject_symlinks_and_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let state = State::open(&tmp.path().join("private")).unwrap();
        let external = tmp.path().join("external");
        fs::write(&external, b"external contents").unwrap();
        fs::set_permissions(&external, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&external, state.root().join("symlink.lock")).unwrap();
        fs::hard_link(&external, state.root().join("hardlink.lock")).unwrap();
        assert!(state.lock("symlink").is_err());
        assert!(state.lock("hardlink").is_err());
        assert_eq!(fs::read(external).unwrap(), b"external contents");
    }

    #[test]
    fn state_read_rejects_linked_record() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("record.json");
        State::write(&path, &json!({"private":true})).unwrap();
        fs::hard_link(&path, tmp.path().join("linked")).unwrap();
        assert!(State::read::<Value>(&path).is_err());
    }
}

#[cfg(test)]
#[test]
fn cleanup_removes_only_unlocked_atomic_temps_not_receipts() {
    let tmp = tempfile::tempdir().unwrap();
    let state = State::open(&tmp.path().join("state")).unwrap();
    let path = state.root().join("results").join(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let f = OpenOptions::new().create_new(true).write(true).mode(0o600).open(&path).unwrap();
    FileExt::try_lock_exclusive(&f).unwrap();
    let receipt = state.path("results", "kept").unwrap();
    State::write(&receipt, &serde_json::json!({"receipt":true})).unwrap();
    let scan = || {
        let mut cleanup = TempCleanup::new(state.root()).unwrap();
        while !cleanup.step(2, std::time::Duration::ZERO) {}
    };
    scan();
    assert!(path.exists());
    drop(f);
    scan();
    assert!(!path.exists() && receipt.exists());
}

#[cfg(test)]
#[test]
fn bounded_writer_propagates_real_enospc_without_claiming_success() {
    let full=OpenOptions::new().write(true).open("/dev/full").unwrap();
    let mut writer=BoundedWrite{inner:full,remaining:1024};
    let error=writer.write_all(b"receipt").unwrap_err();
    assert_eq!(error.raw_os_error(),Some(libc::ENOSPC));
    assert_eq!(writer.remaining,1024);
}

#[cfg(test)]
#[test]
#[ignore="requires an explicitly mounted disposable 4 MiB service-owned tmpfs; see runtime-security.md"]
fn real_full_state_filesystem_preserves_previous_record() {
    let mount=PathBuf::from(std::env::var("RUNNER_TEST_DISK_FULL_ROOT").expect("explicit disposable mount required"));
    let m=fs::metadata(&mount).unwrap();
    assert!(m.is_dir() && m.uid()==unsafe{libc::geteuid()} && m.mode() & 0o077==0);
    assert_ne!(m.dev(),fs::metadata(mount.parent().unwrap()).unwrap().dev(),"must be a separate disposable filesystem");
    use std::os::unix::ffi::OsStrExt;
    let name=std::ffi::CString::new(mount.as_os_str().as_bytes()).unwrap();
    let mut info=std::mem::MaybeUninit::<libc::statvfs>::uninit();
    assert_eq!(unsafe{libc::statvfs(name.as_ptr(),info.as_mut_ptr())},0);
    let info=unsafe{info.assume_init()};
    assert!(info.f_blocks.saturating_mul(info.f_frsize)<=16*1024*1024,"refusing to fill a large filesystem");
    let tmp=tempfile::tempdir_in(&mount).unwrap();
    let state=State::open(&tmp.path().join("state")).unwrap();
    let target=state.path("results","receipt").unwrap();
    State::write(&target,&serde_json::json!({"outcome":"old"})).unwrap();
    let mut filler=File::create(tmp.path().join("filler")).unwrap();
    let block=vec![1u8;65536];
    loop {
        match filler.write_all(&block) {
            Ok(())=>{},
            Err(error)=>{assert_eq!(error.raw_os_error(),Some(libc::ENOSPC));break;}
        }
    }
    assert!(State::write(&target,&serde_json::json!({"outcome":"new","payload":"x".repeat(262144)})).is_err());
    assert_eq!(State::read::<serde_json::Value>(&target).unwrap(),serde_json::json!({"outcome":"old"}));
    drop(filler);
}
