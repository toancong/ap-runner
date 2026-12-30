# Managed Linux setup

Use Ubuntu 24.04 or Debian 12/13 on x86-64 or ARM64. On an administrator-controlled host, prefer the matching verified native package. For a source build, use the following commands from a trusted checkout.

```sh
cargo build --locked --release --bin ap-runner
python3 -I deploy/managed_setup.py plan
sudo install -D -m 0755 target/release/ap-runner /usr/local/bin/ap-runner
sudo /usr/local/bin/ap-runner setup
sudo -u ap-runner -- /usr/local/bin/ap-runner doctor
```

Setup uses the reviewed host helper embedded in the native binary. It installs the single systemd unit without starting or enabling it, installs distro dependencies, provisions the dedicated service account and isolated provider homes, and builds the signed distro image with an offline jail policy. It verifies and builds the pinned NsJail and Kafel sources under a separate unprivileged identity when a trusted NsJail binary is absent. An administrator can supply a reviewed binary with `--nsjail-binary PATH --nsjail-sha256 SHA256`. Subsequent setup runs preserve root-owned policies and custom systemd units and add the empty CLI home mountpoint to earlier managed images. For a gateway upgrade, use a new profile name to generate the current jail policy.

On the first setup, the signed distro rootfs is bootstrapped with
`debootstrap --variant=minbase`; APT inside that staged root then resolves
and installs all runtime packages (including npm and gnome-keyring) with
`--no-install-recommends`. Maintainer service starts are denied, and private
proc/dev mounts disappear before publication. The setup requires both
`dpkg --audit` to report no problems and `apt-get check` to succeed.
An existing healthy runtime is reused, not reinstalled.

If either phase fails, no incomplete rootfs is published. Setup prints the
specific root-only diagnostic directory under
`/opt/ap-runner/managed-runtime/bootstrap-logs/attempt-*/`. It contains
`debootstrap.log`, `debootstrap-console.log`, and `apt-install.log`
(the last indicates if APT had not started). After resolving the logged
error, rerun `sudo ap-runner setup`; there is no need to repair a partial
rootfs manually. Logs from failed attempts are retained.

The hosted `managed-bootstrap` CI job exercises the real two-stage rootfs
setup and a deliberately missing package in a disposable directory on
Ubuntu 24.04, then retries and verifies reuse. This is separate from live
NsJail and provider acceptance.

For advanced configuration, the reviewed helper remains available: use `managed_setup.py apply --runtime-package ffmpeg --runtime-package fonts-noto-core` on the first setup to include extra signed distro packages in the jail image. Use `--profile NAME` to create a separate jail and network policy for a selected controller profile. The generated jail gives each execution a private workspace, a read-only base image and a bounded temporary filesystem. The packaged systemd unit also caps host-side workspace scratch at 1 GiB. Use a dedicated quota or bounded temporary filesystem when running outside that unit.

`managed_setup.py check` checks host files and accounts. Run `ap-runner doctor` as the service identity to verify the actual kernel, NsJail and workspace path. If the namespace fails, check whether the kernel and per-program AppArmor policy allow nested user namespaces for the service. An online profile also needs `/dev/net/tun`, slirp4netns and nftables. Doctor does not make an external HTTPS probe by default. Use `--online` to verify public web access or the configured CLI gateway HTTPS origin. Single-destination API and inference proxies do not define a probe origin. A provider call and native tools are verified separately with an explicit live job.

## Connect an operator-installed CLI

Install, update and remove each CLI yourself with the vendor's instructions for [Codex](https://developers.openai.com/codex/cli/), [Antigravity](https://antigravity.google/docs/cli/) or [Claude Code](https://code.claude.com/docs/en/setup). Check the applicable [OpenAI](https://openai.com/policies/terms-of-use/), [Google](https://antigravity.google/terms/) and [Anthropic](https://code.claude.com/docs/en/legal-and-compliance) terms before enabling unattended use. Only run your own authorized workloads on your account. Do not share accounts or redistribute a staged image.

Install the vendor CLI yourself. `discover` locates existing commands without running them. Setup can resolve a native executable directly or the known official Codex/Claude npm launcher layout; it never executes an arbitrary script as root, downloads a vendor CLI, imports account secrets, or updates the upstream installation. The staged executable remains read-only in the profile. For other installation layouts, identify the actual vendor executable and verify its supported runtime dependencies first.

```sh
ap-runner discover
driver=codex # or claude / agy
sudo python3 -I deploy/managed_setup.py apply --cli "$driver" --allow-internet \
  --binary "$(command -v "$driver")" --cli-version "$("$driver" --version)"
ar() { sudo -u ap-runner -- /usr/local/bin/ap-runner "$@"; }
ar cli-auth --state /var/lib/ap-runner --profile "$driver" --driver "$driver" --action login
ar cli-auth --state /var/lib/ap-runner --profile "$driver" --driver "$driver" --action status
ar doctor --mode cli_agent --profile "$driver" --driver "$driver"
```

