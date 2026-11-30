#!/usr/bin/env python3
"""Probe a combined native project + zero-turn conversation bootstrap."""
import argparse
import json
from pathlib import Path
import subprocess
import time
from probe_projects import ACP, AGY, native_summary, read_project_records

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--evidence', type=Path, required=True)
args = parser.parse_args();root=args.evidence.resolve()
workspace=root/'workspaces/native-bootstrap';workspace.mkdir(parents=True,exist_ok=True)
results={}
a=ACP(root)
try:
    before=read_project_records()
    command=[AGY,'--new-project','--input-format','stream-json','--output-format','stream-json']
    started=time.monotonic()
    helper=subprocess.run(command,input='',capture_output=True,text=True,cwd=workspace,timeout=30)
    duration=time.monotonic()-started
    output=[json.loads(line) for line in helper.stdout.splitlines()]
    init=next(event for event in output if event.get('event')=='init')
    sid=init['conversation_id'];summary=native_summary(sid)
    after=read_project_records();created={k:v for k,v in after.items() if k not in before}
    resumed=a.call('session/resume',{'sessionId':sid,'cwd':str(workspace),'mcpServers':[]})
    results={'command':command,'stdin':'EOF with zero user prompts','helperReturncode':helper.returncode,
             'helperDurationSeconds':round(duration,3),'outputEvents':[e.get('event')for e in output],
             'sessionId':sid,'nativeSummary':summary,'createdProjects':created,
             'resumedSessionId':resumed.get('sessionId',sid),'acpPID':a.process.pid,
             'checks':{'helperExited':helper.returncode==0,'zeroTurns':summary['stepCount']==0,
                       'noModelResultEvent':all(e.get('event')=='init'for e in output),
                       'realProjectCreated':len(created)==1 and summary['projectId']in created,
                       'sameSessionResumed':resumed.get('sessionId',sid)==sid}}
    results['processSnapshot']=[line.strip()for line in subprocess.check_output(['ps','-axo','pid=,ppid=,command='],text=True).splitlines()
                               if line.strip().split(maxsplit=2)[0:1]==[str(a.process.pid)]or
                               line.strip().split(maxsplit=2)[1:2]==[str(a.process.pid)]]
    a.call('session/close',{'sessionId':sid})
finally:
    a.close()
    (root/'phase4-transcript.json').write_text(json.dumps(a.transcript,ensure_ascii=False,indent=2))
    (root/'phase4-result.json').write_text(json.dumps(results,ensure_ascii=False,indent=2))
print(json.dumps(results,ensure_ascii=False,indent=2))
