#!/usr/bin/env python3
"""Local HTTP fixtures plus real Darwin process/environment/socket discovery."""
import base64
from contextlib import redirect_stdout
import http.server
import io
import json
import os
from pathlib import Path
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlsplit
import zipfile

import diagnose_opencode_macos as diagnostic


PASSWORD = "fixture-private-password-9cc4916b"
AUTH = "Basic " + base64.b64encode(f"codepet:{PASSWORD}".encode()).decode()


def row(identity):
    return {"id": identity, "title": "fixture", "time": {"created": 1, "updated": 2},
            "location": {"directory": "/fixture/workspace"}}


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        self.server.paths.append(self.path)
        if self.headers.get("Authorization") != AUTH:
            self.send_response(401)
            self.end_headers()
            return
        path = urlsplit(self.path)
        status = 200
        if path.path == "/api/health":
            body = {"healthy": True}
        elif path.path == "/api/session":
            mode = self.server.mode
            if mode in ("500", "401", "302"):
                status = int(mode)
                body = {"name": "UnknownError", "data": {"message": "fixture failure", "ref": "err_fixture"},
                        "echo": PASSWORD, "headerEcho": AUTH, "token": "another-secret"}
            elif mode == "bad-json":
                body = None
            else:
                cursor = parse_qs(path.query).get("cursor")
                if cursor is None:
                    body = {"data": [row("first")], "cursor": {"next": "next+/= 中文"}}
                else:
                    body = {"data": [row("second")], "cursor": {"next": "next+/= 中文" if mode == "cycle" else None}}
        elif path.path == "/api/session/active":
            body = {"data": {"first": {"type": "running"}, "missing/id": {"type": "running"}}}
        elif path.path == "/api/session/missing%2Fid":
            body = {"data": row("missing/id")}
        else:
            status, body = 404, {"message": "unexpected path"}
        payload = json.dumps(body).encode() if body is not None else b"not json"
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Set-Cookie", "private-cookie")
        if status == 302:
            self.send_header("Location", "/must-not-follow")
        self.end_headers()
        self.wfile.write(payload)


def server():
    result = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    result.paths = []
    result.mode = "success"
    return result


