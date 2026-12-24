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
    PublicInternet {},
    ProviderProxy { address: Ipv4Addr, port: u16 },
    CodexInferenceProxy { address: Ipv4Addr, port: u16 },
    CliGatewayProxy {
        address: Ipv4Addr,
        port: u16,
        gateway: String,
        #[serde(default)]
        tool_network: bool,
    },
}

fn protected_routes(bytes: &[u8]) -> Result<Vec<String>> {
    #[derive(Deserialize)]
    struct RouteEntry { dst: String }
    let mut routes = Vec::new();
    for entry in serde_json::from_slice::<Vec<RouteEntry>>(bytes)? {
        if entry.dst == "default" { continue; }
        let (addr, bits) = entry.dst.split_once('/').unwrap_or((&entry.dst, "32"));
        let bits: u8 = bits.parse()?;
        ensure!((1..=32).contains(&bits), "invalid host prefix");
        routes.push(format!("{}/{bits}", addr.parse::<Ipv4Addr>()?));
    }
    ensure!(!routes.is_empty(), "missing host routes");
    Ok(routes)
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
        if let Self::CliGatewayProxy { gateway, .. } = self {
            let url = reqwest::Url::parse(gateway).context("invalid CLI gateway URL")?;
            ensure!(
                gateway.len() <= 2048 && url.scheme() == "https" && url.domain().is_some()
                    && url.username().is_empty() && url.password().is_none()
                    && url.query().is_none() && url.fragment().is_none()
                    && url.as_str() == gateway,
                "CLI gateway requires a canonical HTTPS URL without credentials"
            );
        }
        if let Self::ProviderProxy { address, port }
        | Self::CodexInferenceProxy { address, port }
        | Self::CliGatewayProxy { address, port, .. } = self {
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
            (Self::PublicInternet {}, Route::Api | Route::NativeCli | Route::CodexInference)
            | (Self::Offline {}, Route::Api | Route::CodexInference)
            | (Self::ProviderProxy { .. }, Route::Api)
            | (Self::CodexInferenceProxy { .. }, Route::CodexInference)
            | (Self::CliGatewayProxy { .. }, Route::CliGateway | Route::NativeCli))
    }

    #[cfg(test)]
    fn firewall(&self) -> String {
        self.rules(&[])
    }

    fn rules(&self, routes: &[String]) -> String {
        let allowed = match self {
            Self::Offline {} => String::new(),
            Self::PublicInternet {} => {
                let mut rules = String::from("    ip daddr { 0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8, 169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24, 192.0.2.0/24, 192.88.99.0/24, 192.168.0.0/16, 198.18.0.0/15, 198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/4, 240.0.0.0/4, 168.63.129.16 } drop;\n");
                for route in routes {
                    rules.push_str(&format!("    ip daddr {route} drop;\n"));
                }
                rules.push_str("    ip daddr { 1.1.1.1, 1.0.0.1 } udp dport 53 accept;\n    ip daddr { 1.1.1.1, 1.0.0.1 } tcp dport 53 accept;\n    meta nfproto ipv4 tcp dport { 80, 443 } ct state new,established accept;\n");
                rules
            }
            Self::ProviderProxy { address, port }
            | Self::CodexInferenceProxy { address, port }
            | Self::CliGatewayProxy { address, port, .. } => {
                format!("    ip daddr {address} tcp dport {port} ct state new,established accept;\n")
            }
        };
        format!(concat!(
            "table inet runner_filter {{\n",
            "  chain output {{\n",
            "    type filter hook output priority 0; policy drop;\n",
            "{allowed}",
            "  }}\n",
            "  chain input {{\n",
            "    type filter hook input priority 0; policy drop;\n",
            "    ct state established accept;\n",
            "  }}\n",
            "  chain forward {{\n",
            "    type filter hook forward priority 0; policy drop;\n",
            "  }}\n",
            "}}\n",
        ), allowed = allowed)
    }

    fn proxy(&self) -> Option<String> {
        match self {
            Self::Offline {} | Self::PublicInternet {} => None,
            Self::ProviderProxy { address, port }
            | Self::CodexInferenceProxy { address, port }
            | Self::CliGatewayProxy { address, port, .. } => Some(format!("http://{address}:{port}")),
        }
    }
}