For native Codex 0.180.0, keep the matching `codex-code-mode-host` executable beside the resolved Codex binary. Setup validates both ELF files and mounts each read-only. Missing helpers prevent workspace tool calls. On Linux the helper can also fail with a broken pipe under an 8192 MiB address space limit. Pass `--job-address-space-mib 16384` for the Codex profile when needed. Keep the service memory cap in place.

For an existing profile, drain jobs, back up the jail policy and repeat the original command with `--revalidate`. This can append the helper mount to an exact generated legacy policy. Explicitly passing the 16384 MiB option also permits that migration from the stock 8192 MiB policy. Repeat the selected limit on updates. Review custom policies manually. Run Doctor and verify a real workspace read and write after upgrading.

The default profile name is the driver. `--binary` can be omitted for a trusted system PATH installation. Use `--profile NAME` for a separate policy/account. Codex 0.180.0 supports the reviewed named workspace and restricted inference permission profiles in the same staged installation; 0.179.0 remains supported for restricted inference. These are security-sensitive reviewed protocol versions, not a global version pin. Claude direct native mode requires version 2.1.341 or newer with its documented file-tool restrictions, strict sandbox behavior and credential masking. With Claude, explicit `--tool-domain registry.npmjs.org` (repeatable) enables approved native-tool destinations; the outer firewall still applies. For AGY the provider requires a Linux Secret Service keyring; use a dedicated, operator-provisioned keyring at `/opt/ap-runner/managed-runtime/providers/PROFILE/account/.runner-keyring/bus` on the host (mounted as `/home/provider/.runner-keyring/bus` inside the jail), not the operator's host bus. An unlocked keyring is accessible to same-user programs, so do not run controller work until the native tool boundary is verified.

For direct native authentication use a private terminal and official vendor account flow; `cli-auth` retains `login`, `logout` and `status`. `codex-auth` and `managed_cli.py DRIVER ACTION` delegate to the same managed path. Never expose login through a controller endpoint. The operator owns vendor account access and billing. On updates, drain all jobs and repeat the setup command with `--revalidate`, keeping the existing profile, home and policy instead of creating a new account. Run Doctor again. Setup refuses to change operator policies silently. Native Claude/AGY controller jobs are denied until the operator runs the paid Doctor challenge successfully for the exact local profile, model, binary, kernel and runtime. Login/logout or a material update invalidates that evidence. The challenge inspects actual native tool events, a synthetic credential sentinel denial (including symlink access), and a distinct child PID namespace, not model prose. A provider with no compatible isolation fails closed.

To configure direct API egress rather than a proxy, explicitly create a separate named profile:

```sh
sudo python3 -I deploy/managed_setup.py apply --profile api --allow-internet
ar doctor --profile api --mode api_inference --online
```

The `default` profile stays offline. Controller enrollment is separate from provider authentication. `doctor` distinguishes local runtime/compatible CLI/authentication checks from a live workspace verification; `--alias NAME` checks registration, and `--live-model MODEL` explicitly requests a possibly billable challenge. See [acceptance](managed-acceptance.md). A failed or unavailable native isolation check must refuse workspace jobs, not disable the inner sandbox or substitute a gateway.

## Internet and trust boundary

New profiles are offline unless the operator explicitly supplies `--allow-internet` at named profile creation. This writes `public_internet`; repeating setup never replaces an existing operator policy. To change an existing profile, review and update its root-owned network policy explicitly. The private network permits IPv4 HTTP and HTTPS and DNS to 1.1.1.1 and 1.0.0.1. It drops local, private, link-local, reserved and metadata destinations and snapshots specific IPv4 host routes before connecting slirp. IPv6 and other ports remain closed. Environments blocking public DNS, using split default routes, changing routes during a job or exposing internal services via public NAT need a reviewed restricted policy. Public web access allows data uploads. Treat all job inputs as data that may leave the machine.

Codex uses a named permission profile with workspace and temporary writes, network access and provider home denial. A fresh PID namespace and a synthetic marker check guard against inherited proc-root views. The canary samples shell access and cannot prove every harness operation safe. Use only operator-authorized jobs. See the [separate restricted inference boundary](managed-provider-boundary.md) for the older Codex inference protocol.

## Local verification

```sh
cargo test --locked --all-targets
python3 -m unittest discover -s deploy -p 'test_*.py'
python3 -m unittest discover -s tests -p 'test_*.py'
cargo test --locked --lib real_nsjail_workspace_and_host_boundary -- --ignored
cargo test --locked --lib managed_network::tests::real_ -- --ignored --skip real_proxy_egress_enforcement
```

The first three commands include synthetic provider, lifecycle and controller fixtures. The last two exercise real Linux isolation with synthetic workload data. Run them on a non-root Linux account with trusted NsJail, static BusyBox at `/usr/bin/busybox`, nftables, slirp4netns, iproute2, dig, curl, public Internet and user namespaces. The separately ignored egress packet test expects a disposable outer network namespace with only loopback and the synthetic addresses declared by the test.

The Rust checks workflow can also run the existing offline hardware-bound checks on a fresh hosted Linux VM. Dispatch it manually with `managed_host_offline=true`; the namespace preflight reports an unsupported host as blocked instead of bypassing host policy. This is separate from normal PR checks and does not validate Internet access or provider credentials.
