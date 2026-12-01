import copy
import io
from pathlib import Path
import tarfile
import tempfile
import unittest

from run import REQUIRED, interrupt_statuses, select_device, select_instance, stage_candidate, verify


class AcceptanceGateTests(unittest.TestCase):
    def setUp(self):
        self.config = dict(runId="new", instance="agent", requiredMethods=[], requireStream=False, exerciseControls=False)
        self.result = dict(self.config, passed=True, failures=[], stage="complete", methods=[],
                           checks={**dict.fromkeys(REQUIRED, "passed"), "project-list": "unsupported",
                                   "project": "unsupported", "recent": "unsupported"})

    def test_minimum_agent(self):
        verify(self.result, self.config)

    def test_old_partial_failed_and_skipped_results(self):
        for change in [dict(runId="previous"), dict(instance="other"), dict(passed=False),
                       dict(failures=["missing reply"]), dict(stage="send"), dict(checks={})]:
            with self.subTest(change=change), self.assertRaises(ValueError):
                verify({**self.result, **change}, self.config)

    def test_declared_features_require_checks(self):
        for method in ["project.list", "project.create", "conversation.recent"]:
            with self.subTest(method=method), self.assertRaises(ValueError):
                verify({**self.result, "methods": [method]}, self.config)

    def test_required_features_cannot_disappear(self):
        with self.assertRaises(ValueError):
            verify(self.result, {**self.config, "requiredMethods": ["conversation.recent"]})

    def test_optional_controls_require_actual_results(self):
        for option in ["exerciseControls", "requireStream"]:
            with self.subTest(option=option), self.assertRaises(ValueError):
                verify(self.result, {**self.config, option: True})

    def test_stability_requires_two_independent_measured_runs(self):
        self.config["longTaskSeconds"] = 120
        self.result.update(methods=["turn.steer"], stability={})
        for case in ("steer", "long"):
            for number in (1, 2):
                name = f"{case}-{number}"
                steps = ["queued", "guide-received", "queue-drained"] if case == "steer" else ["mid", "reconnected", "resumed-visible"]
                self.result["stability"][name] = {
                    "conversationId": name, "deliveredGuides": number, "turnId": "task", "observedTurns": {"task": "completed"},
                    "arrivalMs": {"first": 100, "mid": 60010, "last": 120100}, "lastAfterReconnect": True,
                    "elapsedMs": {"first": 100, **dict.fromkeys(steps, 60000), "last": 120100,
                                  **dict.fromkeys(["completed", "visible", "restored", "history"], 121000)},
                }
                self.result["checks"][name] = "passed"
        verify(self.result, self.config)
        for name, change in [
            ("long-2", lambda r: r["arrivalMs"].update(last=110000)),
            ("long-1", lambda r: r["elapsedMs"].pop("reconnected")),
            ("long-1", lambda r: r.update(lastAfterReconnect=False)),
            ("long-2", lambda r: r.update(conversationId="long-1")),
            ("steer-2", lambda r: r.update(deliveredGuides=1)),
            ("steer-1", lambda r: r["observedTurns"].update(extra="completed")),
            ("steer-2", lambda r: r["elapsedMs"].update(queued=140000)),
        ]:
            result = copy.deepcopy(self.result)
            change(result["stability"][name])
            with self.subTest(name=name), self.assertRaises(ValueError):
                verify(result, self.config)
        self.result["checks"].pop("steer-2")
        with self.assertRaises(ValueError):
            verify(self.result, self.config)

    def test_interrupt_requires_the_gateway_response(self):
        lines = [
            'host startup',
            '{"name":"gateway.rpc.received","attributes":{"rpc.method":"turn.interrupt"}}',
            '{"name":"gateway.rpc.completed","attributes":{"rpc.method":"turn.send","status":"ok"}}',
            '{"name":"gateway.rpc.completed","attributes":{"rpc.method":"turn.interrupt","status":"error"}}',
        ]
        self.assertEqual(interrupt_statuses(lines[:3]), [])
        self.assertEqual(interrupt_statuses(lines), ["error"])
        self.assertEqual(interrupt_statuses([lines[-1].replace('"error"', '"ok"')]), ["ok"])

    def test_device_selection(self):
        listing = "List of devices attached\nphone123\tdevice\n127.0.0.1:5555\tdevice\nemulator-5554\tdevice\n"
        self.assertEqual(select_device(listing, None), "emulator-5554")
        for target in ["phone123", "emulator-5558", None]:
            with self.subTest(target=target), self.assertRaises(ValueError):
                select_device(listing + "emulator-5556\tdevice\n", target)

    def test_select_enabled_instance_or_require_explicit_target(self):
        manifest = {"instances": [{"instanceId": "disabled", "enabled": False}, {"instanceId": "active"}]}
        self.assertEqual(select_instance(manifest, None), "active")
        manifest["instances"].append({"instanceKind": "dynamic"})
        with self.assertRaises(ValueError):
            select_instance(manifest, None)
        self.assertEqual(select_instance(manifest, "generated-id"), "generated-id")


class CandidateArchiveTests(unittest.TestCase):
    def test_verified_input_archive_preserves_exact_bytes(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "source"
            source.mkdir()
            (source / "codepet-provider.json").write_text('{"pluginId":"fixture"}')
            (root / "first").mkdir()
            _, original = stage_candidate(source, root / "first")
            (root / "second").mkdir()
            manifest, copied = stage_candidate(original, root / "second")
            self.assertEqual(original.read_bytes(), copied.read_bytes())
            self.assertEqual(manifest.read_bytes(), (source / manifest.name).read_bytes())

    def test_archive_cannot_write_outside_candidate(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            source = root / "bad.tgz"
            dest = root / "run"
            dest.mkdir()
            with tarfile.open(source, "w:gz") as archive:
                info = tarfile.TarInfo("../outside")
                info.size = 1
                archive.addfile(info, io.BytesIO(b"x"))
            with self.assertRaises(tarfile.TarError):
                stage_candidate(source, dest)
            self.assertFalse((dest / "outside").exists())
