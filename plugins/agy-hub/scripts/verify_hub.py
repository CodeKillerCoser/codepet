#!/usr/bin/env python3
"""Opt-in real agy validation through the compiled Provider's public SDK only."""

import argparse
import json
import os
from pathlib import Path
import queue
import subprocess
import tempfile
import threading
import time


class Peer:
    def __init__(self, binary, data, log, env=None):
        self.events = []
        self.messages = queue.Queue()
        self.number = 0
        self.log = open(log, "w")
        self.proc = subprocess.Popen(
            [str(binary)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=self.log,
            text=True,
            env={
                **os.environ,
                **(env or {}),
                "CODEPET_PROVIDER_TRANSPORT": "stdio-jsonrpc-v1",
            },
        )

        def read():
            for line in self.proc.stdout:
                self.messages.put(json.loads(line))
            self.messages.put(None)

        threading.Thread(target=read, daemon=True).start()
        self.route = {
            "deviceId": "agy-live-validation",
            "providerPluginId": "dev.codepet.agy.hub",
            "providerInstanceId": "agy-live",
        }
        self.call(
            "provider.initialize",
            {
                "hostClientId": "agy-live",
                "hostDeviceId": self.route["deviceId"],
                "hostVersion": "independent-live-test",
                "protocol": {"version": 4, "minVersion": 4},
                "directories": {
                    "data": str(data),
                    "logs": str(data),
                    "databasePath": str(data / "provider.db"),
                },
            },
        )
        self.call(
            "instance.create",
            {
                "route": self.route,
                "instanceKind": "agy-hub",
                "displayName": "agy live",
                "settings": {},
            },
        )
        instance = self.call("instance.start", {"route": self.route})["instance"]
        self.cap = instance["capabilities"]
        self.native_version = instance["harness"]["version"]

    def next(self, timeout=90):
        msg = self.messages.get(timeout=timeout)
        if msg is None:
            raise RuntimeError("Provider exited; see stderr log")
        if "method" in msg:
            self.events.append(msg)
        return msg

    def call(self, method, params):
        self.number += 1
        identity = str(self.number)
        self.proc.stdin.write(
            json.dumps(
                {"jsonrpc": "2.0", "id": identity, "method": method, "params": params}
            )
            + "\n"
        )
        self.proc.stdin.flush()
        while True:
            msg = self.next()
            if msg.get("id") == identity:
                if "error" in msg:
                    raise RuntimeError(f"{method}: {msg['error']}")
                return msg["result"]

    def create(self, workspace, title, preset="AGENT_PERMISSION_PRESET_REQUEST_REVIEW"):
        models = self.cap["turnSend"]["modelCatalog"]["models"]
        model = next(
            (m["id"] for m in models if m["id"] == "gemini-3.8-flash-medium"),
            self.cap["turnSend"]["modelCatalog"]["defaultSelection"]["modelId"],
        )
        conv = self.call(
            "conversation.create",
            {
                "route": self.route,
                "permissionLevel": preset,
                "workspaceRoot": str(workspace),
                "model": model,
                "title": title,
            },
        )["conversation"]
        return {**self.route, "nativeResourceId": conv["resource"]["nativeResourceId"]}

    def start(self, conv, identity, text):
        return self.call(
            "turn.start",
            {
                "conversation": conv,
                "clientRequestId": identity,
                "capabilityRevision": self.cap["revision"],
                "input": {"kind": "text", "text": text},
                "selection": {},
            },
        )

    def wait_turns(self, turns):
        pending = set(turns)
        deadline = time.monotonic() + 150
        seen = 0
        while pending:
            while seen < len(self.events):
                event = self.events[seen]
                seen += 1
                if event["method"] == "event.approvalRequested":
                    a = event["params"]["approval"]
                    if a["turn"]["nativeResourceId"] not in pending:
                        continue
                    # Validation prompts require no tools. Deny any unexpected action.
                    self.call(
                        "approval.resolve",
                        {
                            "approval": {
                                **self.route,
                                "nativeResourceId": a["resource"]["nativeResourceId"],
                            },
                            "decision": "deny",
                        },
                    )
                if event["method"] == "event.turnUpserted":
                    t = event["params"]["turn"]
                    if t["resource"]["nativeResourceId"] not in pending:
                        continue
                    if t["status"] in ("completed", "failed", "interrupted"):
                        if t["status"] != "completed":
                            raise RuntimeError(f"Native turn did not complete: {t}")
                        pending.discard(t["resource"]["nativeResourceId"])
            if pending:
                if time.monotonic() > deadline:
                    raise TimeoutError(f"turn completion timeout: {pending}")
                try:
                    self.next(timeout=min(30, max(0.1, deadline - time.monotonic())))
                except queue.Empty:
                    pass

    def close(self):
        if self.log.closed:
            return
        try:
            self.call("provider.shutdown", {})
            if self.proc.wait(timeout=8) != 0:
                raise RuntimeError("Provider exited with an error")
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()
            self.log.close()


def main():
    parser = argparse.ArgumentParser(
        description="Validate the independent Hub plugin through SDK JSON-RPC."
    )
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="codepet-hub-qa-") as tmp:
        root = Path(tmp)
        data = root / "provider"
        data.mkdir()
        peer = Peer(args.binary.resolve(), data, root / "plugin.log")
        try:
            print(
                "Hub",
                peer.native_version,
                "permissions",
                [
                    o["displayName"]
                    for o in peer.cap["turnSend"]
                    .get("accessMode", {})
                    .get("options", [])
                ],
                flush=True,
            )
            projs = peer.call("project.list", {"route": peer.route})["projects"]
            recent = peer.call(
                "conversation.list",
                {"route": peer.route, "projectFilter": {"kind": "all"}},
            )["conversations"]
            print("projects", len(projs), "recent first page", len(recent), flush=True)
            first = peer.create(root, "Code Pet Hub validation")
            second = peer.create(
                root, "Code Pet Hub parallel session", "AGENT_PERMISSION_PRESET_TURBO"
            )
            turns = [
                peer.start(
                    first,
                    "first",
                    "Remember HUB_TEST_472. Reply with exactly HUB_TEST_472. No tools.",
                ),
                peer.start(
                    second, "parallel", "Reply with exactly HUB_SECOND_819. No tools."
                ),
            ]
            children = subprocess.check_output(
                ["pgrep", "-P", str(peer.proc.pid)], text=True
            ).split()
            assert len(children) == 1, children
            cmd = subprocess.check_output(
                ["ps", "-o", "command=", "-p", children[0]], text=True
            )
            assert "--hub " in cmd and " acp " not in cmd
            peer.wait_turns([v["turn"]["resource"]["nativeResourceId"] for v in turns])
            more = peer.start(
                first,
                "follow",
                "What token did I ask you to remember? Reply with only that token. No tools.",
            )
            peer.wait_turns([more["turn"]["resource"]["nativeResourceId"]])
            for cid, text, count in [
                (first, "HUB_TEST_472", 2),
                (second, "HUB_SECOND_819", 1),
            ]:
                history = peer.call("conversation.get", {"conversation": cid})
                replies = [
                    str(c.get("text", ""))
                    for item in history["items"]
                    if item.get("role") == "assistant"
                    for c in item.get("contents", [])
                ]
                assert sum(text in v for v in replies) >= count, (len(replies), count)
            print(
                "Two concurrent conversations and follow-up history verified.",
                flush=True,
            )
            # Reopen through a fresh SDK/Harness generation and check native permission readback.
            peer.close()
            peer = Peer(args.binary.resolve(), data, root / "restart.log")
            selection = peer.call(
                "conversation.acquireInteraction", {"conversation": first}
            )["selection"]
            assert (
                selection["accessModeId"] == "AGENT_PERMISSION_PRESET_REQUEST_REVIEW"
            ), selection
            turbo = peer.call(
                "conversation.acquireInteraction", {"conversation": second}
            )["selection"]
            assert turbo["accessModeId"] == "AGENT_PERMISSION_PRESET_TURBO", turbo
            history = peer.call("conversation.get", {"conversation": first})
            assert any(
                "HUB_TEST_472" in str(i.get("contents")) for i in history["items"]
            )
            print(
                "Process restart, saved conversation and explicit permission readback verified.",
                flush=True,
            )
            active = peer.start(
                first,
                "steer-test",
                "Think through several alternative proofs of irrationality. No tools.",
            )
            turn = {
                **peer.route,
                "nativeResourceId": active["turn"]["resource"]["nativeResourceId"],
            }
            request = {
                "turn": turn,
                "conversation": first,
                "clientMessageId": "qa-steer",
                "message": "Reply with exactly HUB_STEER_OK. No tools.",
            }
            peer.call("turn.steer", request)
            peer.call("turn.steer", request)
            peer.wait_turns([turn["nativeResourceId"]])
            items = peer.call("conversation.get", {"conversation": first})["items"]
            assert (
                sum(
                    i.get("role") == "user" and "HUB_STEER_OK" in str(i["contents"])
                    for i in items
                )
                == 1
            )
            print("Steering and duplicate request verified.", flush=True)
            task = peer.start(
                second,
                "cancel-test",
                "List and explain 120 sorting algorithms. No tools.",
            )
            target = {
                **peer.route,
                "nativeResourceId": task["turn"]["resource"]["nativeResourceId"],
            }
            result = peer.call(
                "turn.interrupt", {"conversation": second, "turn": target}
            )
            assert result["turn"]["status"] == "interrupted", result
            print("Native cancellation verified.", flush=True)
        finally:
            peer.close()


if __name__ == "__main__":
    main()
