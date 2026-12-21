//! Per-attempt rootless network namespace. Only trusted local policy can opt in.
use crate::managed_jail::operator_file;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::Read,
    net::Ipv4Addr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, Command},
};

const PROFILES: &str = "/etc/ap-runner/network-profiles";

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
enum Policy {
    Offline {},
    ProviderProxy { address: Ipv4Addr, port: u16 },
    CodexInferenceProxy { address: Ipv4Addr, port: u16 },
}

impl Policy {
    fn load(profile: &str) -> Result<Self> {
        crate::state::State::validate_id(profile)?;
        let path = Path::new(PROFILES).join(format!("{profile}.json"));
        match fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::Offline {}),
            Err(e) => return Err(e.into()),
            Ok(_) => {}
        }
        ensure!(operator_file(&path)? == path, "invalid network policy path");
        let mut bytes = Vec::new();
        File::open(path)?.take(4097).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 4096, "network policy too large");
        let policy: Self = serde_json::from_slice(&bytes)?;
        policy.validate()?;
        Ok(policy)
    }

    fn validate(&self) -> Result<()> {
        if let Self::ProviderProxy { address, port } | Self::CodexInferenceProxy { address, port } = self {
            let [a, b, c, _] = address.octets();
            // Require a public IPv4 endpoint. No host/LAN/metadata access,
            // DNS, IPv6, multicast, CGNAT, benchmarking or reserved prefixes.
            ensure!(
                *port != 0
                    && !matches!(a, 0 | 10 | 127 | 224..=255)
                    && !(a == 100 && (64..=127).contains(&b))
                    && !(a == 169 && b == 254)
                    && !(a == 172 && (16..=31).contains(&b))
                    && !(a == 192 && (b == 168 || (b == 0 && c == 0) || (b == 0 && c == 2) || (b == 88 && c == 99)))
                    && !(a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                    && !(a == 203 && b == 0 && c == 113),
                "network proxy must be a public IPv4 endpoint"
            );
        }
        Ok(())
    }

    fn permits(&self, route: Route) -> bool {
        matches!((self, route),
            (Self::Offline {}, Route::Api | Route::CodexInference)
            | (Self::ProviderProxy { .. }, Route::Api)
            | (Self::CodexInferenceProxy { .. }, Route::CodexInference))
    }

    fn firewall(&self) -> String {
        let allowed = match self {
            Self::Offline {} => String::new(),
            Self::ProviderProxy { address, port } | Self::CodexInferenceProxy { address, port } => {
                format!("ip daddr {address} tcp dport {port} ct state new,established accept;")
            }
        };
        format!(
            "table inet runner_filter {{ chain output {{ type filter hook output priority 0; policy drop; {allowed} }} chain input {{ type filter hook input priority 0; policy drop; ct state established accept; }} chain forward {{ type filter hook forward priority 0; policy drop; }} }}"
        )
    }

    fn proxy(&self) -> Option<String> {
        match self {
            Self::Offline {} => None,
            Self::ProviderProxy { address, port } | Self::CodexInferenceProxy { address, port } => Some(format!("http://{address}:{port}")),
        }
    }
}

// Child stdin is the lifetime pipe; parent exit closes it even on SIGKILL.
// Child kill_on_drop also covers partial startup and future cancellation.
struct Helper(Child);

impl Helper {
    async fn ready(&mut self, expected: u8) -> Result<()> {
        let mut byte = [0];
        self.0
            .stdout
            .take()
            .context("missing network readiness pipe")?
            .read_exact(&mut byte)
            .await?;
        ensure!(byte[0] == expected && self.0.try_wait()?.is_none(), "network helper failed");
        Ok(())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.start_kill();
    }
}

fn trusted_command(path: &str) -> Result<Command> {
    let mut cmd = Command::new(operator_file(Path::new(path))?);
    cmd.env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    Ok(cmd)
}

fn namespace(pid: u32, name: &str) -> Result<File> {
    let file = File::open(format!("/proc/{pid}/ns/{name}"))?;
    let host = fs::metadata(format!("/proc/self/ns/{name}"))?;
    let actual = file.metadata()?;
    ensure!((host.dev(), host.ino()) != (actual.dev(), actual.ino()), "host namespace refused");
    Ok(file)
}

fn fd_path(file: &File) -> String {
    use std::os::fd::AsRawFd;
    format!("/proc/{}/fd/{}", std::process::id(), file.as_raw_fd())
}

/// A local execution capability, never deserialized from a controller offer.
#[derive(Clone, Copy)]
pub(crate) enum Route {
    Api,
    CodexInference,
    NativeCli,
}

pub(crate) struct NetworkSession {
    user: File,
    net: File,
    enter: PathBuf,
    policy: Policy,
    _slirp: Option<Helper>,
    _keeper: Helper,
}

impl NetworkSession {
    pub(crate) async fn start(profile: &str, route: Route, timeout: u64) -> Result<Self> {
        let policy = Policy::load(profile)?;
        ensure!(policy.permits(route), "network policy does not authorize execution route");
        tokio::time::timeout(Duration::from_secs(timeout.min(5)), Self::create(policy))
            .await
            .context("network setup deadline")?
    }

