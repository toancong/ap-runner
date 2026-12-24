use anyhow::{Result, ensure};
use fs2::FileExt;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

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
        ensure!(meta.permissions().mode() & 0o077 == 0, "state directory must be private");
        let root = root.canonicalize()?;
        let state = Self { root };
        for name in ["queue", "running", "results", "providers", "cli-providers"] {
            let path = state.root.join(name);
            fs::DirBuilder::new().recursive(true).mode(0o700).create(&path)?;
            let meta = fs::symlink_metadata(&path)?;
            ensure!(meta.is_dir() && !meta.file_type().is_symlink() && meta.permissions().mode() & 0o077 == 0, "invalid state subdirectory");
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
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).mode(0o600).open(self.root.join(format!("{name}.lock")))?;
        if shared { FileExt::try_lock_shared(&f)?; } else { FileExt::try_lock_exclusive(&f)?; }
        Ok(StateLock(f))
    }

    pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
        let m = fs::symlink_metadata(path)?;
        ensure!(m.is_file() && !m.file_type().is_symlink() && m.len() <= 16 * 1024 * 1024, "invalid state file");
        Ok(serde_json::from_slice(&fs::read(path)?)?)
    }

    pub fn write<T: Serialize>(path: &Path, value: &T) -> Result<()> {
        let parent = path.parent().ok_or_else(|| anyhow::anyhow!("invalid state path"))?;
        let temp = parent.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)?;
            f.write_all(&serde_json::to_vec(value)?)?;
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
        fs::rename(source, &target)?;
        File::open(self.root.join("running"))?.sync_all()?;
        File::open(self.root.join("queue"))?.sync_all()?;
        Ok(target)
    }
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
