#!/usr/bin/env python3
"""Research agy native project/session identity; never writes user databases."""
import argparse
import json
import os
from pathlib import Path
import queue
import sqlite3
import subprocess
import threading
import time

AGY = str(Path.home() / '.local/bin/agy')
PROJECTS = Path.home() / '.gemini/config/projects'
SUMMARY = Path.home() / '.gemini/antigravity-cli/conversation_summaries.db'


def read_project_records():
    result = {}
    for path in PROJECTS.glob('*.json'):
        value = json.loads(path.read_text())
        result[path.stem] = {k: value[k] for k in ('id', 'name', 'projectResources', 'isWorkspaceOnly') if k in value}
    return result


def native_summary(sid):
    with sqlite3.connect(SUMMARY.as_uri() + '?mode=ro', uri=True) as db:
        row = db.execute('SELECT conversation_id,project_id,workspace_uris,step_count FROM conversation_summaries WHERE conversation_id=?', (sid,)).fetchone()
        return dict(zip(('sessionId', 'projectId', 'workspaceUris', 'stepCount'), row)) if row else None


class ACP:
    def __init__(self, root, args=None):
        self.messages = queue.Queue()
        self.events = []
        self.transcript = []
        self.seq = 0
        self.log = open(root / 'acp.stderr.log', 'a')
        self.process = subprocess.Popen([AGY, 'acp', *(args or [])], cwd=root / 'workspaces/launch',
                                        stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                        stderr=self.log, text=True)
        def reader():
            for line in self.process.stdout:
                try: self.messages.put(json.loads(line))
                except ValueError: self.messages.put({'invalidOutput': line[:300]})
            self.messages.put(None)
        threading.Thread(target=reader, daemon=True).start()
        self.info = self.call('initialize', {'protocolVersion': 1, 'clientCapabilities': {},
                              'clientInfo': {'name': 'codepet-agy-project-research', 'version': '0.1.0'}})

    def next(self, timeout=40):
        msg = self.messages.get(timeout=timeout)
        if msg is None: raise RuntimeError('ACP exited')
        self.transcript.append({'direction': 'agentToClient', 'message': msg})
        if 'method' in msg:
            self.events.append(msg)
            if 'id' in msg:
                # Research prompts require only local read-only operations.
                self.write({'jsonrpc': '2.0', 'id': msg['id'],
                            'result': {'outcome': {'outcome': 'cancelled'}}})
        return msg

    def write(self, msg):
        self.transcript.append({'direction': 'clientToAgent', 'message': msg})
        self.process.stdin.write(json.dumps(msg) + '\n'); self.process.stdin.flush()

    def call(self, method, params, timeout=50, allow_error=False):
        self.seq += 1; identity = self.seq
        self.write({'jsonrpc': '2.0', 'id': identity, 'method': method, 'params': params})
        end = time.monotonic() + timeout
        while time.monotonic() < end:
            try: msg = self.next(timeout=min(10, max(1, end-time.monotonic())))
            except queue.Empty: continue
            if msg.get('id') == identity:
                if 'error' in msg:
                    if allow_error: return {'error': msg['error']}
                    raise RuntimeError(f'{method}: {msg["error"]}')
                return msg.get('result')
        raise TimeoutError(method)

    def prompt(self, sid, text):
        start = len(self.events)
        result = self.call('session/prompt', {'sessionId': sid, 'prompt': [{'type': 'text', 'text': text}]}, timeout=110)
        output = ''.join(e.get('params', {}).get('update', {}).get('content', {}).get('text', '')
                         for e in self.events[start:]
                         if e.get('params', {}).get('update', {}).get('sessionUpdate') == 'agent_message_chunk')
        return {'result': result, 'output': output, 'nativeSummary': native_summary(sid)}

    def close(self):
        self.process.stdin.close()
        try: self.process.wait(timeout=10)
        except subprocess.TimeoutExpired: self.process.terminate(); self.process.wait(timeout=5)
        self.log.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--evidence', type=Path, required=True)
    args = parser.parse_args(); root = args.evidence.resolve(); root.mkdir(parents=True, exist_ok=True)
    for directory in ('launch', 'a', 'b'): (root / 'workspaces' / directory).mkdir(parents=True, exist_ok=True)
    results = {'version': subprocess.check_output([AGY, '--version'], text=True).strip()}
    a = ACP(root)
    try:
        results['initialize'] = a.info
        results['pid'] = a.process.pid
        sessions = []
        for directory in ('a', 'b'):
            session = a.call('session/new', {'cwd': str(root/'workspaces'/directory), 'mcpServers': []})
            sid = session['sessionId']; sessions.append(sid)
            results['session-'+directory] = {'sessionId': sid, 'initialNativeSummary': native_summary(sid)}
            a.call('session/set_model', {'sessionId': sid, 'modelId': 'gemini-3.8-flash-medium'})
            results['session-'+directory]['prompt'] = a.prompt(sid, 'Reply exactly AGY_PROJECT_RESEARCH_'+directory.upper()+'. Do not use tools.')
        commands = []
        for e in a.events:
            update = e.get('params', {}).get('update', {})
            if update.get('sessionUpdate') == 'available_commands_update':
                commands = update.get('availableCommands', [])
        results['availableCommands'] = commands
        for method in ('project/list', 'projects/list'):
            results[method] = a.call(method, {}, allow_error=True)
        before = read_project_records()
        # Official native CLI can create a project in a short-lived process.
        # /help is a built-in utility, so this creates no model task or file edit.
        helper = subprocess.run([AGY, '--new-project', '-p', '/help', '--output-format', 'json'],
                                cwd=root/'workspaces/a', stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=50)
        (root/'new-project-help.stdout.json').write_text(helper.stdout)
        (root/'new-project-help.stderr.log').write_text(helper.stderr)
        after = read_project_records()
        results['newProjectHelper'] = {'returncode': helper.returncode,
                                      'createdProjects': {k:v for k,v in after.items() if k not in before},
                                      'stdoutPrefix': helper.stdout[:500]}
        results['processSnapshot'] = [line.strip() for line in subprocess.check_output(['ps', '-axo', 'pid=,ppid=,command='], text=True).splitlines()
                                      if line.strip().split(maxsplit=2)[0:1] == [str(a.process.pid)] or
                                      line.strip().split(maxsplit=2)[1:2] == [str(a.process.pid)]]
    finally:
        a.close()
        (root/'transcript.json').write_text(json.dumps(a.transcript, ensure_ascii=False, indent=2))
        (root/'phase1-result.json').write_text(json.dumps(results, ensure_ascii=False, indent=2))
    print(json.dumps(results, ensure_ascii=False, indent=2))


if __name__ == '__main__': main()
