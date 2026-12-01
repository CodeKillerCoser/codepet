#!/usr/bin/env python3
"""Verify native project and conversation ownership using a disposable Hub home."""

import argparse
import os
from pathlib import Path
import shutil
import tempfile

from verify_hub import Peer


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    agy = shutil.which("agy") or str(Path.home() / ".local/bin/agy")
    with tempfile.TemporaryDirectory(prefix="codepet-hub-project-") as tmp:
        root = Path(tmp).resolve()
        data = root / "provider"
        data.mkdir()
        env = {
            "HOME": str(root),
            "TMPDIR": str(root),
            "XDG_CONFIG_HOME": str(root),
            "XDG_DATA_HOME": str(root),
            "PATH": str(Path(agy).parent) + os.pathsep + os.environ["PATH"],
        }
        peer = Peer(args.binary.resolve(), data, root / "log", env)
        try:
            request = {
                "route": peer.route,
                "idempotencyKey": "qa-project",
                "name": "Local QA",
                "roots": [{"path": str(root / "workspace")}],
                "metadata": {},
            }
            project = peer.call("project.create", request)["project"]
            project_id = project["resource"]["nativeResourceId"]
            ref = {**peer.route, "nativeResourceId": project_id}
            assert (
                peer.call("project.create", request)["project"]["resource"]
                == project["resource"]
            )
            assert (
                peer.call("project.get", {"project": ref})["project"]["roots"]
                == request["roots"]
            )
            rows = peer.call("project.list", {"route": peer.route})["projects"]
            assert sum(row["resource"] == project["resource"] for row in rows) == 1
            conv = peer.call(
                "conversation.create",
                {
                    "route": peer.route,
                    "project": ref,
                    "permissionLevel": "default",
                    "title": "Project QA",
                },
            )["conversation"]
            assert conv["project"] == project["resource"]
            assert conv["workspaceRoot"] == request["roots"][0]["path"]
            conv_ref = {
                **peer.route,
                "nativeResourceId": conv["resource"]["nativeResourceId"],
            }
            assert (
                peer.call("conversation.get", {"conversation": conv_ref})[
                    "conversation"
                ]["project"]
                == project["resource"]
            )
            mobile_path = (
                root / ".codepet/remote_workspace/agy-hub/task/new-mobile-chat"
            )
            peer.call(
                "conversation.create",
                {
                    "route": peer.route,
                    "workspaceRoot": str(mobile_path),
                    "permissionLevel": "default",
                    "title": "Mobile projectless QA",
                },
            )
            assert mobile_path.is_dir()
            print(
                "Native project creation, idempotent retry, listing, roots and conversation membership verified."
            )
        finally:
            peer.close()


if __name__ == "__main__":
    main()
