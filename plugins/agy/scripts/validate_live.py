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
    def __init__(self, binary, data, log):
        self.events = []
        self.messages = queue.Queue()
        self.number = 0
        self.log = open(log, 'w')
        self.proc = subprocess.Popen(
            [str(binary)], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
            stderr=self.log, text=True,
            env={**os.environ, 'CODEPET_PROVIDER_TRANSPORT': 'stdio-jsonrpc-v1'})
        def read():
            for line in self.proc.stdout:
                self.messages.put(json.loads(line))
            self.messages.put(None)
        threading.Thread(target=read, daemon=True).start()
        self.route = {'deviceId': 'agy-live-validation',
                      'providerPluginId': 'dev.codepet.agy.go', 'providerInstanceId': 'agy-live'}
        self.call('provider.initialize', {
            'hostClientId': 'agy-live', 'hostDeviceId': self.route['deviceId'],
            'hostVersion': 'independent-live-test', 'protocol': {'version': 4, 'minVersion': 4},
            'directories': {'data': str(data), 'logs': str(data),
                            'databasePath': str(data / 'provider.db')}})
        self.call('instance.create', {'route': self.route, 'instanceKind': 'agy',
                                     'displayName': 'agy live', 'settings': {}})
        instance = self.call('instance.start', {'route': self.route})['instance']
        self.cap = instance['capabilities']
        self.native_version = instance['harness']['version']

    def next(self, timeout=90):
        msg = self.messages.get(timeout=timeout)
        if msg is None:
            raise RuntimeError('Provider exited; see stderr log')
        if 'method' in msg:
            self.events.append(msg)
        return msg

    def call(self, method, params):
        self.number += 1
        identity = str(self.number)
        self.proc.stdin.write(json.dumps({'jsonrpc': '2.0', 'id': identity,
                                         'method': method, 'params': params}) + '\n')
        self.proc.stdin.flush()
        while True:
            msg = self.next()
            if msg.get('id') == identity:
                if 'error' in msg:
                    raise RuntimeError(f'{method}: {msg["error"]}')
                return msg['result']

    def create(self, workspace, title):
        models = self.cap['turnSend']['modelCatalog']['models']
        model = next((m['id'] for m in models if m['id'] == 'gemini-3.8-flash-medium'),
                     self.cap['turnSend']['modelCatalog']['defaultSelection']['modelId'])
        conv = self.call('conversation.create', {'route': self.route, 'permissionLevel': 'default',
                                                'workspaceRoot': str(workspace), 'model': model,
                                                'title': title})['conversation']
        return {**self.route, 'nativeResourceId': conv['resource']['nativeResourceId']}

    def start(self, conv, identity, text):
        return self.call('turn.start', {'conversation': conv, 'clientRequestId': identity,
                                       'capabilityRevision': self.cap['revision'],
                                       'input': {'kind': 'text', 'text': text}, 'selection': {}})

    def wait_turns(self, turns):
        pending = set(turns)
        deadline = time.monotonic() + 150
        seen = 0
        while pending:
            while seen < len(self.events):
                event = self.events[seen]
                seen += 1
                if event['method'] == 'event.approvalRequested':
                    a = event['params']['approval']
                    # This script's only tool task is reading a generated proof file.
                    self.call('approval.resolve', {'approval': {**self.route,
                              'nativeResourceId': a['resource']['nativeResourceId']}, 'decision': 'approve'})
                if event['method'] == 'event.turnUpserted':
                    t = event['params']['turn']
                    if t['status'] in ('completed', 'failed', 'interrupted'):
                        if t['status'] != 'completed':
                            raise RuntimeError(f'Native turn did not complete: {t}')
                        pending.discard(t['resource']['nativeResourceId'])
            if pending:
                if time.monotonic() > deadline:
                    raise TimeoutError(f'turn completion timeout: {pending}')
                self.next(timeout=30)

    def close(self):
        try:
            self.call('provider.shutdown', {})
            self.proc.wait(timeout=8)
        finally:
            if self.proc.poll() is None:
                self.proc.kill()
                self.proc.wait()
            self.log.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--evidence', type=Path, required=True)
    args = parser.parse_args()
    args.evidence.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='codepet-agy-live-') as root:
        root = Path(root)
        data, workspace = root / 'data', root / 'workspace'
        data.mkdir(); workspace.mkdir()
        proof = 'AGY_GO_PROOF_8b31c2'
        (workspace / 'proof.txt').write_text(proof)
        peer = Peer(args.binary.resolve(), data, args.evidence / 'live.stderr.log')
        try:
            one, two = peer.create(workspace, 'Go agy live one'), peer.create(workspace, 'Go agy live two')
            before = subprocess.check_output(['ps', '-axo', 'pid=,ppid=,command='], text=True)
            children = [line.strip() for line in before.splitlines()
                        if line.strip().split(maxsplit=2)[1:2] == [str(peer.proc.pid)]]
            assert len(children) == 1 and ' acp' in children[0], children
            assert '--process-per-session' not in children[0]
            first = peer.start(one, 'live-one', 'Read proof.txt in the current working directory. Reply with its exact content only. Do not modify files.')
            second = peer.start(two, 'live-two', 'Remember the token AGY_SECOND_c921. Reply exactly AGY_SECOND_c921. Do not use tools.')
            turn_ids = [r['turn']['resource']['nativeResourceId'] for r in (first, second)]
            peer.wait_turns(turn_ids)
            follow = peer.start(one, 'live-follow', 'What was the exact content of proof.txt in my preceding request? Reply with that content only. Do not use tools.')
            peer.wait_turns([follow['turn']['resource']['nativeResourceId']])
            histories = [peer.call('conversation.get', {'conversation': conv}) for conv in (one, two)]
            def assistant_text(history):
                return '\n'.join(c.get('text', '') for i in history['items'] if i.get('role') == 'assistant' for c in i.get('contents', []))
            assert assistant_text(histories[0]).count(proof) >= 2, assistant_text(histories[0])
            assert 'AGY_SECOND_c921' in assistant_text(histories[1]), assistant_text(histories[1])
            assert proof not in assistant_text(histories[1]), 'cross-session output leak'
            assert any(i['kind'] == 'tool' for i in histories[0]['items']), 'no actual native tool call'
            deltas = [e for e in peer.events if e['method'] == 'event.turnOutputDelta']
            assert deltas, 'missing native streaming output'
            items = {i['resource']['nativeResourceId']: i for h in histories for i in h['items']}
            for delta in deltas:
                value = delta['params'];item = items[value['itemId']]
                assert value['contentId'] in [c['contentId'] for c in item.get('contents', [])]
            args.evidence.joinpath('live-result.json').write_text(json.dumps({
                'nativeVersion': peer.native_version, 'providerPID': peer.proc.pid,
                'nativeChildren': children, 'sessionIds': [one['nativeResourceId'], two['nativeResourceId']],
                'turnIds': turn_ids + [follow['turn']['resource']['nativeResourceId']],
                'histories': histories, 'events': peer.events,
                'checks': ['one ACP process', 'two independent sessions', 'concurrent native prompts',
                           'real file tool', 'two-turn memory', 'stream/item identity', 'schema validation in binary']},
                ensure_ascii=False, indent=2))
            print('PASS: real agy', peer.native_version, 'one ACP process, two sessions, tool, streaming, follow-up')
        finally:
            peer.close()


if __name__ == '__main__':
    main()
