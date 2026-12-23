# Managed Linux setup

Use Ubuntu 24.04 or Debian 12/13 on x86-64 or ARM64. On an administrator-controlled host, prefer the matching verified native package. For a source build, use the following commands from a trusted checkout.

```sh
cargo build --locked --release --bin ap-runner
python3 -I deploy/managed_setup.py plan
sudo python3 -I deploy/managed_setup.py apply
sudo install -D -m 0755 target/release/ap-runner /usr/local/bin/ap-runner
sudo -u ap-runner -- /usr/local/bin/ap-runner doctor
```

Setup installs distro dependencies, provisions the dedicated service and CLI accounts, and builds the signed distro image with an offline jail policy. It verifies and builds the pinned NsJail and Kafel sources under a separate unprivileged identity when a trusted NsJail binary is absent. An administrator can supply a reviewed binary with `--nsjail-binary PATH --nsjail-sha256 SHA256`. Subsequent setup runs preserve root-owned policies and add the empty CLI home mountpoint to earlier managed images. For a gateway upgrade, use a new profile name to generate the current jail policy.

Use `apply --runtime-package ffmpeg --runtime-package fonts-noto-core` on the first setup to include extra signed distro packages in the jail image. Use `--profile NAME` to create a separate jail and network policy for a selected controller profile. The generated jail gives each execution a private workspace, a read-only base image and a bounded temporary filesystem. The packaged systemd unit also caps host-side workspace scratch at 1 GiB. Use a dedicated quota or bounded temporary filesystem when running outside that unit.

`managed_setup.py check` checks host files and accounts. Run `ap-runner doctor` as the service identity to verify the actual kernel, NsJail and workspace path. If the namespace fails, check whether the kernel and per-program AppArmor policy allow nested user namespaces for the service. An online profile also needs `/dev/net/tun`, slirp4netns and nftables. Doctor does not make an external HTTPS probe by default. Use `--online` to verify public web access or the configured CLI gateway HTTPS origin. Single-destination API and inference proxies do not define a probe origin. A provider call and native tools are verified separately with an explicit live job.

## Connect an operator-installed CLI

Install, update and remove each CLI yourself with the vendor's instructions for [Codex](https://developers.openai.com/codex/cli/), [Antigravity](https://antigravity.google/docs/cli/) or [Claude Code](https://code.claude.com/docs/en/setup). Check the applicable [OpenAI](https://openai.com/policies/terms-of-use/), [Google](https://antigravity.google/terms/) and [Anthropic](https://code.claude.com/docs/en/legal-and-compliance) terms before enabling unattended use. Only run your own authorized workloads on your account. Do not share accounts or redistribute a staged image.

Use a trusted standalone Linux ELF from the vendor. Check your PATH before invoking a local CLI. Run these commands as the operator from the reviewed checkout. The version command runs under your own identity. Setup stages only the selected executable in a root-owned directory and mounts it read-only into one profile. A script wrapper requires the underlying vendor ELF. No credentials or host home are imported.

```sh
ap-runner discover
driver=codex
sudo python3 -I deploy/managed_setup.py apply --cli "$driver" --allow-internet \
  --binary "$(command -v "$driver")" --cli-version "$("$driver" --version)"
ar() { sudo -u ap-runner -- /usr/local/bin/ap-runner "$@"; }
ar codex-auth --state /var/lib/ap-runner --profile "$driver" --action login
ar doctor --mode cli_agent --profile "$driver" --driver "$driver"
```

The default profile name for a CLI is its driver. Use `--profile NAME` only for a separate installation or policy. The experimental direct native pilot supports the reviewed Codex 0.180.0 permission profile; checking versions on launch is not a substitute for validating a new native sandbox. Use a private terminal for [device login](https://developers.openai.com/codex/auth/). The CLI manages its own session and refresh in a dedicated home. Use the same command with `status` or `logout`. Repeating setup preserves the account and policy. A changed binary or version requires a new profile and revalidation. The staged copy remains pinned until retired. Log out and retire the old profile before switching. Use one service state per installation.

For the direct Codex profile Doctor checks the jail, workspace, host marker, pinned version, native sandbox and local login status. Add `--online` for the separate HTTPS probe. Add `--alias NAME` after enrollment to check the controller. Only `--live-model MODEL` requests a potentially billable execution. It checks a fresh workspace challenge. It does not certify general tool safety, subscription entitlement for other models, or downstream workflow acceptance.

Use `discover` to locate the other vendor CLIs without starting them. Direct Claude and AGY workspace execution is unsupported. AGY needs an isolated Linux keyring and a verified tool boundary; Claude needs proof that native tools cannot access the subscription home. Do not pass host D-Bus sockets, keyrings or tokens. An explicitly provisioned [gateway profile](managed-workspace-agent.md) is a separate test path, not subscription support. Optional `managed_cli.py DRIVER login|status|logout|version` operates on separately installed CLIs under the dedicated operator account. Its local sessions are never mounted into jobs.

## Internet and trust boundary

New profiles are offline unless the operator explicitly supplies `--allow-internet` at CLI profile creation. This writes `public_internet`; repeating setup never replaces an existing operator policy. To change an existing profile, review and update its root-owned network policy explicitly. The private network permits IPv4 HTTP and HTTPS and DNS to 1.1.1.1 and 1.0.0.1. It drops local, private, link-local, reserved and metadata destinations and snapshots specific IPv4 host routes before connecting slirp. IPv6 and other ports remain closed. Environments blocking public DNS, using split default routes, changing routes during a job or exposing internal services via public NAT need a reviewed restricted policy. Public web access allows data uploads. Treat all job inputs as data that may leave the machine.

Codex uses a named permission profile with workspace and temporary writes, network access and provider home denial. A fresh PID namespace and a synthetic marker check guard against inherited proc-root views. The canary samples shell access and cannot prove every harness operation safe. Use only trusted jobs during the pilot. See the [separate restricted inference boundary](managed-provider-boundary.md) for the older Codex inference protocol.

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
