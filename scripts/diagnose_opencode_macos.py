#!/usr/bin/env python3
"""Inspect Code Pet's existing OpenCode Server on macOS (Python 3.9+, stdlib only).

Run: python3 diagnose_opencode_macos.py
Only GETs are sent. No service is started, restarted, or reconfigured.
Credentials stay in memory. Reports contain session metadata; review before sharing.
"""
from __future__ import annotations

import argparse
import base64
import ctypes
from dataclasses import dataclass
from datetime import datetime
import http.client
import inspect
import json
import os
from pathlib import Path
import re
import struct
import subprocess
import sys
import threading
import time
from urllib.parse import quote, urlencode
import zipfile


MAX_BODY = 4 * 1024 * 1024
MAX_ERROR_BODY = 16 * 1024
AUTH_KEYS = {"OPENCODE_SERVER_USERNAME", "OPENCODE_SERVER_PASSWORD"}


class DiagnosticError(Exception):
    pass


@dataclass(frozen=True)
class Process:
    pid: int
    ppid: int
    uid: int
    executable: str


def process_table():
    result = subprocess.run(
        ["/bin/ps", "-ww", "-axo", "pid=,ppid=,uid=,comm="],
        capture_output=True, text=True, timeout=10, check=True,
    )
    table = {}
    for line in result.stdout.splitlines():
        fields = line.strip().split(None, 3)
        if len(fields) == 4:
            pid, ppid, uid = map(int, fields[:3])
            table[pid] = Process(pid, ppid, uid, fields[3])
    return table


def provider_ancestor(process, table):
    """Require both the OpenCode adapter and Code Pet in the same-user ancestry."""
    seen = set()
    current = process
    provider = None
    while current.ppid in table and current.ppid not in seen:
        seen.add(current.ppid)
        current = table[current.ppid]
        if current.uid != process.uid:
            return None
        name = Path(current.executable).name
        if name == "codepet-provider-opencode" and provider is None:
            provider = current.pid
        if name == "code-pet" and provider is not None:
            return provider
    return None


def report_process_discovery(table, report, selected_pid):
    """Record absence/rejection evidence without argv or environment dumps."""
    owned = [process for process in table.values() if process.uid == os.getuid()]
    hosts = [process for process in owned if Path(process.executable).name == "code-pet"]
    providers = [process for process in owned if Path(process.executable).name == "codepet-provider-opencode"]
    descendants = [process for process in owned if provider_ancestor(process, table)]
    report.log(f"进程发现 version=3 currentUID={os.getuid()} appCount={len(hosts)} "
               f"opencodeProviderCount={len(providers)} appProviderDescendants={len(descendants)} "
               f"selectedPID={selected_pid}")
    related = {process.pid: process for process in descendants}
    for process in table.values():
        name = Path(process.executable).name.lower()
        if name == "code-pet" or "opencode" in name or process.pid == selected_pid:
            related[process.pid] = process
    # Include executable-only ancestry so a renamed APP or reparented runtime is visible.
    for process in list(related.values()):
        seen = {process.pid}
        while process.ppid in table and process.ppid not in seen and len(seen) < 16:
            process = table[process.ppid]
            seen.add(process.pid)
            related[process.pid] = process
    for process in sorted(related.values(), key=lambda item: item.pid)[:100]:
        report.log(f"相关进程 PID={process.pid} PPID={process.ppid} UID={process.uid} "
                   f"executable={process.executable} "
                   f"verifiedProviderAncestor={provider_ancestor(process, table)}")
    if len(related) > 100:
        report.log("相关进程超过 100 个，进程摘要已截断")
    if not hosts:
        report.log("当前用户未发现名称为 code-pet 的 APP 进程；检查是否已退出或进程命名不同")
    elif not providers:
        report.log("APP 进程存在，但未发现 codepet-provider-opencode 插件进程；需检查插件启动日志")
    elif not descendants:
        report.log("OpenCode 插件进程存在，但未发现通过 APP 父进程校验的运行时子进程；"
                   "可能空闲停止、尚未启动或进程关系不同，本次快照不能确定历史原因")


