#!/usr/bin/env python3
"""Developer evaluation runner; the macOS application does not depend on Python."""
import argparse
import base64
import hashlib
import json
import os
from pathlib import Path
import signal
import subprocess
import threading
import time


def run_turn(process, output, thread, prompt, schema):
    def send(message):
        process.stdin.write(json.dumps(message) + "\n")
        process.stdin.flush()

    reply = None
    send({"id": 1, "method": "initialize", "params": {"clientInfo": {"name": "keeps_evaluation", "version": "1"}}})
    for line in process.stdout:
        output.write(line)
        message = json.loads(line)
        method = message.get("method")
        if method and "id" in message:
            send({"id": message["id"], "error": {"code": -32601, "message": "Unsupported: " + method}})
        elif "error" in message:
            raise RuntimeError(f"codex-app-server rejected a request: {message['error']}")
        elif message.get("id") == 1:
            send({"method": "initialized"})
            send({"id": 2, "method": "thread/start", "params": thread})
        elif message.get("id") == 2:
            send({"id": 3, "method": "turn/start", "params": {
                "threadId": message["result"]["thread"]["id"], "outputSchema": schema, "input": [{"type": "text", "text": prompt}]}})
        elif method == "item/completed" and message["params"]["item"]["type"] == "agentMessage":
            reply = message["params"]["item"]["text"]
        elif method == "turn/completed":
            turn = message["params"]["turn"]
            if turn["status"] != "completed" or reply is None:
                raise RuntimeError(f"Turn did not complete: {turn['status']} {turn.get('error')}")
            return reply
    raise RuntimeError("codex-app-server exited or timed out before the turn completed; see stderr.log")


def main():
    parser = argparse.ArgumentParser()
    for name in ("app-server", "helper", "darktable", "source", "job"):
        parser.add_argument("--" + name, type=Path, required=True)
    parser.add_argument("--codex-home", type=Path, required=True)
    parser.add_argument("--account-email", required=True)
    parser.add_argument("--model", default="gpt-6.3-astra")
    parser.add_argument("--timeout", type=int, default=600)
    args = parser.parse_args()
    dedicated_home = args.codex_home.resolve()
    if dedicated_home == (Path.home() / ".codex").resolve():
        raise RuntimeError("Keeps requires a dedicated Codex home, not the default developer account")
    auth = json.loads((dedicated_home / "auth.json").read_text())
    if auth.get("OPENAI_API_KEY"):
        raise RuntimeError("Keeps requires ChatGPT account login")
    token = auth.get("tokens", {}).get("id_token", "")
    try:
        payload = token.split(".")[1]
        claims = json.loads(base64.urlsafe_b64decode(payload + "=" * (-len(payload) % 4)))
        email = claims.get("email", "")
    except (ValueError, IndexError):
        raise RuntimeError("Cannot identify the dedicated login account") from None
    if not email or email.casefold() != args.account_email.strip().casefold():
        raise RuntimeError("Dedicated login account does not match the requested email")
    environment = {k: v for k, v in os.environ.items()
                   if k in ("HOME", "USER", "LOGNAME", "TMPDIR", "LANG", "LC_ALL", "SSL_CERT_FILE", "CODEX_CA_CERTIFICATE")}
    environment.update(CODEX_HOME=str(dedicated_home), PATH="/usr/bin:/bin:/usr/sbin:/sbin")
    root = args.job.resolve()
    root.mkdir(parents=True, exist_ok=False)
    schema = {"type": "object", "properties": {
        "status": {"type": "string", "enum": ["ready"]},
        "candidateID": {"type": "string", "minLength": 1}, "reason": {"type": "string", "minLength": 1}},
        "required": ["status", "candidateID", "reason"], "additionalProperties": False}
    skill = Path(__file__).resolve().parents[1] / "Skills/keeps-color/SKILL.md"
    prompt = skill.read_text() + "\nComplete this photo independently using only Keeps tools. Return the specified ready result; the human decides whether to adopt it."
    features = dict.fromkeys(("shell_tool", "unified_exec", "apps", "hooks", "plugins", "remote_plugin", "skill_search"), False)
    features["skip_host_skill_discovery"] = True
    thread = {"model": args.model, "cwd": str(root), "ephemeral": True, "sandbox": "read-only", "approvalPolicy": "never",
              "config": {"model_reasoning_effort": "low", "web_search": "disabled", "project_doc_max_bytes": 0, "features": features,
                         "mcp_servers": {"keeps_color": {
                             "required": True, "default_tools_approval_mode": "auto", "command": str(args.helper.resolve()),
                             "args": ["--darktable", str(args.darktable.resolve()), "--source", str(args.source.resolve()), "--job", str(root / "render")],
                             "startup_timeout_sec": 180, "tool_timeout_sec": 240}}}}
    command = [str(args.app_server.resolve())]
    for setting in ('cli_auth_credentials_store="file"', 'forced_login_method="chatgpt"'):
        command += ["-c", setting]
    started = time.monotonic()
    version = subprocess.check_output([str(args.app_server.resolve()), "--version"], text=True, env=environment).strip()
    metadata = {"model": args.model, "codexVersion": version,
                "skillSHA256": hashlib.sha256(skill.read_bytes()).hexdigest(), "engineVersion": "5.6.2"}
    with (root / "events.jsonl").open("w") as output, (root / "stderr.log").open("w") as errors:
        process = subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=errors, text=True, start_new_session=True, env=environment)
        timer = threading.Timer(args.timeout, os.killpg, (process.pid, signal.SIGKILL))
        timer.start()
        try:
            reply = run_turn(process, output, thread, prompt, schema)
            process.stdin.close()
            process.wait()
        finally:
            timer.cancel()
            if process.poll() is None:
                os.killpg(process.pid, signal.SIGKILL)
                process.wait()
    (root / "result.json").write_text(reply)
    metadata.update(elapsedSeconds=time.monotonic()-started, exitCode=process.returncode)
    (root / "run.json").write_text(json.dumps(metadata, indent=2))
    if process.returncode:
        raise RuntimeError(f"codex-app-server exited {process.returncode}; see {root / 'stderr.log'}")
    result = json.loads((root / "result.json").read_text())
    candidates = json.loads((root / "render/candidates.json").read_text())["candidates"]
    if result["candidateID"] not in {candidate["id"] for candidate in candidates}:
        raise RuntimeError("Model returned an unknown candidate; refusing to treat run as successful")
    preview = root / "render" / (result["candidateID"] + "-preview.jpg")
    if result["status"] != "ready" or not preview.is_file():
        raise RuntimeError("Adjusted preview is not ready for human selection")
    print(json.dumps({**metadata, **result}, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
