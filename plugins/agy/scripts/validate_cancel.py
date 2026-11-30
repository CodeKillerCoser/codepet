#!/usr/bin/env python3
"""Real ACP cancellation must leave the shared process and other session usable."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import time
from validate_live import Peer

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('binary', type=Path)
parser.add_argument('--evidence', required=True, type=Path)
args = parser.parse_args()
args.evidence.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix='codepet-agy-cancel-') as root:
    root = Path(root); data = root / 'data'; data.mkdir()
    peer = Peer(args.binary.resolve(), data, args.evidence / 'cancel.stderr.log')
    try:
        one, two = peer.create(root, 'Cancel target'), peer.create(root, 'Unaffected session')
        result = peer.start(one, 'cancel-long-output',
                            'Write 10000 numbered lines, starting now. Each line says hello. '
                            'Do not summarize or stop early. Do not use tools.')
        identity = result['turn']['resource']['nativeResourceId']
        deadline = time.monotonic() + 90
        while not any(e['method'] == 'event.turnOutputDelta' and
                      e['params']['turn']['nativeResourceId'] == identity for e in peer.events):
            if time.monotonic() > deadline:
                raise TimeoutError('no native output before cancellation')
            peer.next(timeout=30)
        interrupted = peer.call('turn.interrupt', {'conversation': one,
                                'turn': {**peer.route, 'nativeResourceId': identity}})
        assert interrupted['turn']['status'] == 'interrupted', interrupted
        other = peer.start(two, 'still-alive', 'Reply exactly AGY_STILL_ALIVE. Do not use tools.')
        # Only inspect this turn; the cancelled turn has already been checked.
        peer.events = [e for e in peer.events if e['method'] != 'event.turnUpserted' or
                       e['params']['turn']['resource']['nativeResourceId'] != identity]
        peer.wait_turns([other['turn']['resource']['nativeResourceId']])
        history = peer.call('conversation.get', {'conversation': two})
        text = ''.join(c.get('text', '') for i in history['items'] if i.get('role') == 'assistant'
                       for c in i.get('contents', []))
        assert 'AGY_STILL_ALIVE' in text, text
        processes = subprocess.check_output(['ps', '-axo', 'pid=,ppid=,command='], text=True)
        children = [line.strip() for line in processes.splitlines()
                    if line.strip().split(maxsplit=2)[1:2] == [str(peer.proc.pid)]]
        assert len(children) == 1 and ' acp' in children[0], children
        args.evidence.joinpath('cancel-result.json').write_text(json.dumps({
            'nativeVersion': peer.native_version, 'nativeChildren': children,
            'interrupted': interrupted, 'unaffectedHistory': history,
            'checks': ['native cancellation confirmed', 'other session completes', 'shared ACP remains alive']},
            indent=2, ensure_ascii=False))
        print('PASS: native cancellation confirmed; shared ACP and other session remain usable')
    finally:
        peer.close()
