#!/usr/bin/env python3
"""Probe native project-bound conversations in one shared ACP process."""
import argparse
import json
from pathlib import Path
import subprocess
from probe_projects import ACP, AGY, native_summary, read_project_records

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--evidence', type=Path, required=True)
args = parser.parse_args();root = args.evidence.resolve()
phase1 = json.loads((root/'phase1-result.json').read_text())
project_a = next(iter(phase1['newProjectHelper']['createdProjects']))
results = {'projectA': project_a, 'cases': {}}
a = ACP(root)
try:
    results['acpPID'] = a.process.pid
    # Does cwd alone discover an existing real project?
    case = a.call('session/new', {'cwd': str(root/'workspaces/a'), 'mcpServers': []})
    sid = case['sessionId'];a.call('session/set_model', {'sessionId': sid, 'modelId': 'gemini-3.8-flash-medium'})
    results['cases']['cwd-existing-project'] = a.prompt(sid, 'Reply exactly AGY_CWD_EXISTING_PROJECT. Do not use tools.')
    # Metadata field probes are deliberately marked experimental, not API contracts.
    for label, extra in [
        ('top-level-projectId', {'projectId': project_a}),
        ('meta-antigravity-projectId', {'_meta': {'antigravity': {'projectId': project_a}}}),
    ]:
        native = a.call('session/new', {'cwd': str(root/'workspaces/launch'), 'mcpServers': [], **extra})
        sid = native['sessionId'];a.call('session/set_model', {'sessionId': sid, 'modelId': 'gemini-3.8-flash-medium'})
        results['cases'][label] = a.prompt(sid, 'Reply exactly AGY_PROJECT_FIELD_PROBE. Do not use tools.')
        results['cases'][label]['requestedProjectId'] = project_a
    before = read_project_records()
    helper = subprocess.run([AGY, '--new-project', '-p', '/help', '--output-format', 'json'],
                            cwd=root/'workspaces/b', stdin=subprocess.DEVNULL,
                            capture_output=True, text=True, timeout=50)
    if helper.returncode != 0: raise RuntimeError(helper.stderr)
    after = read_project_records();created = {k:v for k,v in after.items() if k not in before}
    if len(created) != 1: raise RuntimeError(f'Unexpected project changes: {created}')
    project_b = next(iter(created));results['projectB'] = project_b;results['createdProjectB'] = created
    results['boundConversations'] = []
    for name, project, directory in [('A', project_a, 'a'), ('B', project_b, 'b')]:
        helper = subprocess.run([AGY, '--project='+project, '-p', 'Reply exactly AGY_NATIVE_PROJECT_'+name+'. Do not use tools.',
                                 '--model', 'gemini-3.8-flash-medium', '--output-format', 'json'],
                                cwd=root/'workspaces'/directory, stdin=subprocess.DEVNULL,
                                capture_output=True, text=True, timeout=110)
        (root/f'native-project-{name}.stdout.json').write_text(helper.stdout)
        (root/f'native-project-{name}.stderr.log').write_text(helper.stderr)
        if helper.returncode != 0: raise RuntimeError(f'Native project {name} failed: {helper.stderr}')
        output = json.loads(helper.stdout);sid = output['conversation_id']
        item = {'projectId': project, 'sessionId': sid, 'beforeResume': native_summary(sid)}
        a.call('session/resume', {'sessionId': sid, 'cwd': str(root/'workspaces'/directory), 'mcpServers': []})
        a.call('session/set_model', {'sessionId': sid, 'modelId': 'gemini-3.8-flash-medium'})
        item['afterResumeTurn'] = a.prompt(sid, 'Reply exactly AGY_RESUMED_PROJECT_'+name+'. Do not use tools.')
        results['boundConversations'].append(item)
    # Confirm switching between loaded sessions does not make the last project win.
    first = results['boundConversations'][0]
    results['firstProjectAgain'] = a.prompt(first['sessionId'], 'Reply exactly AGY_PROJECT_A_AGAIN. Do not use tools.')
    results['processSnapshot'] = [line.strip() for line in subprocess.check_output(['ps', '-axo', 'pid=,ppid=,command='], text=True).splitlines()
                                  if line.strip().split(maxsplit=2)[0:1] == [str(a.process.pid)] or
                                  line.strip().split(maxsplit=2)[1:2] == [str(a.process.pid)]]
finally:
    a.close()
    (root/'phase2-transcript.json').write_text(json.dumps(a.transcript, ensure_ascii=False, indent=2))
    (root/'phase2-result.json').write_text(json.dumps(results, ensure_ascii=False, indent=2))
print(json.dumps(results, ensure_ascii=False, indent=2))