def parse_procargs(data):
    """Darwin KERN_PROCARGS2: argc, exec path, padding, argv, environment."""
    if len(data) < 4:
        raise DiagnosticError("进程参数为空，进程可能已经退出")
    argc = struct.unpack_from("=i", data)[0]
    if not 1 <= argc <= 65536:
        raise DiagnosticError("无法解析 macOS 进程参数")
    position = data.find(b"\0", 4)
    if position < 0:
        raise DiagnosticError("进程可执行路径不完整")
    position += 1
    while position < len(data) and data[position] == 0:
        position += 1
    argv = []
    for _ in range(argc):
        end = data.find(b"\0", position)
        if end < 0:
            raise DiagnosticError("进程参数被截断")
        argv.append(data[position:end].decode("utf-8", "replace"))
        position = end + 1
    # Do not return or write the rest of the process environment.
    auth = {}
    for entry in data[position:].split(b"\0"):
        key, sep, value = entry.partition(b"=")
        name = key.decode("ascii", "ignore")
        if sep and name in AUTH_KEYS:
            auth[name] = value.decode("utf-8", "strict")
    return argv, auth


def process_arguments(pid):
    # Constants verified against the macOS SDK sys/sysctl.h; no ps eww dump.
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    libc.sysctl.argtypes = [ctypes.POINTER(ctypes.c_int), ctypes.c_uint,
                           ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t),
                           ctypes.c_void_p, ctypes.c_size_t]
    libc.sysctl.restype = ctypes.c_int
    maximum = ctypes.c_int()
    size = ctypes.c_size_t(ctypes.sizeof(maximum))
    mib = (ctypes.c_int * 2)(1, 8)  # CTL_KERN, KERN_ARGMAX
    if libc.sysctl(mib, 2, ctypes.byref(maximum), ctypes.byref(size), None, 0):
        raise DiagnosticError("无法读取 macOS 进程参数容量")
    if not 0 < maximum.value <= 8 * 1024 * 1024:
        raise DiagnosticError("macOS 进程参数容量不在预期范围")
    buffer = ctypes.create_string_buffer(maximum.value)
    size = ctypes.c_size_t(maximum.value)
    mib = (ctypes.c_int * 3)(1, 49, pid)  # CTL_KERN, KERN_PROCARGS2
    if libc.sysctl(mib, 3, buffer, ctypes.byref(size), None, 0):
        error = ctypes.get_errno()
        raise DiagnosticError(
            f"读取 PID {pid} 的认证环境失败（errno={error}）；"
            "请用运行 Code Pet 的同一 macOS 用户执行，并确认服务尚未退出"
        )
    return parse_procargs(buffer.raw[:size.value])


def listening_ports(pid):
    result = subprocess.run(
        ["/usr/sbin/lsof", "-nP", "-a", "-p", str(pid),
         "-iTCP", "-sTCP:LISTEN", "-Fn"],
        capture_output=True, text=True, timeout=10,
    )
    if result.returncode not in (0, 1):
        raise DiagnosticError(f"读取 PID {pid} 的监听端口失败")
    # The actual adapter explicitly binds 127.0.0.1; never send auth externally.
    return sorted({int(match.group(1)) for line in result.stdout.splitlines()
                   if (match := re.fullmatch(r"n127\.0\.0\.1:(\d+)", line))})


def is_server(argv):
    return "serve" in argv and any(
        argument == "--hostname" and index + 1 < len(argv) and argv[index + 1] == "127.0.0.1"
        for index, argument in enumerate(argv)
    )