pub(crate) fn policy_name(profile: &str) -> Result<&'static str> {
    Ok(match Policy::load(profile)? {
        Policy::Offline {} => "offline",
        Policy::PublicInternet {} => "public_internet",
        Policy::ProviderProxy { .. } => "provider_proxy",
        Policy::CodexInferenceProxy { .. } => "codex_inference_proxy",
        Policy::CliGatewayProxy { .. } => "cli_gateway_proxy",
    })
}

// Map helper stderr to a fixed vocabulary. No raw diagnostic text is
// returned to a controller or interpolated into logs.
fn firewall_diagnostic(stderr: &[u8]) -> &'static str {
    let message = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if message.contains("syntax error") {
        "invalid nftables syntax"
    } else if message.contains("operation not permitted") || message.contains("permission denied") {
        "nftables permission denied"
    } else if message.contains("operation not supported") {
        "nftables operation unsupported"
    } else {
        "nftables command rejected"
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
    CliGateway,
    NativeCli,
}

pub(crate) struct NetworkSession {
    user: File,
    net: File,
    enter: PathBuf,
    unshare: PathBuf,
    worker_uid: u32,
    worker_gid: u32,
    policy: Policy,
    _slirp: Option<Helper>,
    _keeper: Helper,
}

impl NetworkSession {
    pub(crate) async fn start(profile: &str, route: Route, timeout: u64) -> Result<Self> {
        let policy = Policy::load(profile).map_err(|_| {
            anyhow::anyhow!("Invalid network policy; check ownership, mode and proxy settings.")
        })?;
        ensure!(policy.permits(route), "Network policy does not enable this execution mode; check the profile's mode.");
        if policy != (Policy::Offline {}) {
            ensure!(Path::new("/dev/net/tun").exists(),
                "TUN device unavailable; provision /dev/net/tun for online profiles.");
        }
        tokio::time::timeout(Duration::from_secs(timeout.min(5)), Self::create(policy))
            .await
            .context("Network setup timed out; verify user namespaces and the networking helpers.")?
            .map_err(|_| anyhow::anyhow!("Network namespace setup failed; check kernel user namespaces, slirp4netns and nftables."))
    }

