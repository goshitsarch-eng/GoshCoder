"""Run installed CLIs with synthetic replies, in a network namespace with only loopback."""
import argparse
import ctypes
import hashlib
import http.server
import json
from pathlib import Path
import shutil
import subprocess
import sys
import threading
import time


class Fixture(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        size = int(self.headers['Content-Length'])
        assert 0 < size < 1_048_576
        request = json.loads(self.rfile.read(size))
        if self.path == '/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse':
            assert all(tool == {'functionDeclarations': []} for tool in request.get('tools', []))
            prompt = str(request['contents'][-1])
            if 'Plan in' in prompt:
                answer = 'TASK Complete assignment'
                self.server.calls.append('plan')
            else:
                assert 'Review independently' in prompt
                answer = 'APPROVE'
                self.server.calls.append('review')
            content = dict(role='model', parts=[dict(text=answer)])
            usage = dict(promptTokenCount=123, candidatesTokenCount=5, totalTokenCount=128)
            response = dict(candidates=[dict(content=content, finishReason='STOP', index=0)],
                            usageMetadata=usage, modelVersion='gemini-2.5-pro', responseId='fixture')
            streaming = True
        else:
            assert self.path == '/v1/chat/completions' and request['model'] == 'worker'
            assert not request.get('tools') and 'replacement file' in str(request['messages'][-1])
            self.server.calls.append('code')
            streaming = request.get('stream', False)
            content = {'delta' if streaming else 'message':dict(role='assistant', content='42')}
            usage = dict(prompt_tokens=123, completion_tokens=5, total_tokens=128,
                         prompt_tokens_details=dict(cached_tokens=50),
                         completion_tokens_details=dict(reasoning_tokens=3))
            response = dict(id='chatcmpl-test', created=int(time.time()), model='worker', usage=usage,
                            object='chat.completion.chunk' if streaming else 'chat.completion',
                            choices=[dict(content, index=0, finish_reason='stop')])
        body = json.dumps(response)
        if streaming:
            body = 'data: '+body+'\n\n'
            if self.path == '/v1/chat/completions':
                body += 'data: [DONE]\n\n'
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream' if streaming else 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body.encode())


def mission(port):
    policy = Path('policy')
    (policy/'advisor').unlink()
    for client, path in [('copilot','/copilot'), ('gemini','/pkg/bundle/gemini.js'),
                         ('gemini-node','/node')]:
        with open(path,'rb') as binary:
            pin = hashlib.file_digest(binary, 'sha256').hexdigest()
        (policy/client).write_text(path+' '+pin)
    profile = Path('/tmp/.gemini')
    profile.mkdir()
    (profile/'settings.json').write_text(json.dumps(dict(
        security=dict(auth=dict(selectedType='gemini-api-key')), hooksConfig=dict(enabled=False))))
    # The offline Gemini CLI requires a non-empty placeholder to enter API mode.
    (profile/'.env').write_text(f'GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:{port}\n'
                                'GEMINI_API_KEY=UNAUTHENTICATED-LOCAL-FIXTURE\n')
    (policy/'gemini-home').write_text(str(profile))
    (policy/'copilot-local').write_text(str(port))
    (policy/'lead').write_text('@gemini-cli gemini-2.5-pro')
    (policy/'coder').write_text('@copilot worker')
    for client in ('gemini','copilot'):
        rows = subprocess.check_output(['/goshcoder','clients','probe',client,'--json'],timeout=90)
        row = next(x for x in json.loads(rows)['clients'] if x['command'] == client)
        print(client, row['version'], row['compatibility'], flush=True)
    for action in ('setup','step','authorize','run'):
        subprocess.run(['/goshcoder',action],check=True,timeout=270)
    usage = subprocess.check_output(['/goshcoder','usage'],text=True,timeout=20)
    print(usage)
    assert 'Known tokens 384' in usage
    assert subprocess.check_output(['git','show','main:solution.txt']).strip() == b'42'


def isolate():
    import provider_sandbox
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('gemini',type=Path,help='canonical path ending in bundle/gemini.js')
    parser.add_argument('node',type=Path,help='Node.js executable')
    parser.add_argument('copilot',type=Path,help='native Copilot CLI executable')
    args = parser.parse_args()
    gemini = args.gemini.resolve(strict=True)
    assert gemini.parts[-2:] == ('bundle','gemini.js')
    if ctypes.CDLL(None).prctl(36,1,0,0,0):
        raise RuntimeError('Cannot supervise sandbox helpers')
    root = Path(subprocess.check_output(['sh','tests/fixture.sh'],text=True).strip())
    command = ['/usr/bin/bwrap','--unshare-all','--die-with-parent','--ro-bind','/usr','/usr',
               '--symlink','usr/bin','/bin','--symlink','usr/lib','/lib','--symlink','usr/lib64',
               '/lib64','--proc','/proc','--dev','/dev','--tmpfs','/tmp','--bind',root,'/work',
               '--ro-bind',Path('goshcoder').resolve(),'/goshcoder','--ro-bind',Path(__file__).resolve(),
               '/fixture.py','--ro-bind',gemini.parent,'/pkg/bundle','--ro-bind',
               gemini.parent.parent/'package.json','/pkg/package.json','--ro-bind',
               args.node.resolve(),'/node','--ro-bind',args.copilot.resolve(),'/copilot',
               '--chdir','/work','--','/usr/bin/python3','/fixture.py']
    try:
        with subprocess.Popen(command,env={'PATH':'/usr/bin:/bin'},process_group=0) as child:
            code = child.wait()
        provider_sandbox._collect(child.pid)
        raise SystemExit(code)
    finally:
        shutil.rmtree(root.parent)


if __name__ == '__main__':
    if Path(__file__) != Path('/fixture.py'):
        isolate()
    else:
        with http.server.HTTPServer(('127.0.0.1',0),Fixture) as server:
            server.calls = []
            threading.Thread(target=server.serve_forever,daemon=True).start()
            mission(server.server_port)
            assert server.calls == ['plan','code','review']
            print('Verified external CLI contracts with three synthetic replies and zero tools.')