def wait_for_server(report, selected_pid, wait_seconds):
    """Watch verified descendants without starting services or probing unrelated PIDs."""
    deadline = time.monotonic() + wait_seconds
    previous = None
    reported = set()
    if wait_seconds:
        report.log(f"等待服务启动，最长 {wait_seconds} 秒；若 APP 已空闲停止，请现在退出并重新打开 Code Pet。"
                   "脚本不会自行重启 APP；只在相关进程变化时记录快照")
    while True:
        table = process_table()
        related = tuple(sorted((process for process in table.values()
            if Path(process.executable).name == "code-pet"
            or "opencode" in Path(process.executable).name.lower()
            or process.pid == selected_pid or provider_ancestor(process, table)), key=lambda item: item.pid))
        if related != previous:
            report_process_discovery(table, report, selected_pid)
            previous = related
        if not wait_seconds:
            return table
        for process in related:
            if process.uid != os.getuid() or not provider_ancestor(process, table):
                continue
            if selected_pid is not None and process.pid != selected_pid:
                continue
            try:
                argv, auth = process_arguments(process.pid)
                if not is_server(argv):
                    reason = "未匹配 serve --hostname 127.0.0.1"
                elif auth.get("OPENCODE_SERVER_USERNAME") != "codepet" or not auth.get("OPENCODE_SERVER_PASSWORD"):
                    reason = "缺少 Code Pet 注入的认证信息"
                else:
                    report.add_auth(auth["OPENCODE_SERVER_USERNAME"], auth["OPENCODE_SERVER_PASSWORD"])
                    ports = listening_ports(process.pid)
                    if len(ports) == 1:
                        report.log(f"已捕获可查询服务 PID={process.pid}；开始读取实际接口")
                        return table
                    reason = f"127.0.0.1 TCP 监听端口数量为 {len(ports)}，等待唯一监听端口"
            except (DiagnosticError, subprocess.SubprocessError, OSError, UnicodeError) as error:
                reason = str(error) if isinstance(error, DiagnosticError) else type(error).__name__
            key = (process, reason)
            if key not in reported:
                reported.add(key)
                report.log(f"等待 PID={process.pid}：{reason}")
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            report.log("等待结束：仍未捕获属于 Code Pet 且可查询的 OpenCode 服务；进程变化已保存")
            return table
        time.sleep(min(0.5, remaining))


class Report:
    def __init__(self, directory):
        self.directory = directory
        self.secrets = set()
        self.sequence = 0

    def add_auth(self, username, password):
        encoded = base64.b64encode(f"{username}:{password}".encode()).decode()
        self.secrets.update((password, encoded))
        return "Basic " + encoded

    def clean(self, value):
        text = str(value)
        for secret in sorted(self.secrets, key=len, reverse=True):
            if secret:
                text = text.replace(secret, "[REDACTED]")
        return text

    def log(self, message):
        timestamp = datetime.now().astimezone().isoformat(sep=" ", timespec="milliseconds")
        line_number = inspect.currentframe().f_back.f_lineno
        message = self.clean(message).replace("\r", "\\r").replace("\n", "\\n")
        line = (f"{timestamp} pid={os.getpid()} thread={threading.get_ident()} "
                f"INFO {Path(__file__).name}:{line_number} {message}")
        with (self.directory / "report.txt").open("a", encoding="utf-8") as output:
            output.write(line + "\n")
        print(line, flush=True)

    def response(self, pid, path, status, headers, body, elapsed, truncated):
        self.sequence += 1
        filename = f"request-{self.sequence:03d}-pid-{pid}.txt"
        parsed = None
        try:
            parsed = json.loads(body)
        except (ValueError, UnicodeError):
            pass
        with (self.directory / filename).open("w", encoding="utf-8") as output:
            def write(line):
                output.write(self.clean(line) + "\n")
            write(f"time: {datetime.now().astimezone().isoformat()}")
            write(f"pid: {pid}\nrequest: GET {path}\nstatus: {status}\nelapsed_ms: {elapsed}")
            write(f"body_bytes_captured: {len(body)}\ntruncated: {truncated}")
            for key, value in headers:
                # Only diagnostic response headers; never cookies/auth headers.
                if key.lower() in {"content-type", "content-length", "date", "server", "x-request-id"}:
                    write(f"header.{key}: {value}")
            if parsed is None:
                for line in body.decode("utf-8", "replace").splitlines():
                    write("body.text: " + line)
            else:
                for line in text_fields(parsed):
                    write(line)
        self.log(f"PID={pid} GET {path} -> HTTP {status}, {elapsed}ms, result={filename}, truncated={truncated}")
        return parsed


