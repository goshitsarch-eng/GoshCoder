"""Offline contract check for genuine headless clients on Linux. No accounts or host network."""
import argparse
import ctypes
import hashlib
import http.server
import json
from pathlib import Path
import shutil
import subprocess as sp
import sys
import threading
import time

LOCAL = ('agy', 'opencode', 'vibe', 'kimi', 'grok')
PROFILES = {'agy':'.gemini/antigravity-cli', 'kiro-cli':'.local/share/kiro-cli',
            'devin':'.local/share/devin', 'muse':'.config/muse'}
class Server(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_error(404)

    def do_POST(self):
        gemini = self.path.split('?')[0] == '/v1beta/models/gemini-3.1-pro-preview:streamGenerateContent'
        assert gemini or self.path == '/v1/chat/completions', self.path
        n = int(self.headers['Content-Length'])
        assert 0 < n < 1048576
        data = json.loads(self.rfile.read(n))
        if gemini:
            model = self.server.gemini_role
            message = str(data['contents'])
            tools = [f['name'] for group in data.get('tools', []) for f in group['functionDeclarations']]
        else:
            model = data['model']
            tools = [tool['function']['name'] for tool in data.get('tools') or []]
            message = str(data['messages'])
        if tools == ['session_title']:
            turn, answer = 'title', 'Test'
        elif 'Review independently' in message:
            turn, answer = 'review', 'APPROVE'
        elif 'Plan in' in message:
            turn, answer = 'plan', 'TASK Correct the value'
        elif self.server.structured:
            assert model == 'worker' and 'solution.txt' in message
            fmt=data['response_format']
            assert fmt['type']=='json_schema' and fmt['json_schema']['strict'] is True
            schema=fmt['json_schema']['schema']
            assert schema == dict(type='object',required=['solution.txt'],additionalProperties=False,
                                  properties={'solution.txt':dict(type='string')})
            turn, answer = 'code', json.dumps({'solution.txt':'42'})
        else:
            assert 'replacement file' in message
            turn, answer = 'code', '42'
        print('loopback', model, turn, tools, flush=True)
        self.server.calls.append((model, turn, tools))
        usage = dict(prompt_tokens=70, completion_tokens=5, total_tokens=75)
        base = dict(id='chatcmpl-test', model=model, created=int(time.time()))
        if self.server.fault == 'malformed':
            raw = b'broken'
            typ = 'text/event-stream'
        elif self.server.fault == 'limit':
            self.send_error(429)
            return
        elif gemini:
            result = dict(candidates=[dict(content=dict(role='model',parts=[dict(text=answer)]),
                finishReason='STOP',index=0)],usageMetadata=dict(promptTokenCount=70,
                candidatesTokenCount=5,totalTokenCount=75),modelVersion='gemini-3.1-pro')
            raw = ('data: '+json.dumps(result)+'\n\n').encode()
            typ = 'text/event-stream'
        elif data.get('stream'):
            rows = [{'choices':[dict(index=0, delta=dict(role='assistant', content=answer),
                                    finish_reason=None)]},
                    {'choices':[dict(index=0, delta={}, finish_reason='stop')]},
                    {'choices':[], 'usage':usage}]
            frames = [json.dumps(dict(base, object='chat.completion.chunk', **row)) for row in rows]
            raw = ''.join('data: '+row+'\n\n' for row in [*frames, '[DONE]']).encode()
            typ = 'text/event-stream'
        else:
            msg = dict(index=0,message=dict(role='assistant',content=answer),finish_reason='stop')
            raw = json.dumps(dict(base,object='chat.completion',choices=[msg],usage=usage)).encode()
            typ = 'application/json'
        self.send_response(200)
        self.send_header('Content-Type',typ)
        self.send_header('Content-Length',str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def exercise(routes, port, fault):
    policy = Path('policy')
    (policy/'advisor').unlink()
    if server.structured:
        (policy/'structured').touch()
        (policy/'files').write_text('solution.txt')
        (policy/'verify').write_text('grep -qx 42 solution.txt')
    for i,(name,binary) in enumerate(routes):
        with open(binary,'rb') as f:
            pin = hashlib.file_digest(f,'sha256').hexdigest()
        (policy/name).write_text(binary+' '+pin)
        model = 'planner' if i == 0 else 'worker'
        if name in LOCAL and (len(routes)==2 or fault):
            if name == 'agy':
                model = 'gemini-3.1-pro'
            (policy/(name+'-local')).write_text(str(port))
            if name == 'opencode':
                model = 'local/'+model
        else:
            profile = Path('/tmp/profile')/PROFILES[name]
            profile.mkdir(parents=True)
            (policy/(name+'-home')).write_text(str(profile))
        (policy/('lead' if i==0 else 'coder')).write_text('@'+name+' '+model)
        probe=sp.run(['/goshcoder','clients','probe',name,'--json'],capture_output=True,timeout=75)
        row=next(x for x in json.loads(probe.stdout)['clients'] if x['command']==name)
        print(name,row['version'],row['compatibility'],flush=True)
        assert row['compatibility']=='flags-advertised' and probe.returncode==0
        assert row['authentication']=='unknown' and row['continuation']=='fresh-session'
        assert row['input']==('prompt-file' if name in ('muse','grok') else
                              'stdin-jsonl' if name=='agy' else 'stdin')
        assert row['responseFormat']=={'devin':'text','kiro-cli':'text','grok':'json',
                                      'vibe':'jsonl+export'}.get(name,'jsonl')
        if name in ('muse','grok'):
            assert row['structured']=='advertised'
        if name=='agy':
            assert row['vendorSchemaFlag']=='--json-schema' and row['structured']=='disabled'
    def run(action):
        return sp.run(['/goshcoder',action],timeout=195)
    run('setup').check_returncode()
    step=sp.run(['/goshcoder','step'],capture_output=True,timeout=195,text=True)
    print(step.stdout,step.stderr,flush=True)
    if len(routes)==1:
        state=json.loads(sp.check_output(['/goshcoder','status','--json']))
        assert state['phase']=='blocked' and state['requests']==1 and state['base']==state['head']
        assert not Path('mission/output-2').read_text()
        if fault:
            assert len(server.calls)==1,server.calls
            print('PASS single provider call on',fault,routes[0][0])
        else:
            assert 'Check vendor sign-in' in step.stdout,step
            print('PASS rejected empty account',routes[0][0])
        return
    step.check_returncode()
    for action in ['authorize','run']:
        run(action).check_returncode()
    state=json.loads(sp.check_output(['/goshcoder','status','--json']))
    assert state['phase']=='merged' and state['verificationCurrent'] and state['approvalCurrent']
    assert state['requests']==3 and sp.check_output(['git','show','main:solution.txt']).strip()==b'42'
    expected=[routes[0][0],routes[1][0],routes[0][0]]
    usage=json.loads(sp.check_output(['/goshcoder','usage','--json']))
    assert [row['adapter'] for row in usage['events']]==['@'+name for name in expected]
    missing=sum(name in ('kimi','grok') for name in expected)
    assert usage['missingReports']==missing and usage['knownTokens']==75*(3-missing),usage
    print('PASS packaged clients, synthetic provider',usage['knownTokens'],'known tokens,',missing,'unreported')


def isolate():
    import provider_sandbox
    parser=argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--app',type=Path,default=Path('goshcoder'))
    parser.add_argument('--structured',action='store_true')
    parser.add_argument('--fault', choices=('malformed','limit'), default='')
    parser.add_argument('routes',nargs='+',metavar='CLIENT=/absolute/path')
    opts=parser.parse_args()
    names=[r.split('=')[0] for r in opts.routes]
    if opts.structured and (len(names)!=2 or names[1]!='grok'):
        parser.error('Use a local lead and Grok coder for --structured.')
    if opts.fault:
        if names != ['opencode']:
            parser.error('Use a single opencode route for faults.')
    elif not (len(names)==1 and names[0] in PROFILES or len(set(names))==len(names)==2 and
            all(n in LOCAL for n in names)):
        parser.error('Specify two distinct local clients, or one empty-profile client.')
    assert ctypes.CDLL(None).prctl(36,1,0,0,0)==0
    root=Path(sp.check_output(['sh','tests/fixture.sh'],text=True).strip())
    try:
        cmd=['/usr/bin/bwrap','--unshare-all','--die-with-parent','--ro-bind','/usr','/usr',
             '--ro-bind','/etc/ssl/certs','/etc/ssl/certs',
             '--symlink','usr/bin','/bin','--symlink','usr/lib','/lib','--symlink','usr/lib64',
             '/lib64','--proc','/proc','--dev','/dev','--tmpfs','/tmp','--bind',root,'/work',
             '--ro-bind',opts.app.resolve(),'/goshcoder','--ro-bind',Path(__file__).resolve(),
             '/contract.py','--chdir','/work']
        routes=[]
        for arg in opts.routes:
            name,path=arg.split('=',1)
            exe=Path(path).resolve(strict=True)
            if name=='vibe' and (exe.parent.parent/'pyvenv.cfg').exists():
                mount=exe.parent.parent
                cmd+=['--ro-bind',mount,mount]
                if mount.parts[-5:] == ('.local', 'share', 'uv', 'tools', 'mistral-vibe'):
                    interpreter = (mount/'bin/python').resolve(strict=True)
                    runtime = interpreter.parent.parent
                    if (runtime.parent == mount.parent.parent/'python' and
                            runtime.name.startswith('cpython-') and interpreter.parent.name == 'bin'
                            and interpreter.name.startswith('python3.')):
                        cmd+=['--ro-bind',runtime,runtime]
                path=str(exe)
            else:
                path='/bin-'+name
                cmd+=['--ro-bind',exe,path]
            routes.append([name,path])
        cmd+=['--','/usr/bin/python3','/contract.py',json.dumps(routes),opts.fault,str(int(opts.structured))]
        with sp.Popen(cmd,env={'PATH':'/usr/bin:/bin'},process_group=0) as proc:
            rc=proc.wait()
        provider_sandbox._collect(proc.pid)
        raise SystemExit(rc)
    finally:
        shutil.rmtree(root.parent)


if __name__=='__main__':
    if not __debug__:
        raise SystemExit('Enable Python assertions')
    if Path(__file__)!=Path('/contract.py'):
        isolate()
    routes=json.loads(sys.argv[1])
    with http.server.ThreadingHTTPServer(('127.0.0.1',0),Server) as server:
        server.calls=[]
        server.fault=sys.argv[2]
        server.structured=bool(int(sys.argv[3]))
        server.gemini_role='planner' if routes[0][0]=='agy' else 'worker'
        threading.Thread(target=server.serve_forever,daemon=True).start()
        exercise(routes,server.server_port,server.fault)
        if len(routes)==2:
            assert [(m,t) for m,t,_ in server.calls if t!='title']==[
                ('planner','plan'),('worker','code'),('planner','review')]
            assert [m for m,t,_ in server.calls if t=='title']==[
                m for m,i in [('planner',0),('worker',1),('planner',0)] if routes[i][0]=='grok']
            for m,t,tools in server.calls:
                if t!='title' and routes[0 if m=='planner' else 1][0] not in ('vibe','agy'):
                    assert not tools