    async fn create(policy: Policy) -> Result<Self> {
        let mut keeper = Helper(
            trusted_command("/usr/bin/unshare")?
                .args(["--user", "--map-current-user", "--net", "--", "/bin/sh", "-c",
                    "printf R; exec /bin/cat >/dev/null"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        keeper.ready(b'R').await?;
        let pid = keeper.0.id().context("missing network namespace owner")?;
        let user = namespace(pid, "user")?;
        let net = namespace(pid, "net")?;
        let enter = operator_file(Path::new("/usr/bin/nsenter"))?;
        let mut session = Self {
            user, net, enter, policy, _slirp: None, _keeper: keeper,
        };
        if session.policy != (Policy::Offline {}) {
            // Install a default-deny firewall BEFORE attaching external
            // connectivity. The jail must use a nested user namespace.
            let mut cmd = session.enter_command();
            cmd.stdout(Stdio::null()).stderr(Stdio::null());
            cmd.arg(operator_file(Path::new("/usr/sbin/nft"))?)
                .args(["-f", "-"])
                .stdin(Stdio::piped());
            let mut child = cmd.spawn()?;
            let mut stdin = child.stdin.take().context("missing firewall pipe")?;
            stdin.write_all(session.policy.firewall().as_bytes()).await?;
            stdin.shutdown().await?;
            drop(stdin);
            ensure!(child.wait().await?.success(), "network firewall setup failed");

            let mut slirp = Helper(
                trusted_command("/usr/bin/slirp4netns")?
                    .args([
                        "--configure", "--disable-host-loopback", "--disable-dns",
                        "--enable-sandbox", "--enable-seccomp", "--netns-type=path",
                        "--ready-fd=1", "--exit-fd=0",
                    ])
                    .arg(format!("--userns-path={}", fd_path(&session.user)))
                    .arg(fd_path(&session.net))
                    .arg("tap0")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?,
            );
            slirp.ready(b'1').await?;
            session._slirp = Some(slirp);
        }
        Ok(session)
    }

    pub(crate) fn enter_command(&self) -> Command {
        let mut cmd = Command::new(&self.enter);
        cmd.args([
            format!("--user={}", fd_path(&self.user)),
            format!("--net={}", fd_path(&self.net)),
            "--preserve-credentials".into(),
            "--".into(),
        ])
        .env_clear()
        .kill_on_drop(true);
        cmd
    }

    pub(crate) fn proxy(&self) -> Option<String> {
        self.policy.proxy()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_is_strict_and_offline_has_no_proxy() {
        assert!(serde_json::from_str::<Policy>(r#"{"mode":"host"}"#).is_err());
        assert!(serde_json::from_str::<Policy>(r#"{"mode":"offline","proxy":"anything"}"#).is_err());
        assert!(serde_json::from_str::<Policy>(r#"{"mode":"provider_proxy","address":"::1","port":80}"#).is_err());
        assert!(Policy::Offline {}.proxy().is_none());
        assert!(!Policy::Offline {}.firewall().contains("daddr"));
    }

    #[test]
    fn policy_cannot_promote_a_native_cli_or_cross_execution_route() {
        let address = "1.1.1.1".parse().unwrap();
        let api = Policy::ProviderProxy { address, port: 3128 };
        let codex = Policy::CodexInferenceProxy { address, port: 3128 };
        assert!(api.permits(Route::Api));
        assert!(!api.permits(Route::CodexInference));
        assert!(codex.permits(Route::CodexInference));
        assert!(!codex.permits(Route::Api));
        for policy in [api, codex, Policy::Offline {}] {
            assert!(!policy.permits(Route::NativeCli));
        }
    }

    #[test]
    fn blocks_local_and_reserved_proxy_targets() {
        for address in ["127.0.0.1", "10.0.2.2", "169.254.169.254", "192.168.0.1",
            "172.16.0.1", "100.64.0.1", "0.0.0.0", "224.0.0.1", "198.18.0.1", "203.0.113.1"] {
            assert!(Policy::ProviderProxy { address: address.parse().unwrap(), port: 3128 }.validate().is_err());
        }
        let policy = Policy::ProviderProxy { address: "1.1.1.1".parse().unwrap(), port: 3128 };
        assert!(policy.validate().is_ok());
        let rules = policy.firewall();
        assert!(rules.contains("ip daddr 1.1.1.1 tcp dport 3128"));
        assert_eq!(rules.matches("policy drop").count(), 3);
    }

    #[tokio::test]
    #[ignore = "requires unprivileged user namespaces on a non-root Linux host"]
    async fn real_offline_namespaces_are_distinct() {
        assert_ne!(unsafe { libc::geteuid() }, 0);
        let a = NetworkSession::create(Policy::Offline {}).await.unwrap();
        let b = NetworkSession::create(Policy::Offline {}).await.unwrap();
        assert_ne!(a.net.metadata().unwrap().ino(), b.net.metadata().unwrap().ino());
        assert!(a.enter_command().arg("/bin/true").status().await.unwrap().success());
        let pid = a._keeper.0.id().unwrap();
        drop(a);
        tokio::time::timeout(Duration::from_secs(5), async {
            while Path::new(&format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
    }
}