def text_fields(value, path="body", depth=0):
    """Save response fields as plain text, rather than another JSON log file."""
    if depth > 60:
        yield f"{path} = [depth limit]"
    elif isinstance(value, dict):
        if not value:
            yield f"{path} = (empty object)"
        for key, child in value.items():
            key = str(key).replace("\n", "\\n").replace("\r", "\\r")
            if re.search(r"password|secret|token|authorization|cookie|api.?key", key, re.I):
                yield f"{path}.{key} = [REDACTED]"
            else:
                yield from text_fields(child, f"{path}.{key}", depth + 1)
    elif isinstance(value, list):
        yield f"{path}.length = {len(value)}"
        for index, child in enumerate(value):
            yield from text_fields(child, f"{path}[{index}]", depth + 1)
    else:
        rendered = str(value).replace("\r", "\\r").replace("\n", "\\n")
        yield f"{path} = {rendered}"


class Probe:
    def __init__(self, pid, port, username, password, report, guard, budget=180):
        self.pid, self.port, self.report, self.guard = pid, port, report, guard
        self.authorization = report.add_auth(username, password)
        self.deadline = time.monotonic() + budget

    def get(self, path):
        self.guard()
        remaining = self.deadline - time.monotonic()
        if remaining <= 0:
            raise DiagnosticError("诊断达到总时间上限；报告是未完成的查询")
        started = time.monotonic()
        request_deadline = started + min(30, remaining)
        connection = http.client.HTTPConnection("127.0.0.1", self.port, timeout=min(3, remaining))
        try:
            connection.connect()
            connection.sock.settimeout(max(0.001, request_deadline - time.monotonic()))
            connection.request("GET", path, headers={"Authorization": self.authorization, "Accept": "*/*"})
            response = connection.getresponse()
            limit = MAX_BODY if 200 <= response.status < 300 else MAX_ERROR_BODY
            body = bytearray()
            while len(body) <= limit:
                remaining = request_deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError()
                if connection.sock is not None:
                    connection.sock.settimeout(remaining)
                block = response.read1(min(65536, limit + 1 - len(body)))
                if not block:
                    break
                body.extend(block)
            truncated = len(body) > limit
            parsed = self.report.response(
                self.pid, path, response.status, response.getheaders(), bytes(body[:limit]),
                round((time.monotonic() - started) * 1000), truncated,
            )
            # Never follow redirects or send the credential to a different URL.
            if not 200 <= response.status < 300:
                raise DiagnosticError(f"GET {path} 返回 HTTP {response.status}，本轮按 Provider 行为终止")
            if truncated:
                raise DiagnosticError(f"GET {path} 响应超过 Provider 的 {limit} 字节上限")
            if parsed is None:
                raise DiagnosticError(f"GET {path} 未返回有效 JSON，原始文本已保存")
            return parsed
        except (OSError, http.client.HTTPException) as error:
            # Avoid exception repr containing request headers or credentials.
            raise DiagnosticError(f"GET {path} 传输失败：{type(error).__name__}") from None
        finally:
            connection.close()


def session_id(row):
    if not isinstance(row, dict) or not isinstance(row.get("id"), str) or not row["id"].strip():
        raise DiagnosticError("会话响应缺少有效 id")
    location = row.get("location")
    directory = location.get("directory") if isinstance(location, dict) else None
    if not isinstance(directory, str) or not directory.strip() or not directory.startswith("/"):
        raise DiagnosticError("会话响应缺少有效的绝对路径 location.directory")
    return row["id"]


