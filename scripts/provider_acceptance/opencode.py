"""Build the actual OpenCode Provider and run Remote against a loopback model."""
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
from threading import Thread
import time

from run import HERE, ROOT, output


class MarkerModel(BaseHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        last_user = next((m for m in reversed(request["messages"]) if m["role"] == "user"), {})
        markers = re.findall(r"QA-[a-f0-9]{16}-\d+", json.dumps(last_user))
        prompt = json.dumps(last_user)
        if "CodePet-QA-error " in prompt:
            self.send_response(402)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"error":{"message":"QA quota exhausted","type":"insufficient_quota","code":"insufficient_quota"}}')
            return
        if "CodePet-QA-interrupt " in prompt:
            time.sleep(10)
        reply = {"role": "assistant", "content": markers[-1] if markers else "Provider QA"}
        marker = reply["content"]
        phases = []
        long_task = re.search(r"CodePet-QA-long (\d+) ", prompt)
        if long_task and request.get("stream"):
            seconds = int(long_task[1])
            phases = [(0, f"START-{marker} "), (seconds / 2, f"MID-{marker} "),
                      (seconds / 4, f"RESUMED-{marker} "), (seconds / 4, f"END-{marker}")]
        elif "CodePet-QA-guide " in prompt:
            reply["content"] = f"ACK-{marker}"
        elif "CodePet-QA-steer " in prompt and request.get("stream"):
            phases = [(0, f"OPEN-{marker} "), (18, f"BASE-{marker}")]
        finish_reason = "stop"
        decision = re.search(r"CodePet-QA-(approve|deny) ", prompt)
        if decision and request["messages"][-1]["role"] == "user":
            target = "qa-approved.txt" if decision[1] == "approve" else "qa-denied.txt"
            names = {tool.get("function", {}).get("name") for tool in request.get("tools", [])}
            tool = "shell" if "shell" in names else "bash"
            args = json.dumps({"command": f"echo ok > {target}", "description": "QA workspace marker"})
            reply = {"role": "assistant", "tool_calls": [{"index": 0, "id": "call_" + decision[1],
                     "type": "function", "function": {"name": tool, "arguments": args}}]}
            finish_reason = "tool_calls"
        base = {"id": "chatcmpl-qa", "created": int(time.time()), "model": "qa"}
        self.send_response(200)
        if request.get("stream"):
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            chunks = [(delay, {"content": content}, None) for delay, content in phases]
            if not chunks:
                chunks.append((0, reply, None))
            for delay, delta, finish in [*chunks, (0, {}, finish_reason)]:
                if delay:
                    time.sleep(delay)
                frame = {**base, "object": "chat.completion.chunk",
                         "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}
                self.wfile.write(("data: " + json.dumps(frame) + "\n\n").encode())
                self.wfile.flush()
            self.wfile.write(b"data: [DONE]\n\n")
        else:
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            frame = {**base, "object": "chat.completion",
                     "choices": [{"index": 0, "message": reply, "finish_reason": finish_reason}],
                     "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}}
            self.wfile.write(json.dumps(frame).encode())

    def log_message(self, *args):
        pass


def build_package(package):
    name = "codepet-provider-opencode"
    cargo_args = ["--manifest-path", str(ROOT / "crates/Cargo.toml")]
    subprocess.run(["cargo", "build", "--locked", *cargo_args, "-p", name, "--bin", name], check=True)
    target = json.loads(output("cargo", "metadata", "--format-version", "1", "--no-deps", *cargo_args))
    package.mkdir()
    shutil.copy2(ROOT / "crates/providers" / name / "codepet-provider.json", package)
    shutil.copy2(Path(target["target_directory"]) / "debug" / name, package)
    return package


def main():
    runtime = shutil.which("opencode")
    if not runtime:
        raise SystemExit("Install the OpenCode CLI on this QA runner")
    parser = argparse.ArgumentParser(add_help=False, allow_abbrev=False)
    parser.add_argument("--package", type=Path)
    parser.add_argument("--long-task-seconds", type=int, default=120)
    options, runner_args = parser.parse_known_args()
    if options.long_task_seconds < 60:
        parser.error("OpenCode requires at least 60 seconds per long task")
    with tempfile.TemporaryDirectory(prefix="opencode-acceptance-") as tmp:
        root = Path(tmp)
        package = options.package or build_package(root / "package")
        home = root / "home"
        config = home / ".config/opencode"
        config.mkdir(parents=True)
        with ThreadingHTTPServer(("127.0.0.1", 0), MarkerModel) as server:
            Thread(target=server.serve_forever, daemon=True).start()
            (config / "opencode.json").write_text(json.dumps({
                "model": "codepet-qa/qa", "small_model": "codepet-qa/qa",
                "enabled_providers": ["codepet-qa"], "permission": {"bash": "ask"},
                "provider": {"codepet-qa": {"npm": "@ai-sdk/openai-compatible", "name": "Local QA",
                    "options": {"baseURL": f"http://127.0.0.1:{server.server_port}/v1", "apiKey": "fixture"},
                    "models": {"qa": {"name": "QA", "tool_call": True, "limit": {"context": 8192, "output": 256}}}}}
            }))
            try:
                return subprocess.call([sys.executable, str(HERE / "run.py"), "--long-task-seconds", str(options.long_task_seconds),
                                        "--require-method", "turn.steer", "--require-method", "conversation.recent",
                                        "--require-stream", "--exercise-controls", *runner_args,
                                        "--package", str(package), "--fixture-home", str(home), "--runtime", runtime])
            finally:
                server.shutdown()


if __name__ == "__main__":
    sys.exit(main())
