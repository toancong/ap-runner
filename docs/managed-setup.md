# Managed Linux setup

This is an attended bootstrap on Ubuntu 24.04 or Debian 12/13
(x86-64 or ARM64), not a remote provisioning endpoint. Build or obtain the
reviewed Runner binary first. Run the reviewed setup script from a location
controlled by the administrator. The setup command makes intentional host
changes: distro packages, two system accounts, a dedicated distro runtime,
and create-only root-owned policies. It does not enable or restart services.

```sh
cargo build --locked --release --bin ap-runner
python3 -I deploy/managed_setup.py plan
sudo python3 -I deploy/managed_setup.py apply
sudo python3 -I deploy/managed_setup.py check
```

If the host has no trusted `/usr/bin/nsjail`, the setup can build pinned
official NsJail 3.6 and its pinned Kafel dependency. The installer verifies
both archive digests and builds under a separate non-root identity with
network disabled. Run only on a supported, administrator-controlled host:

```sh
sudo python3 -I deploy/managed_setup.py apply --build-nsjail
```

Alternatively supply a vetted, host-compatible ELF without building on the
host: `apply --nsjail-binary /path/to/reviewed/nsjail --nsjail-sha256 APPROVED_SHA256`.
The setup reuses an existing trusted binary rather than replacing it.

The host helper does not build unchecked source as root, overwrite an
existing executable or policy, or weaken kernel or AppArmor restrictions.
Trust the OS package sources on the host. Offline is the default; select an
approved route-specific egress policy only after reviewing
[the provider boundary](managed-provider-boundary.md). A provider proxy is not
a general Internet/package-download route.

Install the verified binary to a trusted host path before changing users.
Run this with the same identity and service restrictions used for execution:

```sh
sudo -u ap-runner -- /usr/local/bin/ap-runner doctor
sudo -u ap-runner -- /usr/local/bin/ap-runner doctor --profile codex --mode cli_inference
```

The second example assumes a separately configured `codex` jail. The doctor
starts the actual namespace and NsJail launch path with a fixed program in
disposable scratch space. It does not read Runner state, launch a provider,
make a network request to verify connectivity, or certify a custom mount
policy. It therefore cannot verify login, billing, managed tools or an entire
controller workflow. Keep the existing service configuration and enrollment
procedures separate.

## Operator CLI lifecycle

Run the helper under the separate `ap-runner-cli` account, from an
administrator-controlled readable copy. Replace `codex` with `agy` or
`claude` to manage that provider:

```sh
sudo -u ap-runner-cli -- python3 -I /path/to/managed_cli.py codex install
sudo -u ap-runner-cli -- python3 -I /path/to/managed_cli.py codex login
sudo -u ap-runner-cli -- python3 -I /path/to/managed_cli.py codex version
sudo -u ap-runner-cli -- python3 -I /path/to/managed_cli.py codex update --version 0.179.0
sudo -u ap-runner-cli -- python3 -I /path/to/managed_cli.py codex logout
```

Login requires a private interactive terminal. Do not put passwords or
tokens on the command line or in public logs. AGY additionally needs that
dedicated user's own active D-Bus session and unlocked keyring; do not
forward an operator's personal keyring. AGY uses the official Linux
installer and native update; its optional installer digest is
`--installer-sha256`. The Codex and Claude commands use their official npm
packages. Updating a CLI is not approval to run a different version in a
managed job.

These commands run trusted vendor software in the operator lifecycle
account, not the job sandbox. They keep local provider directories separate
from controller state; they do not bind or copy account credentials into a
jail. The three local provider directories are not a security boundary
against other software running as that same lifecycle account.

### Sign in to the managed Codex account

The operator lifecycle home above is deliberately not mounted into a managed
job. To authenticate the separate managed Codex profile, provision the
[dedicated Codex jail](managed-provider-boundary.md#experimental-codex-subscription-inference)
and its approved proxy, then run as the same dedicated Runner service user:

```sh
sudo -u ap-runner -- ap-runner codex-auth --state /var/lib/ap-runner --profile codex --action login
sudo -u ap-runner -- ap-runner codex-auth --state /var/lib/ap-runner --profile codex --action status
```

The login opens Codex's official device authorization flow in the current
private terminal. Complete it in the browser; do not send the device code to
anyone. Use `--action logout` for the same managed account. All three actions
share the inference account lock, use the same pinned version and file-backed
credential location inside the jail, and do not accept an API key or export
tokens. The command never invokes a remote job. Status is not a successful
inference or a native tool capability check.

## What is supported

| Capability | Managed remote status |
| --- | --- |
| API inference | Bounded structured result; approved route-specific egress only |
| Codex CLI inference | Restricted pilot, version 0.179.0 and dedicated jail credentials; separate real-provider acceptance required |
| AGY / Claude CLI inference | Blocked pending provider-specific credential isolation |
| Native workspace tools | Blocked for remote jobs; no bypass or host fallback |
| Dependencies | Baseline tools installed into the dedicated runtime; unrestricted package downloads during agent jobs are not enabled |

These tools do not change the versioned controller contract. For a real
acceptance test, record the exact binary and service identity, compare
namespace identity with the host, verify approved egress and denied direct
egress using synthetic requests, check cleanup on interruption, then run one
bounded inference with a dedicated account. Check the final receipt and
artifact with the controller. Never replace the real account test with an
installer, a successful login, or an offline fixture.

```sh
python3 -m unittest discover -s deploy -p 'test_*.py'
cargo test --locked --all-targets
```

The ordinary suites use synthetic provider/transport data and leave the
host untouched. For real Linux boundary tests and prerequisites see
[the provider boundary](managed-provider-boundary.md#acceptance).