def scan_sessions(probe, max_pages=100):
    """Same HTTP ordering as collect_atomic_summaries, stopping at the first error."""
    cursor = None
    seen_cursors = set()
    ids = set()
    for _ in range(max_pages):
        query = [("order", "desc")]
        if cursor is not None:
            query.append(("cursor", cursor))
        query.append(("limit", "100"))
        page = probe.get("/api/session?" + urlencode(query))
        if not isinstance(page, dict) or not isinstance(page.get("data"), list) or not isinstance(page.get("cursor"), dict):
            raise DiagnosticError("会话列表响应不符合当前 Provider 的 data/cursor 格式")
        ids.update(session_id(row) for row in page["data"])
        cursor = page["cursor"].get("next")
        if cursor is None:
            break
        if not isinstance(cursor, str) or not cursor or cursor in seen_cursors:
            raise DiagnosticError("分页游标为空、类型错误或重复，查询未完成")
        seen_cursors.add(cursor)
    else:
        raise DiagnosticError(f"达到诊断脚本 {max_pages} 页上限，查询未完成")
    active = probe.get("/api/session/active")
    if not isinstance(active, dict) or not isinstance(active.get("data"), dict):
        raise DiagnosticError("活动会话响应不符合当前 Provider 的 data 对象格式")
    for identity, state in active["data"].items():
        if not identity.strip() or not isinstance(state, dict) or state.get("type") != "running":
            raise DiagnosticError("活动会话响应不符合当前 Provider 的 id/type 格式")
        if identity not in ids:
            row = probe.get("/api/session/" + quote(identity, safe=""))
            if not isinstance(row, dict):
                raise DiagnosticError("单会话响应缺少 data")
            ids.add(session_id(row.get("data")))
    return len(ids), len(active["data"])