class DiscoveryTests(unittest.TestCase):
    def test_wait_captures_new_child_and_waits_for_its_listener(self):
        uid = os.getuid()
        host = diagnostic.Process(10, 1, uid, "/code-pet")
        provider = diagnostic.Process(11, 10, uid, "/codepet-provider-opencode")
        child = diagnostic.Process(12, 11, uid, "/opencode.exe")
        before = {10: host, 11: provider}
        after = before.copy()
        after[12] = child
        clock = [0.0]
        def advance(seconds):
            clock[0] += seconds
        with tempfile.TemporaryDirectory() as temporary:
            report = diagnostic.Report(Path(temporary))
            with patch.object(diagnostic, "process_table", side_effect=[before, after, after]), \
                 patch.object(diagnostic, "process_arguments", return_value=(
                     ["opencode", "serve", "--hostname", "127.0.0.1"],
                     {"OPENCODE_SERVER_USERNAME": "codepet", "OPENCODE_SERVER_PASSWORD": PASSWORD})), \
                 patch.object(diagnostic, "listening_ports", side_effect=[[], [54321]]), \
                 patch.object(diagnostic.time, "monotonic", side_effect=lambda: clock[0]), \
                 patch.object(diagnostic.time, "sleep", side_effect=advance), redirect_stdout(io.StringIO()):
                self.assertEqual(diagnostic.wait_for_server(report, None, 5), after)
            output = (Path(temporary) / "report.txt").read_text()
            self.assertEqual(output.count("进程发现 version=3"), 2)
            self.assertIn("监听端口数量为 0", output)
            self.assertIn("已捕获可查询服务 PID=12", output)
            self.assertNotIn(PASSWORD, output)

    def test_wait_timeout_never_reads_or_queries_detached_runtime(self):
        uid = os.getuid()
        table = {10: diagnostic.Process(10, 1, uid, "/code-pet"),
                 11: diagnostic.Process(11, 10, uid, "/codepet-provider-opencode"),
                 12: diagnostic.Process(12, 1, uid, "/opencode.exe")}
        clock = [0.0]
        def advance(seconds):
            clock[0] += seconds
        with tempfile.TemporaryDirectory() as temporary:
            report = diagnostic.Report(Path(temporary))
            with patch.object(diagnostic, "process_table", return_value=table), \
                 patch.object(diagnostic, "process_arguments") as args, \
                 patch.object(diagnostic, "listening_ports") as ports, \
                 patch.object(diagnostic.time, "monotonic", side_effect=lambda: clock[0]), \
                 patch.object(diagnostic.time, "sleep", side_effect=advance), redirect_stdout(io.StringIO()):
                self.assertEqual(diagnostic.diagnose(report, wait_seconds=2), 2)
                args.assert_not_called()
                ports.assert_not_called()
            output = (Path(temporary) / "report.txt").read_text()
            self.assertEqual(clock[0], 2)
            self.assertEqual(output.count("进程发现 version=3"), 1)
            self.assertIn("等待结束", output)
            self.assertNotIn("GET /", output)

    def test_wait_rechecks_rejected_child_without_repeating_diagnostic(self):
        uid = os.getuid()
        table = {10: diagnostic.Process(10, 1, uid, "/code-pet"),
                 11: diagnostic.Process(11, 10, uid, "/codepet-provider-opencode"),
                 12: diagnostic.Process(12, 11, uid, "/opencode")}
        clock = [0.0]
        def advance(seconds):
            clock[0] += seconds
        with tempfile.TemporaryDirectory() as temporary:
            report = diagnostic.Report(Path(temporary))
            with patch.object(diagnostic, "process_table", return_value=table), \
                 patch.object(diagnostic, "process_arguments", return_value=(["opencode", "private-argument"],
                     {"OPENCODE_SERVER_PASSWORD": PASSWORD})) as args, \
                 patch.object(diagnostic, "listening_ports") as ports, \
                 patch.object(diagnostic.time, "monotonic", side_effect=lambda: clock[0]), \
                 patch.object(diagnostic.time, "sleep", side_effect=advance), redirect_stdout(io.StringIO()):
                diagnostic.wait_for_server(report, None, 2)
                self.assertEqual(args.call_count, 5)
                ports.assert_not_called()
            output = (Path(temporary) / "report.txt").read_text()
            self.assertEqual(output.count("等待 PID=12"), 1)
            self.assertNotIn("private-argument", output)
            self.assertNotIn(PASSWORD, output)

    def test_missing_service_reports_app_and_provider_separately(self):
        uid = os.getuid()
        host = diagnostic.Process(10, 1, uid, "/Applications/Code Pet.app/Contents/MacOS/code-pet")
        provider = diagnostic.Process(11, 10, uid, "/plugins/codepet-provider-opencode")
        for table, expected in [({}, "appCount=0"), ({10: host}, "opencodeProviderCount=0"),
                                ({10: host, 11: provider}, "appProviderDescendants=0")]:
            with tempfile.TemporaryDirectory() as temporary:
                report = diagnostic.Report(Path(temporary))
                with patch.object(diagnostic, "process_table", return_value=table), redirect_stdout(io.StringIO()):
                    result = diagnostic.diagnose(report)
                self.assertEqual(result, 2)
                text = (Path(temporary) / "report.txt").read_text()
                self.assertIn(expected, text)
                self.assertNotIn("GET /", text)

    def test_rejected_argv_is_reported_without_exposing_args_or_auth(self):
        uid = os.getuid()
        table = {10: diagnostic.Process(10, 1, uid, "/code-pet"),
                 11: diagnostic.Process(11, 10, uid, "/codepet-provider-opencode"),
                 12: diagnostic.Process(12, 11, uid, "/opencode")}
        with tempfile.TemporaryDirectory() as temporary:
            report = diagnostic.Report(Path(temporary))
            with patch.object(diagnostic, "process_table", return_value=table), \
                 patch.object(diagnostic, "process_arguments", return_value=(["opencode", "private-argument"],
                     {"OPENCODE_SERVER_PASSWORD": PASSWORD})), redirect_stdout(io.StringIO()):
                self.assertEqual(diagnostic.diagnose(report), 2)
            text = (Path(temporary) / "report.txt").read_text()
            self.assertIn("跳过 PID=12", text)
            self.assertIn("hasServe=False", text)
            self.assertNotIn("private-argument", text)
            self.assertNotIn(PASSWORD, text)

    def test_procargs_padding_empty_argument_and_only_requested_environment(self):
        argv = [b"/path with spaces/opencode", b"serve", b"", b"--hostname", b"127.0.0.1"]
        payload = (struct.pack("=i", len(argv)) + argv[0] + b"\0\0\0" + b"\0".join(argv) + b"\0"
                   + b"IGNORED_SECRET=not-for-report\0OPENCODE_SERVER_USERNAME=codepet\0"
                   + b"OPENCODE_SERVER_PASSWORD=spaces and=equals\0\0")
        decoded, auth = diagnostic.parse_procargs(payload)
        self.assertEqual(decoded, [item.decode() for item in argv])
        self.assertEqual(auth, {"OPENCODE_SERVER_USERNAME": "codepet", "OPENCODE_SERVER_PASSWORD": "spaces and=equals"})
        self.assertTrue(diagnostic.is_server(decoded))
        with self.assertRaises(diagnostic.DiagnosticError):
            diagnostic.parse_procargs(b"bad")

    def test_only_same_user_code_pet_descendants(self):
        process = diagnostic.Process
        table = {1: process(1, 0, 0, "/sbin/launchd"),
                 10: process(10, 1, 501, "/Applications/Code Pet.app/Contents/MacOS/code-pet"),
                 11: process(11, 10, 501, "/plugins/codepet-provider-opencode"),
                 12: process(12, 11, 501, "/opencode"),
                 13: process(13, 12, 501, "/opencode.exe"),
                 20: process(20, 1, 501, "/terminal/opencode"),
                 21: process(21, 11, 502, "/other-user/opencode")}
        self.assertEqual(diagnostic.provider_ancestor(table[13], table), 11)
        self.assertIsNone(diagnostic.provider_ancestor(table[20], table))
        self.assertIsNone(diagnostic.provider_ancestor(table[21], table))


