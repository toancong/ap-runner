# Managed workspace agents

Use the direct native profile where the vendor supports the required account and sandbox boundaries. The controller sends the v1 capability selector `{"ref":"job-scratch","access":"read_write"}`. The Runner stages `request.json` in a fresh workspace. The CLI uses its own native tools, discovers dependencies and writes one bounded JSON object to `result.json`; no Runner tool loop interprets individual native calls. For jobs carrying input/output artifact manifests, the runner verifies downloaded bytes before launch and mounts `/workspace/input` read-only inside the managed sandbox, while `/workspace/output` and normal scratch files remain writable. The controller validates the candidate against its workflow contract and owns artifact promotion. The single-step limit applies to Runner dispatch, not internal native tool turns. Native workspace receipts may omit provider token usage; enforce provider budgets independently.

The three provider adapters use the same managed launch and attempt lifecycle. Direct subscription setup uses each unmodified vendor CLI in the dedicated profile and requires its native protection to be effective; [setup and acceptance](managed-setup.md) explain compatibility and readiness. Gateway configuration is optional and is not evidence of direct subscription support.

## Configure a gateway workspace profile

1. Create a dedicated profile with `managed_setup.py apply --profile workspace`. Install the reviewed CLI in the profile's read-only runtime image and pin its exact `--version` output, absolute in-jail executable and driver with `configure-cli-provider --state /var/lib/ap-runner --profile workspace --file PROFILE.json`. Retain the `home` field in the profile JSON for compatibility. The gateway launches use the jail's ephemeral `/runner-home` tmpfs. Custom jail policies need this mount.
2. Configure a trusted HTTPS model gateway that owns provider credentials. Use an OpenAI Responses-compatible base URL for Codex and a Claude Code-compatible gateway for Claude. Authorize only the operator's dedicated proxy identity to reach this gateway and enforce per-runner budgets at the gateway. The CLI job may reach the gateway from an authorized workspace. Treat gateway access as a per-profile capability.
3. Set the root-owned `/etc/ap-runner/network-profiles/workspace.json`. Substitute the fixed public IPv4 of the dedicated allowlisting proxy and the approved gateway URL.

   ```json
   {
     "mode": "cli_gateway_proxy",
     "address": "PROXY_PUBLIC_IPV4",
     "port": 3128,
     "gateway": "https://models.example.net/v1",
     "tool_network": false
   }
   ```

4. Run `ap-runner doctor --profile workspace --mode cli_agent --driver DRIVER --online` under the service identity. Submit one bounded live candidate before enabling the profile for a workflow. For Claude structured inference use the same network policy and `doctor --mode cli_gateway --online`.

For example, place a reviewed standalone Codex ELF at `/opt/ap-runner/managed-runtime/rootfs/usr/local/bin/codex` and use this CLI profile JSON with the corresponding installed version.

```json
{"driver":"codex","executable":"/usr/local/bin/codex","version":"codex-cli 0.179.0","home":"/home/provider"}
```

The outer network namespace permits TCP to the single configured proxy. Its operator-controlled destination allowlist must reject host/LAN/metadata destinations and allow only the selected gateway and explicitly approved dependency sources. Keep upstream keys, subscription homes and operator credentials outside the jail. Use a dedicated gateway-compatible runtime image without secret mounts. Distribute the approved gateway CA through the runtime if necessary.

Codex uses its native workspace-write sandbox. Its tool network is off by default. Set `tool_network: true` for a Codex workspace profile to allow compatible package managers to use the outer allowlisting proxy. Install into the ephemeral workspace with user-mode commands such as `npm ci` or a workspace Python virtual environment. Claude uses a version-pinned Bash sandbox with initialization required, an explicit tool list and MCP disabled. Provision Claude dependencies in the signed image. Claude tool-network enablement and AGY remote tools require separate provider-specific acceptance. AGY documents that its sandbox flag may have no effect when native isolation is unavailable.

- [Codex model provider configuration](https://learn.chatgpt.com/docs/config-file/config-advanced)
- [Claude Code LLM gateways](https://code.claude.com/docs/en/llm-gateway)
- [AGY CLI reference](https://antigravity.google/docs/cli/reference/)

## Verify a controller integration

Use an enrolled test registration and a disposable controller instance. Submit a bounded JSON job with the selected driver, profile and model. Run one `ap-runner controller-json-once --state "$STATE" --alias "$ALIAS" --profile "$PROFILE" --driver "$DRIVER" --model "$MODEL"`. Verify that the completed receipt preserves the job key, attempt and request digest and contains one JSON object at `result.json_value`.

Reconcile a repeated delivery before promoting anything. The controller owns workflow-specific validation, persistent artifacts and acceptance. The synthetic wire fixture exercises three mode selectors and five mode/driver pairs; it does not verify live credentials, provider availability or an entire downstream workflow.