def diagnose(report, selected_pid=None, rounds=1, max_pages=100, wait_seconds=0):
    table = wait_for_server(report, selected_pid, wait_seconds)
    candidates = [process for process in table.values()
                  if process.uid == os.getuid() and provider_ancestor(process, table)
                  and (selected_pid is None or process.pid == selected_pid)]
    targets = 0
    failures = 0
    for process in sorted(candidates, key=lambda item: item.pid):
        try:
            argv, auth = process_arguments(process.pid)
            if not is_server(argv):
                report.log(f"跳过 PID={process.pid}：参数未匹配 serve --hostname 127.0.0.1；"
                           f"argvCount={len(argv)} hasServe={'serve' in argv} "
                           f"hasHostnameFlag={'--hostname' in argv}；参数被改写或属于非服务子进程时会出现此结果")
                continue
            username = auth.get("OPENCODE_SERVER_USERNAME")
            password = auth.get("OPENCODE_SERVER_PASSWORD")
            if username != "codepet" or not password:
                raise DiagnosticError(f"PID={process.pid} 缺少 Code Pet 注入的认证信息")
            report.add_auth(username, password)
            ports = listening_ports(process.pid)
            if len(ports) != 1:
                raise DiagnosticError(f"PID={process.pid} 找到 {len(ports)} 个 127.0.0.1 TCP 监听端口，无法唯一定位")
            port = ports[0]
            targets += 1
            report.log(f"找到 APP 服务 PID={process.pid}, providerPID={provider_ancestor(process, table)}, "
                       f"executable={process.executable}, address=127.0.0.1:{port}, auth=已读取并隐藏")

            def guard():
                current = process_table()
                item = current.get(process.pid)
                if item != process or not provider_ancestor(item, current):
                    raise DiagnosticError("服务进程或父进程已变化，请重新运行脚本")
                current_argv, current_auth = process_arguments(process.pid)
                if not is_server(current_argv) or current_auth != auth or port not in listening_ports(process.pid):
                    raise DiagnosticError("服务参数、认证或监听端口已变化，请重新运行脚本")

            probe = Probe(process.pid, port, username, password, report, guard)
            # Separate health query, matching the adapter startup endpoint; not an LLM probe.
            try:
                health = probe.get("/api/health")
                report.log(f"健康接口 healthy={health.get('healthy') if isinstance(health, dict) else '格式不符'}")
            except DiagnosticError as error:
                report.log(f"健康接口诊断：{error}；继续独立复现会话扫描")
                failures += 1
            for round_index in range(rounds):
                report.log(f"PID={process.pid} 会话扫描 round={round_index + 1}/{rounds}")
                try:
                    total, active = scan_sessions(probe, max_pages)
                    report.log(f"会话查询完成 sessions={total}, active={active}；未调用 prompt")
                except DiagnosticError as error:
                    report.log(f"会话查询失败：{error}")
                    failures += 1
                if round_index + 1 < rounds:
                    time.sleep(5)
        except (DiagnosticError, subprocess.SubprocessError, OSError, UnicodeError) as error:
            report.log(f"PID={process.pid} 无法诊断：{error if isinstance(error, DiagnosticError) else type(error).__name__}")
            failures += 1
    if not targets:
        report.log("未找到可查询的 Code Pet OpenCode 服务。请保持 Code Pet 运行；若服务已空闲停止，"
                   "请重启 Code Pet 后立即重试。脚本不会自动启动服务，也不会扫描独立终端的 OpenCode。")
        return 2
    return 1 if failures else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, help="结果保存的父目录，默认桌面")
    parser.add_argument("--pid", type=int, help="只检查指定的 OpenCode 子进程 PID，仍校验 APP 父进程")
    parser.add_argument("--rounds", type=int, default=1, choices=range(1, 6), help="扫描次数（1–5），轮间等待 5 秒")
    parser.add_argument("--wait-seconds", type=int, default=0, help="等待 APP 服务启动的秒数（0–120），默认立即检查")
    parser.add_argument("--max-pages", type=int, default=100, help="单轮分页上限，默认 100，达到上限会明确报告未完成")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.exit(2, "此脚本仅支持 macOS。\n")
    if not 1 <= args.max_pages <= 1000:
        parser.error("--max-pages 必须在 1–1000 之间")
    if not 0 <= args.wait_seconds <= 120:
        parser.error("--wait-seconds 必须在 0–120 之间")
    os.umask(0o077)
    parent = args.output or Path.home() / "Desktop"
    directory = parent.expanduser() / f"codepet-opencode-check-{datetime.now():%Y%m%d-%H%M%S}-{os.getpid()}"
    directory.mkdir(parents=True, mode=0o700)
    report = Report(directory)
    report.log("开始只读诊断；认证环境仅在内存读取；报告不包含密码；响应以纯文本字段保存")
    report.log("只连接已确认进程的 127.0.0.1 端口，直连不使用 HTTP 代理；不跟随重定向；"
               "单次请求上限 30 秒、每个服务诊断总预算 180 秒")
    code = 2
    try:
        code = diagnose(report, args.pid, args.rounds, args.max_pages, args.wait_seconds)
    except KeyboardInterrupt:
        report.log("用户中断，保留已有结果")
        code = 130
    except (DiagnosticError, OSError, subprocess.SubprocessError) as error:
        report.log(f"诊断未完成：{error if isinstance(error, DiagnosticError) else type(error).__name__}")
    finally:
        report.log(f"诊断结束 exitCode={code}；0=查询完成，1=发现错误，2=未能定位/完成诊断")
        archive = directory.with_suffix(".zip")
        with zipfile.ZipFile(archive, "x", zipfile.ZIP_DEFLATED) as output:
            for path in sorted(directory.glob("*.txt")):
                output.write(path, arcname=f"{directory.name}/{path.name}")
        print(f"\n结果目录：{directory}\n可发送的压缩包：{archive}")
    return code


if __name__ == "__main__":
    sys.exit(main())
