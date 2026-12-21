# Managed Linux setup

Use Ubuntu 24.04 or Debian 12/13 on x86-64 or ARM64. On an administrator-controlled host, build a locked release and run the reviewed setup helper from a trusted path.

```sh
cargo build --locked --release --bin ap-runner
python3 -I deploy/managed_setup.py plan
sudo python3 -I deploy/managed_setup.py apply
sudo install -D -m 0755 target/release/ap-runner /usr/local/bin/ap-runner
sudo -u ap-runner -- /usr/local/bin/ap-runner doctor
```

Setup installs distro dependencies, provisions the dedicated service and CLI accounts, and builds the signed distro image with an offline jail policy. It verifies and builds the pinned NsJail and Kafel sources under a separate unprivileged identity when a trusted NsJail binary is absent. An administrator can supply a reviewed binary with `--nsjail-binary PATH --nsjail-sha256 SHA256`. Subsequent setup runs preserve root-owned policies and add the empty CLI home mountpoint to earlier managed images. For a gateway upgrade, use a new profile name to generate the current jail policy.

Use `apply --runtime-package ffmpeg --runtime-package fonts-noto-core` on the first setup to include extra signed distro packages in the jail image. Use `--profile NAME` to create a separate jail and network policy for a selected controller profile. The generated jail gives each execution a private workspace, a read-only base image and a bounded temporary filesystem. The packaged systemd unit also caps host-side workspace scratch at 1 GiB. Use a dedicated quota or bounded temporary filesystem when running outside that unit.

`managed_setup.py check` checks host files and accounts. Run `ap-runner doctor` as the service identity to verify the actual kernel, NsJail and workspace path. If the namespace fails, check whether the kernel and per-program AppArmor policy allow nested user namespaces for the service. An online profile also needs `/dev/net/tun`, slirp4netns and nftables. Use `doctor --profile NAME --mode cli_agent --online` for the configured gateway's HTTPS path. A provider call and its native tools are verified separately with a dedicated live job.

## Operator CLI lifecycle

Run the helper under the separate `ap-runner-cli` user. Substitute `codex`, `agy` or `claude` for the provider.

```sh
sudo -u ap-runner-cli -- python3 -I /trusted/path/managed_cli.py codex install
sudo -u ap-runner-cli -- python3 -I /trusted/path/managed_cli.py codex update --version 0.179.0
sudo -u ap-runner-cli -- python3 -I /trusted/path/managed_cli.py codex login
sudo -u ap-runner-cli -- python3 -I /trusted/path/managed_cli.py codex status
sudo -u ap-runner-cli -- python3 -I /trusted/path/managed_cli.py codex logout
```

Use a private interactive terminal for login. Codex and Claude install from the official npm packages. Codex updates take an exact version. AGY uses its Linux installer and native update. The AGY installer accepts an optional `--installer-sha256`, and AGY authentication uses an active D-Bus session and unlocked keyring belonging to `ap-runner-cli`. Each provider has a dedicated local home. The lifecycle homes stay outside job mounts.

Managed Codex subscription inference uses a separate, pinned jail home. Follow the [Codex provisioning steps](managed-provider-boundary.md#experimental-codex-subscription-inference) and use the native login actions under the Runner service identity.

```sh
sudo -u ap-runner -- ap-runner codex-auth --state /var/lib/ap-runner --profile codex --action login
sudo -u ap-runner -- ap-runner codex-auth --state /var/lib/ap-runner --profile codex --action status
sudo -u ap-runner -- ap-runner codex-auth --state /var/lib/ap-runner --profile codex --action logout
```

Use the [workspace gateway profile](managed-workspace-agent.md) for native Codex or Claude workspace jobs. Claude can also use the gateway for tool-free structured inference. AGY lifecycle and protocol fixtures are available. AGY remote execution remains disabled pending an isolated authentication and tool boundary.

## Local verification

```sh
cargo test --locked --all-targets
python3 -m unittest discover -s deploy -p 'test_*.py'
python3 -m unittest discover -s tests -p 'test_*.py'
cargo test --locked --lib real_nsjail_workspace_and_host_boundary -- --ignored
cargo test --locked --lib managed_network::tests::real_ -- --ignored --skip real_proxy_egress_enforcement
```

The first three commands include synthetic provider, lifecycle and controller fixtures. The last two exercise real Linux isolation with synthetic workload data. Run them on a non-root Linux account with trusted NsJail, static BusyBox at `/usr/bin/busybox`, nftables, slirp4netns and user namespaces. The separately ignored egress packet test expects a disposable outer network namespace with only loopback and the synthetic addresses declared by the test.