class HttpTests(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.directory = Path(self.temporary.name)
        self.report = diagnostic.Report(self.directory)
        self.server = server()
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.probe = diagnostic.Probe(123, self.server.server_port, "codepet", PASSWORD, self.report, lambda: None)

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()
        self.temporary.cleanup()

    def test_actual_pagination_active_and_missing_session_queries(self):
        with redirect_stdout(io.StringIO()):
            total, active = diagnostic.scan_sessions(self.probe)
        self.assertEqual((total, active), (3, 2))
        self.assertEqual(self.server.paths, [
            "/api/session?order=desc&limit=100",
            "/api/session?order=desc&cursor=next%2B%2F%3D+%E4%B8%AD%E6%96%87&limit=100",
            "/api/session/active", "/api/session/missing%2Fid"])
        self.assertTrue(all(path.suffix == ".txt" for path in self.directory.iterdir()))

    def test_http_failures_saved_redacted_and_stop_scan_without_redirect(self):
        for mode in ("500", "401", "302"):
            self.server.mode = mode
            self.server.paths.clear()
            with redirect_stdout(io.StringIO()), self.assertRaisesRegex(diagnostic.DiagnosticError, "HTTP " + mode):
                diagnostic.scan_sessions(self.probe)
            self.assertEqual(self.server.paths, ["/api/session?order=desc&limit=100"])
        output = "\n".join(path.read_text() for path in self.directory.glob("*.txt"))
        for secret in (PASSWORD, AUTH, "another-secret", "private-cookie"):
            self.assertNotIn(secret, output)
        self.assertIn("err_fixture", output)
        self.assertIn("body.data.message = fixture failure", output)
        self.assertIn("[REDACTED]", output)

    def test_cursor_cycle_stops_before_active_query(self):
        self.server.mode = "cycle"
        with redirect_stdout(io.StringIO()), self.assertRaisesRegex(diagnostic.DiagnosticError, "游标"):
            diagnostic.scan_sessions(self.probe)
        self.assertEqual(len(self.server.paths), 2)

    def test_invalid_body_saved_and_page_limit_explicit(self):
        self.server.mode = "bad-json"
        with redirect_stdout(io.StringIO()), self.assertRaisesRegex(diagnostic.DiagnosticError, "有效 JSON"):
            diagnostic.scan_sessions(self.probe)
        self.assertIn("body.text: not json", next(self.directory.glob("request-*.txt")).read_text())
        self.server.mode = "success"
        with redirect_stdout(io.StringIO()), self.assertRaisesRegex(diagnostic.DiagnosticError, "页上限"):
            diagnostic.scan_sessions(self.probe, max_pages=1)

    def test_stale_process_guard_prevents_network_request(self):
        def stale():
            raise diagnostic.DiagnosticError("进程已变化")
        self.probe.guard = stale
        with self.assertRaisesRegex(diagnostic.DiagnosticError, "进程已变化"):
            self.probe.get("/api/health")
        self.assertEqual(self.server.paths, [])


@unittest.skipUnless(sys.platform == "darwin" and shutil.which("clang"), "Darwin + clang integration fixture")
class DarwinIntegrationTests(unittest.TestCase):
    def test_real_process_tree_sysctl_lsof_authenticated_http_and_zip(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "launcher.c"
            source.write_text(
                '#include <unistd.h>\n#include <sys/wait.h>\n'
                'int main(int argc,char **argv){if(argc<2)return 2;'
                'pid_t p=fork();if(p<0)return 3;if(p==0){execv(argv[1],argv+1);_exit(4);}'
                'int status=0;waitpid(p,&status,0);return WIFEXITED(status)?WEXITSTATUS(status):5;}\n'
            )
            host = root / "code-pet"
            provider = root / "codepet-provider-opencode"
            subprocess.run(["clang", str(source), "-o", str(host)], check=True, capture_output=True, timeout=30)
            shutil.copy2(host, provider)
            env = dict(os.environ, OPENCODE_SERVER_USERNAME="codepet", OPENCODE_SERVER_PASSWORD=PASSWORD)
            child = subprocess.Popen(
                [str(host), str(provider), sys.executable, str(Path(__file__).resolve()),
                 "--fixture", "--fixture-delay", "serve", "--hostname", "127.0.0.1"],
                env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, start_new_session=True,
            )
            try:
                ready, _, _ = select.select([child.stdout], [], [], 15)
                self.assertTrue(ready, "fixture startup timeout")
                pid = int(child.stdout.readline().strip())
                result = subprocess.run(
                    [sys.executable, str(Path(diagnostic.__file__).resolve()), "--pid", str(pid),
                     "--output", str(root), "--wait-seconds", "5"],
                    capture_output=True, text=True, timeout=40,
                )
                self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertNotIn(PASSWORD, result.stdout + result.stderr)
                archives = list(root.glob("codepet-opencode-check-*.zip"))
                self.assertEqual(len(archives), 1)
                self.assertEqual(archives[0].stat().st_mode & 0o777, 0o600)
                with zipfile.ZipFile(archives[0]) as archive:
                    texts = "\n".join(archive.read(name).decode() for name in archive.namelist())
                    self.assertTrue(all(name.endswith(".txt") for name in archive.namelist()))
                self.assertNotIn(PASSWORD, texts)
                self.assertNotIn(AUTH, texts)
                self.assertIn("sessions=3, active=2", texts)
                self.assertIn("address=127.0.0.1:", texts)
                self.assertIn("已捕获可查询服务", texts)
                self.assertIn("监听端口数量为 0", texts)
            finally:
                os.killpg(child.pid, signal.SIGTERM)
                child.communicate(timeout=10)


if __name__ == "__main__":
    if "--fixture" in sys.argv:
        print(os.getpid(), flush=True)
        if "--fixture-delay" in sys.argv:
            time.sleep(1.5)
        fixture = server()
        fixture.serve_forever()
    else:
        unittest.main()