    async fn create(policy: Policy) -> Result<Self> {
        policy.validate()?;
        let worker_uid = unsafe { libc::geteuid() };
        let worker_gid = unsafe { libc::getegid() };
        ensure!(worker_uid != 0, "managed networking requires an unprivileged service user");
        let unshare = operator_file(Path::new("/usr/bin/unshare"))?;
        let mut keeper = Helper(
            trusted_command("/usr/bin/unshare")?
                .args(["--user", "--map-root-user", "--net", "--", "/bin/sh", "-c",
                    "printf R; exec /bin/cat >/dev/null"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()?,
        );
        keeper.ready(b'R').await.context("network namespace readiness failed")?;
        let pid = keeper.0.id().context("missing network namespace owner")?;
        let user = namespace(pid, "user")?;
        let net = namespace(pid, "net")?;
        let enter = operator_file(Path::new("/usr/bin/nsenter"))?;
        let mut session = Self {
            user, net, enter, unshare, worker_uid, worker_gid, policy, _slirp: None, _keeper: keeper,
        };
        if session.policy != (Policy::Offline {}) {
            // Install a default-deny firewall BEFORE attaching external
            // connectivity. The jail must use a nested user namespace.
            session.install_firewall().await?;

            let mut slirp = Helper(
                trusted_command("/bin/sh")?
                    // Open the pinned network FD BEFORE joining the owner user
                    // namespace: its root cannot reopen the host runner's proc FDs.
                    // FD 3 is readiness; FD 4 is the pinned target network.
                    // Enter only the owner USER namespace: slirp's parent must
                    // retain its original outbound network, while its setup child
                    // joins the target netns. Mapped root is required by slirp's
                    // own mount sandbox, never root on the execution host.
                    .args(["-ec", "exec 3>&1; exec 4<\"$1\"; shift; exec 1>/dev/null; exec \"$@\"", "slirp"])
                    .arg(fd_path(&session.net))
                    .arg(&session.enter)
                    .arg(format!("--user={}", fd_path(&session.user)))
                    .args(["--preserve-credentials", "--"])
                    .arg(operator_file(Path::new("/usr/bin/slirp4netns"))?)
                    .args([
                        "--configure", "--disable-host-loopback", "--disable-dns",
                        "--enable-sandbox", "--enable-seccomp", "--netns-type=path",
                        "--ready-fd=3", "--exit-fd=0", "/proc/self/fd/4",
                    ])
                    .arg("tap0")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()?,
            );
            slirp.ready(b'1').await.context("slirp readiness failed")?;
            session._slirp = Some(slirp);
        }
        Ok(session)
    }

    async fn install_firewall(&self) -> Result<()> {
        self.policy.validate()?;
        let mut cmd = self.firewall_command();
        cmd.arg(operator_file(Path::new("/usr/sbin/nft"))?)
            .args(["-f", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("network firewall launch failed")?;
        let mut stdin = child.stdin.take().context("missing firewall pipe")?;
        // Snapshot host-local addresses and specific routes (including VPNs)
        // outside the guest network. Never pass arbitrary ip output to nft.
        let routes = if self.public_internet() {
            let output = trusted_command("/usr/bin/ip")?
                .args(["-j", "-4", "route", "show", "table", "all"])
                .stdout(Stdio::piped()).output().await?;
            ensure!(output.status.success(), "cannot inspect host routes");
            protected_routes(&output.stdout)?
        } else {
            Vec::new()
        };
        let rules = self.policy.rules(&routes);
        // Keep both the write result and child exit status: an early parser
        // failure may close stdin before the write completes.
        let written = async {
            stdin.write_all(rules.as_bytes()).await?;
            stdin.shutdown().await
        }.await;
        drop(stdin);

        // Drain a bounded diagnostic only; never expose raw stderr, which
        // can contain rule text, proxy endpoints or process paths. Dropping
        // the pipe after the bound also prevents unbounded buffering.
        let stderr = child.stderr.take().context("missing firewall diagnostic pipe")?;
        let mut diagnostic = Vec::new();
        stderr.take(4096).read_to_end(&mut diagnostic).await
            .context("network firewall diagnostic read failed")?;
        let status = child.wait().await.context("network firewall wait failed")?;
        ensure!(status.success(), "network firewall setup failed: {} ({status})",
            firewall_diagnostic(&diagnostic));
        written.context("network firewall input failed")?;
        Ok(())
    }

    // No controller input or job executable may be appended through this
    // private setup path. Root is mapped only to the host service identity.
    fn firewall_command(&self) -> Command {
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

    pub(crate) fn enter_command(&self) -> Command {
        // First join the network owner's user+net namespaces; then create a
        // DESCENDANT user namespace, mapping the original non-root service
        // uid/gid to owner uid/gid 0. Exec loses effective/permitted caps.
        // Even if a job creates yet another user namespace and becomes root
        // there, capabilities can never flow UP to the firewall owner.
        // No --fork: the lifecycle and process group still track the job.
        let mut cmd = self.firewall_command();
        cmd.arg(&self.unshare)
            .arg("--user")
            .arg(format!("--map-user={}", self.worker_uid))
            .arg(format!("--map-group={}", self.worker_gid))
            .arg("--");
        cmd
    }

    pub(crate) fn public_internet(&self) -> bool {
        matches!(self.policy, Policy::PublicInternet {})
    }

    pub(crate) fn proxy(&self) -> Option<String> {
        self.policy.proxy()
    }

    pub(crate) fn gateway(&self) -> Option<(&str, bool)> {
        match &self.policy {
            Policy::CliGatewayProxy { gateway, tool_network, .. } => Some((gateway, *tool_network)),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;


    #[test]
    fn firewall_rules_have_distinct_chain_boundaries() {
        let policy = Policy::ProviderProxy {
            address: "1.1.1.1".parse().unwrap(), port: 3128,
        };
        assert_eq!(policy.firewall(), concat!(
            "table inet runner_filter {\n",
            "  chain output {\n",
            "    type filter hook output priority 0; policy drop;\n",
            "    ip daddr 1.1.1.1 tcp dport 3128 ct state new,established accept;\n",
            "  }\n",
            "  chain input {\n",
            "    type filter hook input priority 0; policy drop;\n",
            "    ct state established accept;\n",
            "  }\n",
            "  chain forward {\n",
            "    type filter hook forward priority 0; policy drop;\n",
            "  }\n",
            "}\n",
        ));
    }

    #[test]
    fn firewall_diagnostic_does_not_forward_stderr() {
        assert_eq!(firewall_diagnostic(b"Error: syntax error near secret-proxy"), "invalid nftables syntax");
        assert_eq!(firewall_diagnostic(b"Error: Operation not permitted"), "nftables permission denied");
        assert_eq!(firewall_diagnostic(b"Error: Permission denied"), "nftables permission denied");
        assert_eq!(firewall_diagnostic(b"Error: Operation not supported"), "nftables operation unsupported");
        assert_eq!(firewall_diagnostic(b"arbitrary secret or terminal escape \x1b[31m"), "nftables command rejected");
        assert_eq!(firewall_diagnostic(b""), "nftables command rejected");
    }

    #[tokio::test]
    #[ignore = "requires non-root Linux, unprivileged user namespaces and nftables; no slirp needed"]
    async fn real_nftables_generated_ruleset() {
        let address = "1.1.1.1".parse().unwrap();
        for policy in [
            Policy::Offline {},
            Policy::ProviderProxy { address, port: 3128 },
            Policy::CodexInferenceProxy { address, port: 3128 },
            Policy::CliGatewayProxy {
                address, port: 3128, gateway: "https://gateway.example/".into(), tool_network: false,
            },
        ] {
            // Allocate an offline namespace first, so the parser regression
            // exercises actual installation without starting slirp or traffic.
            let mut session = NetworkSession::create(Policy::Offline {}).await.unwrap();
            session.policy = policy;
            tokio::time::timeout(Duration::from_secs(5), session.install_firewall())
                .await.expect("nftables setup timed out").expect("nftables rules rejected");
            let rules = session.firewall_command().arg(operator_file(Path::new("/usr/sbin/nft")).unwrap())
                .args(["-j", "list", "table", "inet", "runner_filter"]).output().await.unwrap();
            assert!(rules.status.success(), "installed table not found");
            let json: serde_json::Value = serde_json::from_slice(&rules.stdout).unwrap();
            let entries = json["nftables"].as_array().unwrap();
            for name in ["output", "input", "forward"] {
                let chain = entries.iter().filter_map(|e| e.get("chain"))
                    .find(|c| c["name"] == name).expect("missing base chain");
                assert_eq!(chain["policy"], "drop");
                assert_eq!(chain["hook"], name);
                let count = entries.iter().filter_map(|e| e.get("rule"))
                    .filter(|r| r["chain"] == name).count();
                let expected = match name {
                    "input" => 1,
                    "output" if session.policy != (Policy::Offline {}) => 1,
                    _ => 0,
                };
                assert_eq!(count, expected);
            }
            let pid = session._keeper.0.id().unwrap();
            drop(session);
            assert_reaped([pid, pid]).await;
        }
    }

    #[test]
    fn public_web_excludes_local_routes_and_other_protocols() {
        let routes = protected_routes(br#"[{"dst":"default"},{"dst":"8.8.8.8"},{"dst":"9.9.9.0/24"}]"#).unwrap();
        let policy = Policy::PublicInternet {};
        assert!(policy.permits(Route::NativeCli));
        assert!(policy.permits(Route::Api));
        let rules = policy.rules(&routes);
        for target in ["8.8.8.8/32", "9.9.9.0/24", "169.254.0.0/16", "168.63.129.16", "10.0.0.0/8"] {
            assert!(rules.find(target).unwrap() < rules.find("tcp dport { 80").unwrap());
        }
        assert!(rules.contains("meta nfproto ipv4"));
        assert!(protected_routes(br#"[{"dst":"1.2.3.4 accept"}]"#).is_err());
        assert!(protected_routes(b"[]").is_err());
    }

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
    fn workspace_gateway_has_explicit_route_and_never_accepts_credentials() {
        let make_policy = |gateway: &str, tool_network| Policy::CliGatewayProxy {
            address: "1.1.1.1".parse().unwrap(),
            port: 3128,
            gateway: gateway.to_owned(),
            tool_network,
        };
        for url in ["http://gateway.example/", "https://token@gateway.example/",
                    "https://gateway.example/?key=token", "https://gateway.example/#token",
                    "https://127.0.0.1/"] {
            assert!(make_policy(url, false).validate().is_err(), "{url}");
        }
        let policy = make_policy("https://gateway.example/v1", true);
        policy.validate().unwrap();
        assert!(policy.permits(Route::NativeCli));
        assert!(policy.permits(Route::CliGateway));
        assert!(!policy.permits(Route::Api));
        assert!(!policy.permits(Route::CodexInference));
        assert_eq!(policy.proxy().as_deref(), Some("http://1.1.1.1:3128"));
        assert!(policy.firewall().contains("ip daddr 1.1.1.1 tcp dport 3128"));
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


    fn status_field(status: &str, field: &str) -> String {
        status.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            (name == field).then(|| value.trim().to_owned())
        }).unwrap_or_else(|| panic!("missing process status field {field}"))
    }

    #[tokio::test]
    #[ignore = "requires unprivileged user namespaces on a non-root Linux host"]
    async fn real_network_owner_and_worker_capability_boundary() {
        let uid = unsafe { libc::geteuid() };
        let gid = unsafe { libc::getegid() };
        assert_ne!(uid, 0);
        let session = NetworkSession::create(Policy::Offline {}).await.unwrap();
        let probe = r#"set -e; id -u; id -g; readlink /proc/self/ns/user; readlink /proc/self/ns/net; cat /proc/self/status"#;
        let owner = session.firewall_command().args(["/bin/sh", "-c", probe])
            .output().await.unwrap();
        assert!(owner.status.success(), "trusted owner probe failed");
        let worker = session.enter_command().args(["/bin/sh", "-c", probe])
            .output().await.unwrap();
        assert!(worker.status.success(), "worker namespace probe failed");
        let owner = String::from_utf8(owner.stdout).unwrap();
        let worker = String::from_utf8(worker.stdout).unwrap();
        let owner_lines: Vec<_> = owner.lines().collect();
        let worker_lines: Vec<_> = worker.lines().collect();
        assert_eq!(&owner_lines[..2], &["0", "0"]);
        assert_eq!(worker_lines[0], uid.to_string());
        assert_eq!(worker_lines[1], gid.to_string());
        assert_ne!(owner_lines[2], worker_lines[2], "worker shares firewall owner user namespace");
        assert_eq!(owner_lines[3], worker_lines[3], "worker did not inherit isolated network");
        assert_ne!(owner_lines[3], fs::read_link("/proc/self/ns/net").unwrap().to_str().unwrap());
        let caps = u64::from_str_radix(&status_field(&owner, "CapEff"), 16).unwrap();
        assert_ne!(caps & (1 << 12), 0, "trusted owner lacks CAP_NET_ADMIN");
        for field in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
            assert_eq!(u64::from_str_radix(&status_field(&worker, field), 16).unwrap(), 0,
                "worker inherited {field}");
        }

        // Root in a further descendant user namespace is not root in the
        // network owner namespace. This is also exercised against actual nft
        // in assert_firewall when a proxy session is available.
        let nested = session.enter_command()
            .args(["/usr/bin/unshare", "--user", "--map-root-user", "--", "/bin/sh", "-c", probe])
            .output().await.unwrap();
        assert!(nested.status.success(), "nested worker namespace probe failed");
        let nested = String::from_utf8(nested.stdout).unwrap();
        let nested_lines: Vec<_> = nested.lines().collect();
        assert_eq!(nested_lines[0], "0");
        assert_ne!(nested_lines[2], owner_lines[2]);
        assert_ne!(nested_lines[2], worker_lines[2]);
        assert_eq!(nested_lines[3], owner_lines[3]);
        let pid = session._keeper.0.id().unwrap();
        drop(session);
        assert_reaped([pid, pid]).await;
    }

    #[tokio::test]
    async fn helper_readiness_timeout_reaps_child() {
        // Stall a real process before readiness without requiring network privileges.
        let mut helper = Helper(Command::new("/bin/cat")
            .stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true)
            .spawn().unwrap());
        let pid = helper.0.id().unwrap();
        let result = tokio::time::timeout(Duration::from_millis(100), helper.ready(b'R')).await;
        assert!(result.is_err());
        drop(helper);
        assert_reaped([pid, pid]).await;
    }

    #[tokio::test]
    #[ignore = "requires non-root Linux slirp4netns and public HTTPS"]
    async fn real_public_web_and_cleanup() {
        let session = NetworkSession::create(Policy::PublicInternet {}).await.unwrap();
        let pids = helper_pids(&session);
        // This test enters only the network namespace. Use the managed
        // resolver explicitly instead of reading the host resolv.conf.
        let dns = session.enter_command().arg("/usr/bin/dig")
            .args(["+short", "+timeout=3", "+tries=1", "@1.1.1.1", "example.com", "A"])
            .output().await.unwrap();
        assert!(dns.status.success());
        let ip = std::str::from_utf8(&dns.stdout).unwrap().lines()
            .find_map(|line| line.parse::<Ipv4Addr>().ok()).expect("public DNS response");
        let status = session.enter_command().arg("/usr/bin/curl")
            .args(["-q", "-sS", "-4", "-I", "--max-time", "10", "--resolve",
                &format!("example.com:443:{ip}"), "https://example.com"])
            .stdout(Stdio::null()).status().await.unwrap();
        assert!(status.success());
        assert!(!session.enter_command().arg("/usr/sbin/nft")
            .args(["delete", "table", "inet", "runner_filter"])
            .stderr(Stdio::null()).status().await.unwrap().success());
        drop(session);
        assert_reaped(pids).await;
    }

    async fn real_proxy_session(address: Ipv4Addr, port: u16) -> NetworkSession {
        assert_ne!(unsafe { libc::geteuid() }, 0, "run as a non-root service user");
        tokio::time::timeout(
            Duration::from_secs(5),
            NetworkSession::create(Policy::ProviderProxy { address, port }),
        )
        .await
        .expect("managed network setup timed out")
        .expect("managed network setup failed")
    }

    fn helper_pids(session: &NetworkSession) -> [u32; 2] {
        [
            session._keeper.0.id().expect("keeper exited"),
            session._slirp.as_ref().expect("missing slirp").0.id().expect("slirp exited"),
        ]
    }

    async fn assert_reaped(pids: [u32; 2]) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while pids.iter().any(|pid| Path::new(&format!("/proc/{pid}")).exists()) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("network helper leaked after session end");
    }

    async fn assert_firewall(session: &NetworkSession) {
        let nft = operator_file(Path::new("/usr/sbin/nft")).unwrap();
        let rules = session.firewall_command()
            .arg(&nft).args(["-j", "list", "table", "inet", "runner_filter"])
            .output().await.unwrap();
        assert!(rules.status.success(), "cannot inspect installed nftables rules");
        let rules: serde_json::Value = serde_json::from_slice(&rules.stdout).unwrap();
        let entries = rules["nftables"].as_array().expect("invalid nftables output");
        for name in ["input", "output", "forward"] {
            let chain = entries.iter().filter_map(|entry| entry.get("chain"))
                .find(|chain| chain["name"] == name).expect("missing base chain");
            assert_eq!(chain["policy"], "drop");
            assert_eq!(chain["hook"], name);
        }
        let rules_for = |name: &str| {
            entries.iter().filter_map(|entry| entry.get("rule"))
                .filter(|rule| rule["chain"] == name).count()
        };
        assert_eq!(rules_for("output"), 1);
        assert_eq!(rules_for("input"), 1);
        assert_eq!(rules_for("forward"), 0);
        // A job cannot use the setup capability to remove its own firewall.
        let deletion = session.enter_command().arg(&nft)
            .args(["delete", "table", "inet", "runner_filter"])
            .stdout(Stdio::null()).stderr(Stdio::null()).status().await.unwrap();
        assert!(!deletion.success(), "execution command can modify the firewall");
        // Prove that even root in a further child user namespace cannot
        // mutate a firewall owned by an ancestor. A failed unshare must fail
        // the test, rather than being mistaken for a successful denial.
        let nested = session.enter_command()
            .args(["/usr/bin/unshare", "--user", "--map-root-user", "--", "/bin/sh", "-ec",
                "test \"$(id -u)\" = 0; if \"$1\" delete table inet runner_filter; then exit 1; fi", "nft-probe"])
            .arg(&nft).stdout(Stdio::null()).stderr(Stdio::null()).status().await.unwrap();
        assert!(nested.success(), "nested worker root can modify the firewall or probe failed");
        assert!(session.firewall_command().arg(&nft)
            .args(["list", "table", "inet", "runner_filter"])
            .stdout(Stdio::null()).stderr(Stdio::null()).status().await.unwrap().success(),
            "firewall missing after mutation probes");
    }

    #[tokio::test]
    #[ignore = "requires non-root Linux, unprivileged user namespaces, nftables and slirp4netns"]
    async fn real_slirp_runtime_and_cleanup() {
        // No packets are sent to this address. Only the local runtime is inspected.
        let address = Ipv4Addr::new(1, 1, 1, 1);
        let a = real_proxy_session(address, 3128).await;
        let b = real_proxy_session(address, 3128).await;
        assert_ne!(a.net.metadata().unwrap().ino(), b.net.metadata().unwrap().ino());
        assert_ne!(a.user.metadata().unwrap().ino(), b.user.metadata().unwrap().ino());
        let ip = operator_file(Path::new("/usr/bin/ip")).unwrap();
        for session in [&a, &b] {
            let output = session.enter_command().arg(&ip).args(["link", "show", "tap0"])
                .output().await.unwrap();
            assert!(output.status.success(), "slirp tap0 is absent");
            assert_firewall(session).await;
        }
        let pids = helper_pids(&a);
        drop(a);
        assert_reaped(pids).await;
        assert!(b.enter_command().arg(&ip).args(["link", "show", "tap0"])
            .stdout(Stdio::null()).status().await.unwrap().success());
        let pids = helper_pids(&b);
        drop(b);
        assert_reaped(pids).await;

        let session = real_proxy_session(address, 3128).await;
        let pids = helper_pids(&session);
        let timed_out = tokio::time::timeout(Duration::from_millis(100), async move {
            let _session = session;
            std::future::pending::<()>().await;
        }).await;
        assert!(timed_out.is_err());
        assert_reaped(pids).await;

        let session = real_proxy_session(address, 3128).await;
        let pids = helper_pids(&session);
        let task = tokio::spawn(async move {
            let _session = session;
            std::future::pending::<()>().await;
        });
        tokio::task::yield_now().await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_reaped(pids).await;
    }

    #[tokio::test]
    #[ignore = "requires a dedicated outer network namespace with only lo and synthetic addresses"]
    async fn real_proxy_egress_enforcement() {
        use std::net::{TcpListener, UdpSocket};

        // The operator must run this test in an isolated OUTER netns (not the
        // host netns). Refuse real interfaces or a default route before startup.
        let devices = fs::read_to_string("/proc/net/dev").unwrap();
        let interfaces: Vec<_> = devices.lines().skip(2)
            .filter_map(|line| line.split_once(':').map(|(name, _)| name.trim())).collect();
        assert_eq!(interfaces, ["lo"], "fixture requires an isolated outer network namespace");
        let routes = fs::read_to_string("/proc/net/route").unwrap();
        assert!(!routes.lines().skip(1).any(|line| line.split_whitespace().nth(1) == Some("00000000")),
            "fixture refuses a default route");
        // Public-shaped addresses, locally assigned ONLY in the isolated
        // outer namespace. No production policy exceptions or Internet calls.
        let address = Ipv4Addr::new(93, 184, 216, 34);
        let other = Ipv4Addr::new(93, 184, 216, 35);
        let allowed = TcpListener::bind((address, 0)).expect("missing synthetic address");
        let port = allowed.local_addr().unwrap().port();
        let wrong_port = TcpListener::bind((address, 0)).unwrap();
        let wrong_address = TcpListener::bind((other, port)).expect("missing second synthetic address");
        let host_loopback = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
        let udp = UdpSocket::bind((address, port)).unwrap();
        for listener in [&allowed, &wrong_port, &wrong_address, &host_loopback] {
            listener.set_nonblocking(true).unwrap();
        }
        udp.set_nonblocking(true).unwrap();

        let session = real_proxy_session(address, port).await;
        assert_firewall(&session).await;
        let script = r#"
import socket, sys
address, port, other, wrong_port = sys.argv[1:]
port, wrong_port = int(port), int(wrong_port)
def allowed_tcp():
    with socket.create_connection((address, port), timeout=3) as s:
        s.sendall(b"synthetic-proxy-test")
def denied_tcp(host, p):
    try:
        s = socket.create_connection((host, p), timeout=0.7)
    except OSError:
        return
    s.close()
    raise AssertionError("unexpected TCP connection")
allowed_tcp()
denied_tcp(address, wrong_port)
denied_tcp(other, port)
denied_tcp("10.0.2.2", port)
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as s:
    try:
        s.sendto(b"blocked-udp", (address, port))
    except PermissionError:
        pass
"#;
        let output = tokio::time::timeout(Duration::from_secs(10),
            session.enter_command().arg(operator_file(Path::new("/usr/bin/python3")).unwrap())
                .args(["-c", script, &address.to_string(), &port.to_string(), &other.to_string(),
                    &wrong_port.local_addr().unwrap().port().to_string()])
                .output()).await.unwrap().unwrap();
        assert!(output.status.success(), "synthetic socket probe failed: {}",
            String::from_utf8_lossy(&output.stderr));
        let (mut connection, _) = allowed.accept().expect("allowlisted endpoint did not receive traffic");
        connection.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut marker = [0; 20];
        connection.read_exact(&mut marker).unwrap();
        assert_eq!(&marker, b"synthetic-proxy-test");
        for listener in [&wrong_port, &wrong_address, &host_loopback] {
            assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        }
        let mut buf = [0; 64];
        assert_eq!(udp.recv_from(&mut buf).unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        let pids = helper_pids(&session);
        drop(session);
        assert_reaped(pids).await;
    }
}
