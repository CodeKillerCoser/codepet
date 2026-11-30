#!/usr/bin/env python3
"""Create zero-turn native sessions, then run two projects in one ACP."""
import argparse
import json
from pathlib import Path
import subprocess
import time
from probe_projects import ACP, AGY, native_summary

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--evidence', type=Path, required=True)
args = parser.parse_args();root = args.evidence.resolve()
phase2 = json.loads((root/'phase2-result.json').read_text())
results = {'projectA': phase2['projectA'], 'projectB': phase2['projectB'], 'sessions': []}
a = ACP(root)
try:
    results['acpPID'] = a.process.pid
    for label, project, directory in [('A', results['projectA'], 'a'), ('B', results['projectB'], 'b')]:
        workspace = root/'workspaces'/directory
        (workspace/'scope.txt').write_text('AGY_NATIVE_SCOPE_'+label)
        cmd = [AGY, '--project='+project, '--input-format', 'stream-json', '--output-format', 'stream-json']
        child = subprocess.run(cmd, input='', capture_output=True, text=True, cwd=workspace, timeout=30)
        events = [json.loads(line) for line in child.stdout.splitlines()]
        init = next(event for event in events if event.get('event') == 'init')
        assert child.returncode == 0 and all(e.get('event') == 'init' for e in events), events
        sid = init['conversation_id']
        item = {'label': label, 'projectId': project, 'sessionId': sid, 'bootstrap': {'returncode': child.returncode,
                'events': [e.get('event') for e in events], 'nativeSummary': native_summary(sid)}}
        item['resume'] = a.call('session/resume', {'sessionId': sid, 'cwd': str(workspace), 'mcpServers': []})
        a.call('session/set_model', {'sessionId': sid, 'modelId': 'gemini-3.8-flash-medium'})
        results['sessions'].append(item)
    start = len(a.events)
    waiting = {}
    for item in results['sessions']:
        a.seq += 1;identity = a.seq;waiting[identity] = item
        a.write({'jsonrpc': '2.0', 'id': identity, 'method': 'session/prompt', 'params': {
            'sessionId': item['sessionId'], 'prompt': [{'type': 'text', 'text':
            'Read scope.txt in your current working directory. Reply with its exact contents only. Do not modify files.'}]}})
    deadline = time.monotonic()+120
    while waiting:
        if time.monotonic() > deadline: raise TimeoutError('concurrent project prompts')
        msg = a.next(timeout=30)
        identity = msg.get('id')
        if identity in waiting:
            item = waiting.pop(identity)
            item['promptResult'] = msg
            item['nativeSummary'] = native_summary(item['sessionId'])
    for item in results['sessions']:
        output = ''.join(e.get('params', {}).get('update', {}).get('content', {}).get('text', '')
                         for e in a.events[start:] if e.get('params', {}).get('sessionId') == item['sessionId']
                         and e.get('params', {}).get('update', {}).get('sessionUpdate') == 'agent_message_chunk')
        item['output'] = output
        item['checks'] = {'nativeProjectPreserved': item['nativeSummary']['projectId'] == item['projectId'],
                          'workspaceReadCorrect': output.strip() == 'AGY_NATIVE_SCOPE_'+item['label'],
                          'completed': item['promptResult'].get('result', {}).get('stopReason') == 'end_turn'}
    results['processSnapshot'] = [line.strip() for line in subprocess.check_output(['ps', '-axo', 'pid=,ppid=,command='], text=True).splitlines()
                                  if line.strip().split(maxsplit=2)[0:1] == [str(a.process.pid)] or
                                  line.strip().split(maxsplit=2)[1:2] == [str(a.process.pid)]]
    results['allChecksPassed'] = all(all(x['checks'].values()) for x in results['sessions'])
finally:
    a.close()
    (root/'phase3-transcript.json').write_text(json.dumps(a.transcript, ensure_ascii=False, indent=2))
    (root/'phase3-result.json').write_text(json.dumps(results, ensure_ascii=False, indent=2))
print(json.dumps({**results, 'sessions': [{k:v for k,v in s.items() if k != 'resume'} for s in results['sessions']]}, ensure_ascii=False, indent=2))
