"""Accept a staged Agent Provider through the Android Remote conversation UI."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid

from emulator import boot_avd

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
PROBE = "com.codepet.remote.rtcprobe"
REQUIRED = {"pair", "discover", "create", "send", "reconnect-history", "continue"}


def output(*command, cwd=None):
    return subprocess.check_output(command, cwd=cwd, text=True, timeout=60).strip()


def select_device(listing, requested):
    devices = [name for name, state in re.findall(r"^(emulator-\d+)\s+(\w+)", listing, re.M)
               if state == "device"]
    if requested in devices:
        return requested
    if requested is None and len(devices) == 1:
        return devices[0]
    raise ValueError(f"Select one booted Android emulator using --device. Available: {devices}")


def select_instance(manifest, requested):
    if requested:
        return requested  # Some IDs are allocated by the Host at registration.
    instances = [i.get("instanceId") for i in manifest.get("instances", []) if i.get("enabled", True)]
    if len(instances) == 1 and instances[0]:
        return instances[0]
    raise ValueError("Pass the target Gateway instance ID with --instance")


def interrupt_statuses(log):
    statuses = []
    for line in log:
        if not line.startswith("{") or '"gateway.rpc.completed"' not in line:
            continue
        event = json.loads(line)
        rpc = event.get("attributes", {})
        if event.get("name") == "gateway.rpc.completed" and rpc.get("rpc.method") == "turn.interrupt":
            statuses.append(rpc.get("status"))
    return statuses


def verify_stability(result, methods, long_seconds):
    required = set()
    for kind, enabled in (("steer", "turn.steer" in methods), ("long", long_seconds > 0)):
        if not enabled:
            continue
        conversations = set()
        for round_number in (1, 2):
            name = f"{kind}-{round_number}"
            required.add(name)
            entry = result.get("stability", {}).get(name, {})
            times = entry.get("elapsedMs", {})
            turn = entry.get("turnId")
            steps = ["first", *(["queued", "guide-received", "queue-drained"] if kind == "steer" else
                                ["mid", "reconnected", "resumed-visible"]), "last", "completed", "visible", "restored", "history"]
            values = [times.get(step) for step in steps]
            if (not turn or entry.get("observedTurns") != {turn: "completed"}
                    or any(type(value) is not int or value < 0 for value in values) or values != sorted(values)):
                raise ValueError(f"{name}: incomplete or unordered stability evidence")
            if kind == "steer" and entry.get("deliveredGuides") != round_number:
                raise ValueError(f"{name}: missing same-turn guide delivery")
            if kind == "long":
                arrivals = [entry.get("arrivalMs", {}).get(step) for step in ("first", "mid", "last")]
                if (entry.get("lastAfterReconnect") is not True
                        or any(type(value) is not int or value < 0 for value in arrivals)
                        or not arrivals[0] < arrivals[1] < arrivals[2]
                        or arrivals[2] - arrivals[0] < long_seconds * 1000 - 2000):
                    raise ValueError(f"{name}: missing timed live output across reconnect")
            conversations.add(entry.get("conversationId"))
        if None in conversations or len(conversations) != 2:
            raise ValueError(f"{kind}: expected two independent conversations")
    return required


def verify(result, config):
    if result.get("runId") != config["runId"] or result.get("instance") != config["instance"]:
        raise ValueError("Device result belongs to another run or instance")
    if result.get("passed") is not True or result.get("failures") != [] or result.get("stage") != "complete":
        raise ValueError(f"Device assertion failed at {result.get('stage')}. See device.json")
    checks = result.get("checks", {})
    methods = set(result["methods"])
    if not set(config["requiredMethods"]) <= methods:
        raise ValueError("Candidate is missing a required capability")
    if config["requireStream"] and any(result.get(f"streamedTurn{i}") is not True for i in (1, 2)):
        raise ValueError("Missing output delta for a completed turn")
    required = REQUIRED | ({"approve", "deny", "interrupt", "error", "recover"} if config["exerciseControls"] else set())
    required.update(verify_stability(result, methods, config.get("longTaskSeconds", 0)))
    for name in required:
        if checks.get(name) != "passed":
            raise ValueError(f"Missing successful device assertion: {name}")
    for name, method in (("project-list", "project.list"), ("recent", "conversation.recent"), ("project", "project.create")):
        expected = "passed" if method in methods else "unsupported"
        if checks.get(name) != expected:
            raise ValueError(f"{name}: expected {expected} for advertised capabilities")


def stage_candidate(source, root):
    candidate = root / "candidate"
    archive = root / "provider.tar.gz"
    if source.is_dir():
        shutil.copytree(source, candidate, symlinks=True)
        with tarfile.open(archive, "w:gz") as package:
            package.add(candidate, arcname="provider")
        return candidate / "codepet-provider.json", archive

    shutil.copyfile(source, archive)
    with tarfile.open(archive, "r:gz") as package:
        for member in package:
            if not (member.isfile() or member.isdir()):
                raise ValueError("Provider archive must contain regular files and directories")
        package.extractall(candidate, filter="data")
    manifests = [*candidate.glob("codepet-provider.json"), *candidate.glob("*/codepet-provider.json")]
    if len(manifests) != 1:
        raise ValueError("Expected a single packaged manifest at the root or one directory below it")
    return manifests[0], archive


def build(command, cwd, log, env=None):
    with log.open("a") as stream:
        status = subprocess.run(command, cwd=cwd, env=env, stdout=stream,
                                stderr=subprocess.STDOUT, timeout=1800)
    if status.returncode:
        raise RuntimeError(f"{command[0]} exited {status.returncode}. See {log}")


def build_probe(remote, revision, checkout, abi, log, offline):
    build(["git", "clone", "--local", "--no-checkout", str(remote), str(checkout)], ROOT, log)
    build(["git", "checkout", "--detach", revision], checkout, log)
    target = Path("integration_test/provider_acceptance_test.dart")
    shutil.copyfile(HERE / "provider_ui_test.dart", checkout / target)
    shutil.copyfile(HERE / "provider_stability.dart", checkout / target.parent / "provider_stability.dart")
    build(["flutter", "pub", "get", "--enforce-lockfile"] + (["--offline"] if offline else []), checkout, log)
    platform = {"arm64-v8a": "android-arm64", "x86_64": "android-x64"}[abi]
    build(["flutter", "build", "apk", "--no-pub", "--debug", "--target-platform", platform,
           "-t", str(target), "--dart-define=INTEGRATION_TEST_SHOULD_REPORT_RESULTS_TO_NATIVE=false"],
          checkout, log, {**os.environ, "CODEPET_RTC_PROBE": "true"})
    folder = checkout / "build/app/outputs/apk/debug"
    meta = json.loads((folder / "output-metadata.json").read_text())
    if meta["applicationId"] != PROBE:
        raise ValueError("Remote checkout did not build the separate QA application ID")
    return folder / meta["elements"][0]["outputFile"]


def start_host(root, manifest, stack, log, runtime, fixture_home):
    args = ["--manifest-path", "crates/Cargo.toml"]
    build(["cargo", "build", "--locked", *args, "-p", "codepet-host", "--example", "provider_acceptance"],
          ROOT, log)
    metadata = json.loads(output("cargo", "metadata", "--no-deps", "--format-version", "1", *args, cwd=ROOT))
    executable = Path(metadata["target_directory"]) / "debug/examples/provider_acceptance"
    home = root / "home"
    if fixture_home:
        shutil.copytree(fixture_home, home)
    else:
        home.mkdir()
    env = {"PATH": os.environ["PATH"], "HOME": str(home), "LANG": "en_US.UTF-8",
           "XDG_CONFIG_HOME": str(home / ".config"), "XDG_DATA_HOME": str(home / ".local/share")}
    env.update(XDG_CACHE_HOME=str(home / ".cache"), XDG_STATE_HOME=str(home / ".local/state"))
    stream = stack.enter_context(log.open("a"))
    host = subprocess.Popen([executable, root, manifest] + ([runtime.resolve()] if runtime else []), cwd=root, env=env, stdout=stream, stderr=stream)

    def stop():
        (root / "stop").touch()
        try:
            host.wait(timeout=15)
        except subprocess.TimeoutExpired:
            host.kill()
            host.wait()
        if host.returncode:
            raise RuntimeError(f"QA Host exited {host.returncode}. See {log}")
    stack.callback(stop)
    end = time.monotonic() + 100
    while not (root / "ready.json").exists():
        if host.poll() is not None or time.monotonic() > end:
            raise RuntimeError(f"Provider import/start failed. See {log}")
        time.sleep(.2)
    return json.loads((root / "ready.json").read_text())


def exercise(adb, apk, config, out, stack, report):
    def call(*args, **kwargs):
        return subprocess.run([*adb, *args], capture_output=True, timeout=60, **kwargs)

    def checked(*args, **kwargs):
        result = call(*args, **kwargs)
        if result.returncode:
            raise RuntimeError(f"adb {args[0]} failed: {(result.stderr or result.stdout).decode(errors='replace')}")
        return result.stdout

    lock = "/data/local/tmp/codepet-provider-acceptance.lock"
    checked("shell", "mkdir", lock)
    stack.callback(checked, "shell", "rmdir", lock)
    if f"package:{PROBE}" in checked("shell", "pm", "list", "packages", PROBE).decode().splitlines():
        raise RuntimeError(f"Emulator already has {PROBE}. Select a free QA emulator.")
    checked("install", "-t", apk)
    stack.callback(checked, "uninstall", PROBE)
    port = f"tcp:{config['port']}"
    checked("reverse", "--no-rebind", port, port)
    stack.callback(checked, "reverse", "--remove", port)
    checked("shell", "run-as", PROBE, "mkdir", "-p", "files")
    checked("shell", "-T", "run-as", PROBE, "tee", "files/provider-qa.json", input=json.dumps(config).encode())
    checked("shell", "am", "start", "-W", "-n", PROBE + "/com.codepet.remote.MainActivity")
    pid = checked("shell", "pidof", PROBE).decode().strip()
    end = time.monotonic() + 950 + 2 * config["longTaskSeconds"]
    try:
        while time.monotonic() < end:
            result = call("shell", "-T", "run-as", PROBE, "cat", "app_flutter/result.json")
            if result.returncode == 0:
                data = json.loads(result.stdout)
                (out / "device.json").write_text(json.dumps(data, indent=2, ensure_ascii=False))
                if config["exerciseControls"]:
                    workspace = Path(config["workspace"])
                    report["workspaceChecks"] = {}
                    with (out / "host.log").open() as host_log:
                        report["interruptRpc"] = interrupt_statuses(host_log)
                    for case, name, expected in (("approve", "qa-approved.txt", True), ("deny", "qa-denied.txt", False)):
                        if data.get("checks", {}).get(case) == "passed":
                            matched = (workspace / name).exists() == expected
                            report["workspaceChecks"][case] = "passed" if matched else "failed"
                report["stability"] = data.get("stability", {})
                failed = [f"failed-{name}" for name, state in data.get("checks", {}).items() if state == "failed"]
                for name in ["home", "conversation", *failed]:
                    shot = call("shell", "-T", "run-as", PROBE, "cat", f"app_flutter/{name}.png")
                    if shot.returncode == 0 and shot.stdout.startswith(b"\x89PNG\r\n\x1a\n"):
                        (out / f"{name}.png").write_bytes(shot.stdout)
                verify(data, config)
                if config["exerciseControls"] and report["interruptRpc"] != ["ok"]:
                    raise ValueError("Expected one successful Gateway turn.interrupt response")
                if "failed" in report.get("workspaceChecks", {}).values():
                    raise ValueError("Approval/denial did not produce the expected workspace state")
                return data
            if not call("shell", "pidof", PROBE).stdout.strip():
                raise RuntimeError("Probe exited before writing results")
            time.sleep(1)
        raise TimeoutError("No current device result before deadline")
    finally:
        logs = call("logcat", "-d", "--pid", pid, "-s", "flutter", "AndroidRuntime").stdout
        (out / "device.log").write_bytes(logs)
        if re.search(rb"mCurrentFocus=[^\n]*" + re.escape(PROBE.encode()) + rb"/",
                     call("shell", "dumpsys", "window").stdout):
            (out / "screen.png").write_bytes(checked("exec-out", "screencap", "-p"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--package", type=Path, required=True, help="Staged Provider directory or .tar.gz containing its manifest")
    parser.add_argument("--instance", help="Gateway instance ID (defaults to the sole enabled manifest ID)")
    parser.add_argument("--remote", required=True, type=Path, help="Local Remote repository, builds its HEAD commit")
    devices = parser.add_mutually_exclusive_group()
    devices.add_argument("--avd", help="Boot a read-only headless copy of this Android Virtual Device")
    devices.add_argument("--device", help="Booted emulator serial (automatic when exactly one is available)")
    parser.add_argument("--require-method", action="append", default=[], help="Required advertised capability, repeatable")
    parser.add_argument("--runtime", type=Path, help="Select this harness through the candidate runtime inventory")
    parser.add_argument("--fixture-home", type=Path, help="Copy a synthetic test account/config into the temporary Host HOME")
    parser.add_argument("--exercise-controls", action="store_true", help="Run approval, denial, interruption, error and recovery with a compatible fixture")
    parser.add_argument("--require-stream", action="store_true", help="Require a nonempty output delta on both turns")
    parser.add_argument("--long-task-seconds", type=int, default=120, help="Seconds per long task, at least 60 (default 120). Use 0 for an instant-reply-only Provider")
    parser.add_argument("--offline", action="store_true", help="Resolve Flutter dependencies from local pub cache")
    parser.add_argument("--out", type=Path, default=ROOT / "artifacts/provider-acceptance")
    args = parser.parse_args()
    if args.long_task_seconds != 0 and args.long_task_seconds < 60:
        parser.error("--long-task-seconds must be 0 or at least 60")
    duration = args.long_task_seconds
    run_id = uuid.uuid4().hex[:16]
    out = args.out.resolve() / run_id
    out.mkdir(parents=True)
    report = {"runId": run_id, "passed": False, "stage": "preflight"}
    print(f"Provider acceptance evidence: {out}", flush=True)
    try:
        source = args.package.resolve()
        if source == out or source in out.parents:
            raise ValueError("Evidence directory must be outside the staged package")
        remote = args.remote.resolve()
        report.update(hostRevision=output("git", "rev-parse", "HEAD", cwd=ROOT),
                      remoteRevision=output("git", "rev-parse", "HEAD", cwd=remote))
        report["hostWorktreeModified"] = bool(output("git", "status", "--porcelain", "--",
            "crates", "sdk/rust", "scripts/provider_acceptance", cwd=ROOT))
        report.update(requiredMethods=args.require_method, requireStream=args.require_stream,
                      exerciseControls=args.exercise_controls, longTaskSeconds=duration)
        with ExitStack() as resources:
            root = Path(resources.enter_context(tempfile.TemporaryDirectory(prefix="codepet-provider-qa-")))
            device = (boot_avd(args.avd, resources, out / "emulator.log") if args.avd
                      else select_device(output("adb", "devices"), args.device))
            adb = ["adb", "-s", device]
            abi = output(*adb, "shell", "getprop", "ro.product.cpu.abi")
            report.update(device=device, abi=abi, api=output(*adb, "shell", "getprop", "ro.build.version.sdk"))
            manifest, archive = stage_candidate(source, root)
            plugin = json.loads(manifest.read_text())
            instance = select_instance(plugin, args.instance)
            report.update(pluginId=plugin["pluginId"], instance=instance)
            with archive.open("rb") as content:
                digest = hashlib.sha256()
                for chunk in iter(lambda: content.read(1024 * 1024), b""):
                    digest.update(chunk)
                report["sha256"] = digest.hexdigest()
            report["stage"] = "build-remote"
            apk = build_probe(remote, report["remoteRevision"], root / "remote", abi, out / "build.log", args.offline)
            report["stage"] = "import-provider"
            with ExitStack() as stack:
                config = start_host(root, manifest, stack, out / "host.log", args.runtime, args.fixture_home)
                workspace = root / "workspace"
                workspace.mkdir()
                config.update(runId=run_id, pluginId=plugin["pluginId"], instance=instance,
                              requiredMethods=args.require_method, requireStream=args.require_stream, exerciseControls=args.exercise_controls, longTaskSeconds=duration, workspace=str(workspace))
                report["stage"] = "emulator"
                data = exercise(adb, apk, config, out, stack, report)
                report.update(checks=data["checks"], runtimeVersion=data.get("runtimeVersion"),
                              streamedTurns=[data.get(f"streamedTurn{i}") for i in (1, 2)])
            shutil.copyfile(archive, out / archive.name)
        report.update(passed=True, stage="complete")
        return 0
    except (OSError, tarfile.TarError, ValueError, KeyError, TypeError, RuntimeError, subprocess.SubprocessError) as exc:
        report["error"] = str(exc)
        if (out / "device.json").exists():
            device_result = json.loads((out / "device.json").read_text())
            report["deviceStage"] = device_result.get("stage")
            report["checks"] = device_result.get("checks", {})
        return 1
    finally:
        (out / "report.json").write_text(json.dumps(report, indent=2, ensure_ascii=False) + "\n")
        print(json.dumps(report, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    def cancel(_signum, _frame):
        raise KeyboardInterrupt("Acceptance cancelled")
    signal.signal(signal.SIGTERM, cancel)
    sys.exit(main())
