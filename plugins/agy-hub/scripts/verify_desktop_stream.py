"""Two independent SDK clients, one isolated native Hub, no model credentials."""
from contextlib import ExitStack
from pathlib import Path
import sys
import tempfile
import time

from verify_hub import Peer


def main(binary):
    with tempfile.TemporaryDirectory(prefix="agy-watch-") as tmp, ExitStack() as stack:
        root = Path(tmp).resolve()
        env = {key: str(root) for key in (
            "HOME", "TMPDIR", "XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"
        )}

        def start(name):
            data = root / name
            data.mkdir()
            peer = Peer(binary, data, root / (name + ".log"), env)
            stack.callback(peer.close)
            return peer

        writer = start("writer")
        workspace = root / "workspace"
        workspace.mkdir()
        conversation = writer.call("conversation.create", {
            "route": writer.route, "title": "External QA", "permissionLevel": "default",
            "workspaceRoot": str(workspace),
        })["conversation"]
        viewer = start("viewer")
        assert len(list(root.rglob("hub_*.json"))) == 1
        ref = {**viewer.route, "nativeResourceId": conversation["resource"]["nativeResourceId"]}
        viewer.call("conversation.acquireInteraction", {"conversation": ref})
        viewer.call("conversation.get", {"conversation": ref})
        marker = "CodePet-external-observation"
        begin = time.monotonic()
        writer.start(ref, "external-1", marker)
        while time.monotonic() - begin < 10:
            event = viewer.next(timeout=10)
            if event.get("method") != "event.conversationItemUpserted":
                continue
            item = event["params"]["item"]
            if item.get("role") == "user" and item["conversation"] == conversation["resource"]:
                assert item["contents"][0]["text"] == marker
                print(f"External input pushed in {time.monotonic() - begin:.3f}s without refresh")
                return
        raise RuntimeError("No external message received")


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve())
