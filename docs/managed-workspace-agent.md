# Managed workspace agents

A local operator can enable `cli_agent` for a pinned Codex or Claude profile. The controller sends the v1 capability selector `{"ref":"job-scratch","access":"read_write"}`. The Runner stages `request.json` in a fresh workspace. The CLI uses its native tools and writes a single bounded JSON object to `result.json`. The controller validates that candidate against its workflow contract and owns artifact promotion. The single-step limit applies to Runner dispatch. The harness may run multiple native tool turns within the job deadline. Native workspace receipts omit provider token usage, so enforce a model budget at the gateway.

## Configure a workspace profile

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

4. Run `ap-runner doctor --profile workspace --mode cli_agent --online` under the service identity. Submit one bounded live candidate before enabling the profile for a workflow. For Claude structured inference use the same network policy and `doctor --mode cli_gateway --online`.

For example, place a reviewed standalone Codex ELF at `/opt/ap-runner/managed-runtime/rootfs/usr/local/bin/codex` and use this CLI profile JSON with the corresponding installed version.

```json
{"driver":"codex","executable":"/usr/local/bin/codex","version":"codex-cli 0.179.0","home":"/home/provider"}
```

The outer network namespace permits TCP to the single configured proxy. Its operator-controlled destination allowlist must reject host/LAN/metadata destinations and allow only the selected gateway and explicitly approved dependency sources. Keep upstream keys, subscription homes and operator credentials outside the jail. Use a dedicated gateway-compatible runtime image without secret mounts. Distribute the approved gateway CA through the runtime if necessary.

Codex uses its native workspace-write sandbox. Its tool network is off by default. Set `tool_network: true` for a Codex workspace profile to allow compatible package managers to use the outer allowlisting proxy. Install into the ephemeral workspace with user-mode commands such as `npm ci` or a workspace Python virtual environment. Claude uses a version-pinned Bash sandbox with initialization required, an explicit tool list and MCP disabled. Provision Claude dependencies in the signed image. Claude tool-network enablement and AGY remote tools require separate provider-specific acceptance. AGY documents that its sandbox flag may have no effect when native isolation is unavailable.

- [Codex model provider configuration](https://learn.chatgpt.com/docs/config-file/config-advanced)
- [Claude Code LLM gateways](https://code.claude.com/docs/en/llm-gateway)
- [AGY CLI reference](https://antigravity.google/docs/cli/reference/)

## AVG Director acceptance

Use the [AVG `programmatic-video` Director adapter](https://github.com/toancong/auto-video-gen/blob/970c3f5920aad86fb2869c3a955fb8c5b973add5/avg_core/director_transport.py) with a disposable Studio DB, a Classic brief without external references, and an explicitly selected Runner registration. The fixture in `tests/fixtures/avg_director_offers.json` comes from that adapter with synthetic inputs. It covers the three wire modes and the five valid mode/driver combinations. The adapter assigns a 60-second job, one step and a 2048-token bound. Its native workspace mode selects Codex.

1. Set `AVG_RUNNER_DIRECTOR_ENABLED=1` and `AVG_RUNNER_DIRECTOR_REGISTRATION` to the enrolled staging registration. Disable AVG probes for this registration. Enqueue with `python -m avg_core.cli --db "$DB" runner-director-start "$GEN" --driver codex --runner-model "$MODEL" --runner-profile "$PROFILE" --runner-mode cli_agent`.
2. Run one `ap-runner controller-json-once --state "$STATE" --alias "$ALIAS" --profile "$PROFILE" --driver codex --model "$MODEL"`. Check the completed receipt uses the same job key, attempt and request digest and contains a single object at `result.json_value`.
3. Apply through AVG with `python -m avg_core.cli --db "$DB" runner-director-apply "$GEN" --run-id "$RUN_ID"`. Check `status` and `trace` for the passed Director stage and the `direction.json` artifact. Repeat the transport delivery to verify it reuses the receipt, then continue native AVG rendering and review through Studio.

For full Studio acceptance use the [AVG workflow and export guide](https://github.com/toancong/auto-video-gen/blob/970c3f5920aad86fb2869c3a955fb8c5b973add5/skills/avg-external-author/SKILL.md). Studio owns its SQLite state, stage artifacts, voice inputs, renderer, final MP4 and editorial approval. These remain outside the Runner workspace.
