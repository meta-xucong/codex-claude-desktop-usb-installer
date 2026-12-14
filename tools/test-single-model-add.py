"""Windows loopback acceptance for two specific manager model additions."""
import argparse
import json
import os
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import subprocess
import sys
from threading import Thread

REPO = Path(__file__).resolve().parents[1]
APP = REPO / "src-tauri/src/app"
CLAUDE = "glm-5.3-flash"
CODEX = "gemini-4-neon"
ALIAS = "claude-sonnet-5-5-alchemy-structured"


def save(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2), encoding="utf-8")


def load(path):
    return json.loads(path.read_text(encoding="utf-8-sig"))


class Gateway(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        model = body.get("model")
        prior = self.server.calls
        message = self.path == "/v1/messages" and model == CLAUDE and body.get("stream") is True and self.headers.get("anthropic-version") == "2023-06-01"
        response = (self.path == "/v1/responses" and model == CODEX and body.get("stream") is True
                    and body.get("reasoning", {}).get("effort") == "medium")
        accepted = (message or response) and model not in [row["model"] for row in prior] and self.headers.get("Authorization") == "Bearer fixture-only"
        status = 200 if accepted else 400
        request_id = f"req-local-{len(prior) + 1}"
        prior.append(dict(path=self.path, model=model, status=status, request_id=request_id))
        save(self.server.journal, prior)
        kind = "application/json"
        if not accepted:
            payload = b'{"error":{"type":"invalid_request_error"}}'
        elif message:
            kind = "text/event-stream"
            events = [
                {"type": "message_start", "message": {"type": "message", "role": "assistant"}},
                {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}},
                {"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "OK"}},
                {"type": "content_block_stop", "index": 0},
                {"type": "message_stop"},
            ]
            payload = "".join(f"data: {json.dumps(event)}\n\n" for event in events).encode()
        else:
            kind = "text/event-stream"
            response = {"id": "resp-local", "model": model, "status": "completed", "output": [
                {"id": "msg-local", "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "OK"}]}
            ]}
            payload = f"data: {json.dumps({'type': 'response.completed', 'response': response})}\n\n".encode()
        self.send_response(status)
        self.send_header("content-type", kind)
        self.send_header("x-request-id", request_id)
        self.send_header("content-length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("test_binary", type=Path)
    parser.add_argument("run_directory", type=Path)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--reopen-only", action="store_true")
    mode.add_argument("--policy-only", action="store_true")
    args = parser.parse_args()
    root = args.run_directory.resolve()
    profile = root / "profile.json"
    base = root / "worker"
    helper = str(base / "Get-UsbClaudeCredential.ps1")
    env = dict(os.environ, USB_PAIR_TEST_ROOT=str(root), CAM_CLAUDE_ID="fixture")
    binary = str(args.test_binary.resolve())

    def native(case, phase):
        run = subprocess.run([binary, "single_target_" + case + "_acceptance", "--ignored", "--test-threads=1"],
                             env=dict(env, USB_PAIR_TEST_PHASE=phase), stdout=subprocess.PIPE,
                             stderr=subprocess.STDOUT, timeout=45)
        out = run.stdout.decode("utf-8", errors="replace")
        assert run.returncode == 0 and "1 passed;" in out, out

    def defaults(value, *, refresh=False, preparing=False):
        script = r"""
$ErrorActionPreference='Stop'
$src=$env:USB_PAIR_WORKER
$ast=[Management.Automation.Language.Parser]::ParseFile($src,[ref]$null,[ref]$null)
foreach ($name in 'ReadJson','PutText','TestNativeModelRow','SetNativeDefaults') {
    $fn=$ast.Find({param($node) $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -ceq $name},$false)
    . ([ScriptBlock]::Create($fn.Extent.Text))
}
$base=Join-Path $env:USB_PAIR_TEST_ROOT 'worker'
$profilePath=Join-Path $env:USB_PAIR_TEST_ROOT 'profile.json'
$helper=Join-Path $base 'Get-UsbClaudeCredential.ps1'
$action=$env:CAM_CLAUDE_ACTION
SetNativeDefaults -refresh:($env:USB_PAIR_REFRESH -eq "yes")
"""
        ps = Path(os.environ["SystemRoot"]) / "System32/WindowsPowerShell/v1.0/powershell.exe"
        subprocess.run([str(ps), "-NoProfile", "-NonInteractive", "-Command", script], check=True, timeout=20,
                       env=dict(env, USB_PAIR_WORKER=str(APP / "claude_desktop.ps1"), CAM_CLAUDE_NATIVE_DEFAULTS=value,
                                CAM_CLAUDE_MODEL_REQUEST=value, USB_PAIR_REFRESH="yes" if refresh else "no",
                                CAM_CLAUDE_ACTION="prepare" if preparing else "open"))

    if not args.reopen_only:
        root.mkdir(parents=True, exist_ok=False)
        (root / "disposable-test-root").touch()
        (root / "codex").mkdir()
        base.mkdir()
        native("claude", "defaults")
        filtered = load(root / "filtered-defaults.json")
        assert [r["name"] for r in filtered] == ["claude-sonnet-5-5", "claude-opus-5-5"]
        personal = dict(inferenceCredentialHelper=helper, modelDiscoveryEnabled=False,
                        inferenceModels=[{"name": ALIAS}], locale="zh-CN")
        save(profile, personal)
        defaults(json.dumps(filtered))
        assert load(profile) == personal
        save(profile, dict(inferenceCredentialHelper=helper, locale="zh-CN"))
        defaults(json.dumps(filtered))
        assert load(profile)["inferenceModels"] == filtered
        before = profile.stat().st_mtime_ns
        defaults("")  # Already initialized. No network lookup, write or worker retry.
        assert profile.stat().st_mtime_ns == before
        if args.policy_only:
            receipt = base / "shared/models.json"
            receipt.parent.mkdir()
            stamp = base / "native-defaults.json"
            marker = {"inferenceCredentialHelper": helper, "locale": "zh-CN"}
            # A mixed seed subsequently edited by the manager has a nonempty original.
            original = [{"name":"gemini-4-neon"}, filtered[1], {"name":"glm-demo"}]
            manual_model = {"name":"kimi-k2.5","labelOverride":"Personal Kimi"}
            mixed = original + [manual_model]
            save(stamp, {"identity":"fixture","models":original})
            save(profile, dict(marker, modelDiscoveryEnabled=False, inferenceModels=mixed))
            save(receipt, {"original":{"inferenceModels":original}, "applied":{"inferenceModels":mixed},
                           "added":[manual_model]})
            defaults("", preparing=True)
            assert load(profile)["inferenceModels"] == [filtered[1], manual_model]
            assert load(receipt)["original"]["inferenceModels"] == [filtered[1]]
            assert load(receipt)["added"] == [manual_model]
            wrong_seed = [filtered[1], {"name":"gemini-4-neon","anthropicFamilyTier":"sonnet"}, filtered[0]]
            save(stamp, {"identity":"fixture","models":wrong_seed})
            save(profile, dict(marker, modelDiscoveryEnabled=False, inferenceModels=wrong_seed))
            defaults("", preparing=True)
            assert load(profile)["inferenceModels"] == [filtered[1], filtered[0]]
            assert load(stamp)["models"] == load(profile)["inferenceModels"]
            manual = wrong_seed + [{"name":"glm-5.3-flash"}]
            save(profile, dict(marker, modelDiscoveryEnabled=False, inferenceModels=manual))
            defaults("", preparing=True)
            assert load(profile)["inferenceModels"] == manual
            save(receipt, {"original": {}, "applied": {"inferenceModels": manual,
                                                      "modelDiscoveryEnabled": False},
                           "added": [manual[-1]]})
            defaults(json.dumps(filtered), refresh=True)
            assert load(profile)["inferenceModels"] == [filtered[1], filtered[0], manual[-1]]
            assert load(receipt)["applied"]["inferenceModels"] == load(profile)["inferenceModels"]
            current = {"inferenceModels": [filtered[0], {"name": ALIAS}, {"name": CLAUDE}],
                       "modelDiscoveryEnabled": False}
            save(profile, dict(marker, **current))
            save(receipt, {"original": {}, "applied": current, "added": [{"name": CLAUDE}]})
            defaults("")
            assert load(profile)["inferenceModels"] == [filtered[0], {"name": CLAUDE}]
            assert load(receipt)["applied"]["inferenceModels"] == load(profile)["inferenceModels"]
            save(profile, dict(marker, **current))
            save(receipt, {"original": {}, "applied": current, "added": [{"name": ALIAS}]})
            defaults("")
            assert load(profile)["inferenceModels"] == current["inferenceModels"]
            # The last confirmed directory wins after an interrupted refresh.
            save(profile, dict(marker, modelDiscoveryEnabled=False, inferenceModels=filtered))
            save(stamp, {"identity": "fixture", "models": [filtered[1]], "previous": filtered})
            defaults("")
            assert load(profile)["inferenceModels"] == [filtered[1]]
            assert "previous" not in load(stamp)
            defaults(json.dumps(filtered), refresh=True)
            assert load(profile)["inferenceModels"] == filtered
            defaults("null", refresh=True)
            assert load(profile)["inferenceModels"] == filtered
            save(profile, marker)
            defaults("null")
            assert load(stamp)["offline"] is True
            assert ALIAS not in load(profile)["inferenceModels"]
            defaults("")
            defaults(json.dumps(filtered), refresh=True)
            assert load(stamp)["offline"] is False
            assert load(profile)["inferenceModels"] == filtered
            assert load(profile)["locale"] == "zh-CN"
            print("PASS: legacy inherited alias removed; explicit alias retained; interrupted, offline and online defaults.")
            return
        with HTTPServer(("127.0.0.1", 0), Gateway) as server:
            server.calls = []
            server.journal = root / "requests.json"
            env["USB_PAIR_TEST_PORT"] = str(server.server_port)
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                native("claude", "probe")
                request = dict(operation="add", model=CLAUDE, entry={"name": CLAUDE})
                subprocess.run([sys.executable, "-I", str(APP / "claude_shared.py"), "models", "unused",
                                str(profile), str(base)], env=dict(env, CAM_CLAUDE_MODEL_REQUEST=json.dumps(request)),
                               check=True, timeout=20)
                native("codex", "probe")
            finally:
                server.shutdown()
                thread.join(5)
    assert (root / "disposable-test-root").is_file()
    calls = load(root / "requests.json")
    assert [r["model"] for r in calls] == [CLAUDE, CODEX] and all(r["status"] == 200 for r in calls)
    native("claude", "reopen")
    native("codex", "reopen")
    claude = load(root / "reopened-claude.json")
    codex = load(root / "reopened-codex.json")
    assert claude["configured"] == ["claude-sonnet-5-5", "claude-opus-5-5", CLAUDE]
    assert CODEX in codex["modelIds"] and CLAUDE not in codex["modelIds"]
    assert load(profile)["locale"] == "zh-CN"
    save(root / "acceptance.json", dict(environment="Windows loopback", requests=calls, claude=claude, codex=codex))
    print("PASS: 2 single-model calls, fresh-process catalog reads, managed defaults, explicit model preserved.")


if __name__ == "__main__":
    main()
