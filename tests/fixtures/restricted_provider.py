#!/usr/bin/python3
"""Protocol fixture, not an installed provider or a sandbox test."""
import json
import os
import pathlib
import sys


def emit(value):
    print(json.dumps(value), flush=True)


driver = pathlib.Path(sys.argv[0]).stem
home = pathlib.Path(os.environ["HOME"])
case = (home / "fixture-case").read_text()
args = sys.argv[1:]
assert "OPENAI_API_KEY" not in os.environ
assert "ANTHROPIC_API_KEY" not in os.environ
assert "GEMINI_API_KEY" not in os.environ
assert "RUNNER_PROVIDER_CONFIG" not in os.environ
assert (pathlib.Path.cwd().stat().st_mode & 0o077) == 0
candidate = {"answer": "fixture"}
model = "fixture-model"
if args == ["--version"]:
    print("fixture 1")
elif args == ["auth", "status"]:
    emit({"loggedIn": True, "authMethod": "api_key" if case == "wrong-account" else "claude.ai"})
elif driver == "claude":
    assert args[args.index("--tools") + 1] == "" and "--strict-mcp-config" in args
    assert args[args.index("--setting-sources") + 1] == "" and "--no-session-persistence" in args
    if case == "native-default":
        assert "--model" not in args
    else:
        assert args[args.index("--model") + 1] == model
    assert os.environ["CLAUDE_CODE_MAX_OUTPUT_TOKENS"] == "128"
    raw = sys.stdin.read()
    assert "fixture prompt" in raw
    if case == "attachment":
        import base64
        assert args[args.index("--input-format") + 1] == "stream-json"
        assert args[args.index("--output-format") + 1] == "stream-json" and "--verbose" in args
        item = json.loads(raw)["message"]["content"][1]
        assert item["type"] == "image" and item["source"]["media_type"] == "image/png"
        assert base64.b64decode(item["source"]["data"]) == b"\x89PNG\r\n\x1a\nfixture"
    (home / "called").touch()
    emit({"type": "result", "subtype": "success", "is_error": False, "num_turns": 1,
          "modelUsage": {model: {}}, "usage": {"input_tokens": 9, "output_tokens": 2,
          "cache_read_input_tokens": 4, "cache_creation_input_tokens": 2}, "structured_output": candidate})
else:
    assert args == ["app-server", "--listen", "stdio://"]
    for line in sys.stdin:
        request = json.loads(line)
        method = request["method"]
        params = request.get("params", {})
        if method == "initialized":
            if case in ("remote-disabled", "remote-connected", "remote-enrolled", "unknown-notification"):
                if case == "unknown-notification":
                    emit({"method":"unknown/secret-token","params":{"secret":"secret-value"}})
                else:
                    emit({"method":"remoteControl/status/changed","params":{
                        "status":"connected" if case == "remote-connected" else "disabled",
                        "environmentId":"synthetic-enrollment" if case == "remote-enrolled" else None,
                        "serverName":"synthetic-host","installationId":"synthetic-id"}})
            continue
        result = {}
        if method == "account/read":
            result = {"account": {"type":"chatgpt"}}
        elif method == "config/read":
            result = {"config": {"mcp_servers": {"fixture-disabled": {"enabled": True}}}}
        elif method == "thread/start":
            assert params["approvalPolicy"] == "never" and params["sandbox"] == "read-only"
            assert params["ephemeral"] and params["dynamicTools"] == []
            if case == "native-default":
                assert "model" not in params
            else:
                assert params["model"] == model
            assert not params["config"]["mcp_servers"]["fixture-disabled"]["enabled"]
            result = {"thread": {"id": "thread-1", "ephemeral": True}, "model": model,
                      "modelProvider": "openai", "cwd": params["cwd"], "approvalPolicy": "never",
                      "sandbox": {"type": "readOnly", "networkAccess": False}}
        elif method == "turn/start":
            assert "fixture prompt" in params["input"][0]["text"]
            if case == "attachment":
                item = params["input"][1]
                assert item["type"] == "localImage"
                assert pathlib.Path(item["path"]).read_bytes() == b"\x89PNG\r\n\x1a\nfixture"
            (home / "called").touch()
            result = {"turn": {"id": "turn-1"}}
        emit({"id": request["id"], "result": result})
        if method == "turn/start":
            scope = {"threadId":"thread-1", "turnId":"turn-1"}
            if case in ("remote-disabled", "remote-connected-during-turn"):
                emit({"method":"remoteControl/status/changed","params":{
                    "status":"connected" if case == "remote-connected-during-turn" else "disabled",
                    "environmentId":None}})
            if case == "native-event":
                emit({"method":"item/started", "params": {**scope, "item":{"type":"commandExecution"}}})
            emit({"method":"item/completed","params":{**scope,"item":{"type":"agentMessage","text":json.dumps(candidate)}}})
            emit({"method":"thread/tokenUsage/updated","params":{**scope,"tokenUsage":{"total":{
                "inputTokens":9,"outputTokens":2,"cachedInputTokens":4,"reasoningOutputTokens":1}}}})
            emit({"method":"turn/completed","params":{**scope,"turn":{"id":"turn-1","status":"completed"}}})
