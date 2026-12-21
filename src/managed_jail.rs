//! A root-provisioned, per-profile NsJail boundary for remote execution.
//! A controller can never choose an executable, host mount, or jail flags.
use crate::{managed_network::Route, state::State};
use anyhow::{Context, Result, ensure};
use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

const JAIL: &str = "/usr/bin/nsjail";
const PROFILES: &str = "/etc/ap-runner/cli-agents";

pub(crate) struct ManagedJail {
    jail: PathBuf,
    config: PathBuf,
    cwd: String,
    timeout: u64,
    options: Vec<(OsString, OsString)>,
    network: Option<crate::managed_network::NetworkSession>,
}

pub(crate) fn operator_file(path: &Path) -> Result<PathBuf> {
    let canonical = path.canonicalize()?;
    let meta = fs::metadata(&canonical)?;
    ensure!(
        meta.is_file() && meta.uid() == 0 && meta.mode() & 0o6022 == 0,
        "not an administrator-owned unprivileged file"
    );
    for ancestor in canonical.ancestors().skip(1) {
        let meta = fs::metadata(ancestor)?;
        ensure!(
            meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0,
            "untrusted administrator directory"
        );
    }
    Ok(canonical)
}

pub(crate) async fn prepare(profile: &str, timeout: u64, cwd: &str, route: Route) -> Result<Option<ManagedJail>> {
    State::validate_id(profile)?;
    ensure!(
        matches!(cwd, "/runner-output" | "/workspace"),
        "unknown jail cwd"
    );
    ensure!((1..=120).contains(&timeout), "invalid jail deadline");
    let network_profile = profile;
    let profile = Path::new(PROFILES).join(format!("{profile}.cfg"));
    let (Ok(jail), Ok(config)) = (operator_file(Path::new(JAIL)), operator_file(&profile)) else {
        return Ok(None);
    };
    // SAFETY: geteuid has no arguments or memory requirements.
    if config != profile || unsafe { libc::geteuid() } == 0 {
        return Ok(None);
    }
    let Ok(network) = crate::managed_network::NetworkSession::start(network_profile, route, timeout).await else {
        return Ok(None);
    };
    Ok(Some(ManagedJail {
        jail,
        config,
        cwd: cwd.to_owned(),
        timeout,
        options: vec![],
        network: Some(network),
    }))
}

impl ManagedJail {
    fn bind(&mut self, source: &Path, dest: &str, read_only: bool) -> Result<()> {
        ensure!(
            matches!(
                dest,
                "/workspace" | "/runner-bin" | "/runner-input" | "/runner-output"
            ),
            "unexpected jail binding"
        );
        let source = source.canonicalize()?;
        let source = source.to_str().context("unsupported mount path encoding")?;
        ensure!(
            !source.contains(':') && !source.chars().any(char::is_control),
            "invalid mount path"
        );
        let flag = if read_only {
            "--bindmount_ro"
        } else {
            "--bindmount"
        };
        self.options
            .push((flag.into(), format!("{source}:{dest}").into()));
        Ok(())
    }

    pub(crate) fn bind_ro(&mut self, source: &Path, dest: &str) -> Result<()> {
        self.bind(source, dest, true)
    }

    pub(crate) fn bind_rw(&mut self, source: &Path, dest: &str) -> Result<()> {
        self.bind(source, dest, false)
    }

    pub(crate) fn set_env(&mut self, name: &str, value: &str) -> Result<()> {
        ensure!(
            matches!(
                name,
                "RUNNER_PROVIDER_STDIN"
                    | "PATH"
                    | "HOME"
                    | "CODEX_HOME"
                    | "CLAUDE_CONFIG_DIR"
                    | "XDG_CONFIG_HOME"
                    | "XDG_DATA_HOME"
                    | "XDG_CACHE_HOME"
                    | "LANG"
                    | "TMPDIR"
                    | "CLAUDE_CODE_MAX_OUTPUT_TOKENS"
                    | "CLAUDE_CODE_SUBPROCESS_ENV_SCRUB"
            ),
            "environment is not an approved non-secret setting"
        );
        ensure!(
            value.len() <= 4096 && !value.chars().any(char::is_control),
            "invalid jail environment"
        );
        self.options
            .push(("--env".into(), format!("{name}={value}").into()));
        Ok(())
    }

    pub(crate) fn command(&self, executable: &Path) -> Command {
        let mut child = if let Some(network) = &self.network {
            let mut child = network.enter_command();
            child.arg(&self.jail);
            child
        } else {
            // Only the command construction unit fixture has no session.
            assert!(cfg!(test), "managed network session required");
            Command::new(&self.jail)
        };
        child.env_clear().arg("--config").arg(&self.config).args([
            "--mode",
            "o",
            "--cwd",
            &self.cwd,
            "--time_limit",
            &self.timeout.to_string(),
        ]);
        if self.network.is_some() {
            child.arg("--disable_clone_newnet");
        }
        if let Some(proxy) = self.network.as_ref().and_then(|network| network.proxy()) {
            // No user/controller-provided proxy variables or proxy credentials.
            child.arg("--env").arg(format!("HTTPS_PROXY={proxy}"));
            child.arg("--env").arg(format!("HTTP_PROXY={proxy}"));
        }
        for (option, value) in &self.options {
            child.arg(option).arg(value);
        }
        child
            .arg("--exec_file")
            .arg(executable)
            .arg("--")
            .arg(executable)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        child
    }
}

pub(crate) fn read_result(path: &Path, limit: usize) -> Result<String> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = f.metadata()?;
    ensure!(
        meta.is_file() && meta.nlink() == 1 && meta.len() <= limit as u64,
        "result is not a bounded regular file"
    );
    let mut bytes = Vec::new();
    f.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "result exceeds bound");
    Ok(String::from_utf8(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn builds_only_jail_command_with_scoped_bindings_and_non_secret_env() {
        let root = tempfile::tempdir().unwrap();
        let mut jail = ManagedJail {
            jail: PathBuf::from(JAIL),
            config: "/operator.cfg".into(),
            cwd: "/runner-output".into(),
            timeout: 12,
            options: vec![],
            network: None,
        };
        jail.bind_ro(root.path(), "/runner-input").unwrap();
        assert!(jail.bind_rw(root.path(), "/etc").is_err());
        assert!(jail.set_env("OPENAI_API_KEY", "fixture-key").is_err());
        jail.set_env("RUNNER_PROVIDER_STDIN", "1").unwrap();
        let command = jail.command(Path::new("/runner-bin"));
        assert_eq!(command.as_std().get_program(), JAIL);
        let args: Vec<_> = command.as_std().get_args().collect();
        assert!(args.contains(&std::ffi::OsStr::new("--bindmount_ro")));
        assert_eq!(
            &args[args.len() - 4..],
            &["--exec_file", "/runner-bin", "--", "/runner-bin"]
        );
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_string_lossy().contains("fixture-key"))
        );
    }
}
