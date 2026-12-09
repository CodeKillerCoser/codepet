"""Compare project discovery and known-ID reads on the same running native Hub."""
import argparse
import http.client
import json
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


def measure(hub, timeout, method, payload):
    headers = {
        "Content-Type": "application/json",
        "Connect-Protocol-Version": "1",
        "X-Codeium-Csrf-Token": hub["csrfToken"],
    }
    connection = http.client.HTTPConnection("127.0.0.1", hub["httpPort"], timeout=timeout)
    start = time.monotonic()
    try:
        path = "/exa.language_server_pb.LanguageServerService/" + method
        connection.request("POST", path, json.dumps(payload).encode(), headers)
        response = connection.getresponse()
        result = f"HTTP {response.status}"
        if response.status == 200:
            message = json.load(response)
            counts = {k: len(v) for k, v in message.items() if isinstance(v, list)}
            result += f" {counts}"
    except (OSError, http.client.HTTPException, ValueError) as error:
        result = type(error).__name__
    finally:
        connection.close()
    return f"{method} {time.monotonic() - start:.3f}s {result}"


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("discovery", type=Path, help="active Hub discovery JSON file")
    parser.add_argument("--timeout", type=float, default=4, help="socket timeout in seconds")
    args = parser.parse_args()
    discovery = args.discovery.expanduser().resolve()
    hub = json.loads(discovery.read_text())
    projects = discovery.parents[2] / "config" / "projects"
    ids = sorted(path.stem for path in projects.glob("*.json"))
    with ThreadPoolExecutor(2) as pool:
        listed = pool.submit(measure, hub, args.timeout, "ListProjects", {"backend": "BACKEND_TYPE_LOCAL"})
        known = pool.submit(measure, hub, args.timeout, "ReadProjects", {"ids": ids})
        print(listed.result())
        print(known.result())
