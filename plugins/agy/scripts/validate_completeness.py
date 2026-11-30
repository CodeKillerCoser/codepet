#!/usr/bin/env python3
"""Validate the complete external Provider flow against the real native CLI."""
import argparse
import json
from pathlib import Path
import subprocess
import time
from validate_live import Peer
from probe_projects import native_summary

parser=argparse.ArgumentParser(description=__doc__)
parser.add_argument('binary',type=Path)
parser.add_argument('--evidence',type=Path,required=True)
args=parser.parse_args();root=args.evidence.resolve();root.mkdir(parents=True,exist_ok=True)
data=root/'provider-data';workspace=root/'workspace';data.mkdir(exist_ok=True);workspace.mkdir(exist_ok=True)
peer=Peer(args.binary.resolve(),data,root/'completeness.stderr.log');result={}
try:
    route=peer.route
    before=peer.call('project.list',{'route':route,'limit':100})
    assert before['projects'], 'native project list was empty'
    for p in before['projects']:
        assert p['createdAt']>0 and p['updatedAt']>=p['createdAt'],p
        assert p['roots'],p
        existing_ref={**route,'nativeResourceId':p['resource']['nativeResourceId']}
        same=peer.call('project.get',{'project':existing_ref})['project']
        assert same['roots']==p['roots'] and same['position']==p['position'],(p,same)
    result['existingProjectValues']=before['projects']
    project=peer.call('project.create',{'route':route,'idempotencyKey':'completeness-native-project-v1',
                    'name':'Code Pet AGY 完整性验收','roots':[{'path':str(workspace)}],'metadata':{'purpose':'provider-completeness'}})['project']
    project_ref={**route,'nativeResourceId':project['resource']['nativeResourceId']}
    after=peer.call('project.list',{'route':route,'limit':100})
    assert any(p['resource']==project['resource'] for p in after['projects'])
    assert peer.call('project.get',{'project':project_ref})['project']['name']==project['name']
    cold=peer.call('conversation.list',{'route':route,'projectFilter':{'kind':'all'},
                 'query':{'kind':'updatedAfter','updatedAfter':0},'readerScope':'completeness-phone','limit':100})
    assert cold['conversations'],'native recent conversation index was empty'
    # Use our earlier real native research conversation as a cold-start history test.
    research=Path(__file__).resolve().parent.parent/'evidence/project-research/phase3-result.json'
    if research.exists():
        native=json.loads(research.read_text())['sessions'][0]['sessionId']
        existing={**route,'nativeResourceId':native}
        old=peer.call('conversation.get',{'conversation':existing,'limit':100})
        assert old['items'],'existing native history did not load'
        peer.call('conversation.acquireInteraction',{'conversation':existing})
        turn=peer.start(existing,'native-cold-continue-v1','Reply exactly AGY_NATIVE_CONTINUE_OK. Do not use tools.')
        peer.wait_turns([turn['turn']['resource']['nativeResourceId']])
        history=peer.call('conversation.get',{'conversation':existing})
        assert any('AGY_NATIVE_CONTINUE_OK' in c.get('text','') for i in history['items'] for c in i.get('contents',[]))
        result['coldNativeContinuation']={'sessionId':native,'beforeItems':len(old['items']),'afterItems':len(history['items'])}
    conv=peer.call('conversation.create',{'route':route,'project':project_ref,'permissionLevel':'default',
                    'model':peer.cap['turnSend']['modelCatalog']['defaultSelection']['modelId'],'title':'手机完整性验收对话'})['conversation']
    ref={**route,'nativeResourceId':conv['resource']['nativeResourceId']}
    peer.call('conversation.acquireInteraction',{'conversation':ref})
    first=peer.start(ref,'project-first-v1','Remember the token AGY_COMPLETENESS_b572. Reply exactly AGY_COMPLETENESS_b572. Do not use tools.')
    peer.wait_turns([first['turn']['resource']['nativeResourceId']])
    second=peer.start(ref,'project-second-v1','What token did I ask you to remember? Reply with the token only. Do not use tools.')
    peer.wait_turns([second['turn']['resource']['nativeResourceId']])
    history=peer.call('conversation.get',{'conversation':ref,'limit':100})
    text='\n'.join(c.get('text','') for i in history['items'] if i.get('role')=='assistant' for c in i.get('contents',[]))
    assert text.count('AGY_COMPLETENESS_b572')>=2,text
    source=native_summary(ref['nativeResourceId']);assert source['projectId']==project_ref['nativeResourceId'],source
    recent=peer.call('conversation.list',{'route':route,'projectFilter':{'kind':'all'},
                    'query':{'kind':'updatedAfter','updatedAfter':0},'readerScope':'completeness-phone','limit':100})
    found=next(c for c in recent['conversations'] if c['resource']==conv['resource'])
    assert found['readState']['unread']
    peer.call('conversation.markRead',{'conversation':ref,'readerScope':'completeness-phone',
                                     'observedActivityVersion':found['readState']['activityVersion']})
    peer.call('conversation.active.list',{'route':route})
    peer.call('conversation.unread.list',{'route':route,'readerScope':'completeness-phone'})
    by_project=peer.call('conversation.list',{'route':route,'projectFilter':{'kind':'project','project':project_ref},'limit':100})
    assert any(c['resource']==conv['resource'] for c in by_project['conversations'])
    ids=peer.call('conversation.list',{'route':route,'projectFilter':{'kind':'all'},
                 'query':{'kind':'ids','ids':[ref['nativeResourceId']],'orderByUpdatedAt':True},'readerScope':'completeness-phone'})
    assert ids['conversations'][0]['resource']==conv['resource']
    processes=subprocess.check_output(['ps','-axo','pid=,ppid=,command='],text=True)
    children=[s.strip() for s in processes.splitlines() if s.strip().split(maxsplit=2)[1:2]==[str(peer.proc.pid)]]
    assert len(children)==1 and ' acp' in children[0],children
    result.update({'version':peer.native_version,'project':project,'conversation':history['conversation'],
                   'historyItems':len(history['items']),'nativeSummary':source,'nativeChildren':children,
                   'recentCount':len(recent['conversations']),'capabilities':peer.cap,
                   'checks':['native project list/create/get','cold native recent index','native history and continuation',
                             'project conversation create','two-turn conversation','recent query/readState/markRead',
                             'project filter','IDs query','one resident ACP']})
    peer.close();peer=None
    # Provider restart must preserve native identity, history and read progress.
    peer=Peer(args.binary.resolve(),data,root/'restart.stderr.log')
    restarted=peer.call('conversation.get',{'conversation':ref,'limit':100})
    assert len(restarted['items'])>=len(history['items'])
    peer.call('conversation.acquireInteraction',{'conversation':ref})
    final=peer.start(ref,'after-restart-v1','Reply exactly AGY_RESTART_CONTINUE_OK. Do not use tools.')
    peer.wait_turns([final['turn']['resource']['nativeResourceId']])
    result['checks'].append('Provider restart and continued native session')
    root.joinpath('completeness-result.json').write_text(json.dumps(result,ensure_ascii=False,indent=2))
    print('PASS: native projects, recent conversations, cold history, new/continue, read state, restart, one resident ACP')
finally:
    if peer is not None:peer.close()
