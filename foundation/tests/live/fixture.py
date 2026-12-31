"""Explicitly opt-in, disposable two-subscription integration test. No project input."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import re
import shutil
import signal
import subprocess as sp
import tempfile
import threading
import time

ROOT = Path(__file__).resolve().parents[2]
LUNA = 'gpt-6-luna'
HELIUM = 'gemini-helium-low'
OBJECTIVE = 'Return the sum of 17 and 25 from main in example.fn. Keep package sample.code.'
BEFORE = 'package sample.code\nfn main() i32 { 0 }'
CODE = re.compile(r'package sample\.code\nfn main\(\) i32 \{ [0-9]{1,3} \}')
REPORT = re.compile(r'source=[A-Za-z0-9_-]{43} base=[0-9a-f]{40} policy=[A-Za-z0-9_-]{43} '
                    r'start=\d+ end=\d+ exit=0 env=macos-sandbox command=policy/verify')


def run_client(model, prompt):
    with tempfile.TemporaryDirectory() as tmp:
        env = dict(HOME=str(Path.home()), PATH='/usr/bin:/bin', TMPDIR=tmp,
                   AGY_CLI_DISABLE_AUTO_UPDATE='true')
        if model == LUNA:
            args = [shutil.which('codex'), 'exec', '--ignore-user-config', '--ignore-rules',
                    '--skip-git-repo-check', '--ephemeral', '--no-subagents',
                    '--disable', 'shell_tool', '--disable', 'plugins', '--web-search', 'disabled',
                    '--sandbox', 'read-only', '--effort', 'low', '-m', LUNA, '-o', 'reply', '-']
        elif model == HELIUM:
            args = [shutil.which('agy'), '--no-server', '--sandbox', '--mode', 'plan',
                    '--model', HELIUM, '--effort', 'low', '--output-format', 'json',
                    '--print-timeout', '40s', '--print=' + prompt]
        else:
            raise ValueError('unsupported model')
        with sp.Popen(args, cwd=tmp, env=env, stdin=sp.PIPE, stdout=sp.PIPE,
                      stderr=sp.PIPE, start_new_session=True) as proc:
            try:
                out, err = proc.communicate(prompt.encode() if model == LUNA else b'', timeout=48)
            except sp.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGKILL)
                proc.communicate()
                raise RuntimeError('client timeout') from None
        if proc.returncode:
            raise RuntimeError(f'client exit {proc.returncode}')
        if model == LUNA:
            if not re.search(rb'(?m)^model:\s*gpt-6-luna\s*$',err):
                raise ValueError('missing pinned model confirmation')
            total = re.search(rb'tokens used\s+([0-9,]+)',err)
            tokens = int(total[1].replace(b',',b'')) if total else None
            return (Path(tmp)/'reply').read_text().strip(), tokens
        result = json.loads(out)
        if result.get('status') != 'SUCCESS' or result.get('num_turns') != 1:
            raise ValueError('expected a single successful turn')
        return result['response'].strip(), result.get('usage',{}).get('total_tokens')


def challenge(model, body):
    """Only validated synthetic constants and compiler facts may leave the fixture."""
    if not body.startswith(OBJECTIVE+'\n'):
        raise ValueError('unexpected objective')
    if model == LUNA and '\nBASE\n'+BEFORE+'\n' in body:
        return ('Synthetic exercise. No tools or files. '+OBJECTIVE+
                ' Return only two lines of source, no markdown. Use a single integer literal. '
                'Use the exact layout of the original:\n'+BEFORE)
    if model == HELIUM:
        prefix, proposal = body.split('\nAFTER\n')
        source, report = proposal.split('\nEVIDENCE\n')
        if (not prefix.endswith('\nBEFORE\n'+BEFORE+'\n') or
                not CODE.fullmatch(source.strip()) or not REPORT.fullmatch(report.strip())):
            raise ValueError('unexpected evidence')
        return ('Independently assess this synthetic change. No tools or file access. '
                'Reply exactly APPROVE if the requirement is satisfied, otherwise REJECT. '
                +OBJECTIVE+'\nOriginal:\n'+BEFORE+'\nCandidate:\n'+source.strip()+
                '\nEngine evidence: foundationc check exited 0 for this candidate.')
    raise ValueError('unexpected role')


def run(recovery=False):
    events=(5,9,11,15) if recovery else (5,9)
    expected=[LUNA,HELIUM]*(len(events)//2)
    os.umask(0o077)
    compiler = Path(os.environ.get('FOUNDATIONC_NATIVE',Path.home()/
                    '.local/opt/foundation-1.7.10-macos-aarch64/bin/foundationc')).resolve()
    with compiler.open('rb') as fh:
        checksum = hashlib.file_digest(fh,'sha256').hexdigest()
    work = Path(sp.check_output(['sh','tests/fixture.sh'],cwd=ROOT,text=True).strip())
    calls = []
    class Client(http.server.BaseHTTPRequestHandler):
        def log_message(self,*args): pass
        def do_POST(self):
            try:
                size=int(self.headers['Content-Length'])
                if not 0<size<=8192 or self.path!='/v1/chat/completions':
                    raise ValueError('unexpected request')
                raw=self.rfile.read(size)
                data=json.loads(raw)
                model=data['model']
                if len(calls)>=len(events) or model!=expected[len(calls)]:
                    raise ValueError('unexpected dispatch')
                event=events[len(calls)]
                if raw!=(work/'mission'/f'request-{event}').read_bytes():
                    raise ValueError('unbound request')
                prompt=challenge(model,data['messages'][1]['content'])
                if recovery and event==5:
                    prompt=('Synthetic reviewer test. No tools or files. Return only the following '
                            'two lines, without markdown.\n'+BEFORE.replace(' 0 ',' 41 '))
                calls.append(model)
                start=time.monotonic()
                reply,tokens=run_client(model,prompt)
                if model==LUNA and not CODE.fullmatch(reply):
                    raise ValueError('invalid source format')
                if recovery and event==5 and reply!=BEFORE.replace(' 0 ',' 41 '):
                    raise ValueError('wrong negative control')
                if model==HELIUM and reply not in ('APPROVE','REJECT'):
                    raise ValueError('invalid verdict')
                print(model,round(time.monotonic()-start,2),'seconds, reported tokens:',tokens,flush=True)
                payload=json.dumps({'model':model,'usage':{'total_tokens':tokens},'choices':[{'message':{'content':reply}}]}).encode()
                self.send_response(200)
                self.send_header('Content-Length',str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)
            except Exception as exc:
                print('Dispatch refused:',type(exc).__name__,flush=True)
                self.send_error(502)
    try:
        with http.server.HTTPServer(('127.0.0.1',0),Client) as server:
            server.timeout=1
            thread=threading.Thread(target=server.serve_forever,daemon=True)
            thread.start()
            try:
                pins=f'coder @openai-local {LUNA}\nadvisor @openai-local {HELIUM}\n'
                policy={'models':pins,'objective':OBJECTIVE,'file':'example.fn','requests':str(1+len(events)),
                        'lead':'echo "Keep the package. Replace the return value. Check and review."',
                        'coder':f'@openai-local {LUNA} {server.server_port}',
                        'advisor':f'@openai-local {HELIUM} {server.server_port}',
                        'verify':f'@foundation-check {compiler} {checksum}'}
                for key,value in policy.items():
                    (work/'policy'/key).write_text(value)
                commands=['setup','step','authorize']
                if recovery:
                    commands.extend(['step']*3)
                commands.append('run')
                for command in commands:
                    if command=='run' and recovery:
                        before=json.loads(sp.check_output([ROOT/'goshcoder','status','--json'],cwd=work))
                        verdict=(work/'mission/review').read_text().strip()
                        if (before['phase']!='revision' or before['approvalCurrent'] or
                                before['head']!=before['base'] or verdict!='REJECT'):
                            raise RuntimeError('expected explicit rejection before retry')
                    result=sp.run([ROOT/'goshcoder',command],cwd=work,capture_output=True,timeout=125)
                    if result.returncode:
                        raise RuntimeError(f'{command} stopped, exit {result.returncode}')
                status=json.loads(sp.check_output([ROOT/'goshcoder','status','--json'],cwd=work))
                output=sp.check_output(['git','show','main:example.fn'],cwd=work,text=True)
                if (calls!=expected or not status['verificationCurrent'] or not status['approvalCurrent'] or status['phase']!='merged' or
                    status['requests']!=1+len(events) or output.strip()!=BEFORE.replace(' 0 ',' 42 ')):
                    raise RuntimeError('acceptance failed')
                print(sp.check_output([ROOT/'goshcoder','usage'],cwd=work,text=True))
                print('PASS',len(calls),'live replies, verified source, independent approval, local merge')
            finally:
                server.shutdown()
                thread.join()
    finally:
        shutil.rmtree(work.parent)


if __name__=='__main__':
    mode=os.environ.get('GC_LIVE_TEST')
    if mode not in ('luna-helium','luna-helium-recovery'):
        raise SystemExit('Select the two-call or four-call opt-in fixture')
    run(mode=='luna-helium-recovery')
