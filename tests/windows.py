"""Exercise an actual PE executable, with Git for Windows and local HTTP fixtures."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess as sp
import tempfile
import threading
import sys
import zipfile
from http.server import BaseHTTPRequestHandler, HTTPServer


sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'tools'))
from dev_archive import FILES, ROOT


def installed_executable(archive, app, dest):
    """Check exact payload and sidecar before running the installed copy."""
    release = 'goshcoder-' + (ROOT/'VERSION').read_text().strip() + '-dev-windows-amd64'
    if archive.name != release+'.zip':
        raise ValueError('Unexpected archive version or target')
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if archive.with_suffix('.zip.sha256').read_bytes() != (digest+'  '+archive.name+'\n').encode():
        raise ValueError('Windows archive checksum mismatch')
    expected = {release+'/'+('goshcoder.exe' if f=='goshcoder' else f):
                app if f=='goshcoder' else ROOT/f for f in FILES}
    with zipfile.ZipFile(archive) as z:
        if z.namelist()!=list(expected):
            raise ValueError('Unexpected Windows archive manifest')
        for name, source in expected.items():
            if z.read(name)!=source.read_bytes():
                raise ValueError('Windows archive content mismatch for '+name)
        z.extractall(dest)
    exe = dest/release/'goshcoder.exe'
    if exe.read_bytes()!=app.read_bytes():
        raise ValueError('Extracted executable differs from build')
    print('PASS Windows ZIP checksum, manifest and installed files', digest, flush=True)
    return exe


class LocalModel(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        model = req['model']
        body = req['messages'][-1]['content']
        self.server.calls.append((model, body))
        if len(self.server.calls) == 1:
            self.server.lock_test()
        if model == 'planner':
            answer = ('APPROVE' if 'Actual Git diff' in body else
                      'TASK Correct the retry limit and the user-facing message.')
        else:
            attempt = sum(m == 'worker' for m, _ in self.server.calls)
            answer = json.dumps({'settings.json':json.dumps({'retries': 1 if attempt == 1 else 3})+'\n',
                                 'notice.txt':'Try three times.\n'})
        raw = json.dumps(dict(model=model, choices=[
            dict(message=dict(content=answer), finish_reason='stop')],
            usage=dict(prompt_tokens=11, completion_tokens=3, total_tokens=14))).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


def exercise(options, server, root):
    project = root/'existing project'
    project.mkdir()
    work = root/'private workspace'
    app = [str(options.app.resolve())]
    if options.wine:
        app.insert(0, str(options.wine.resolve()))
        dest = 'C:/'+work.relative_to(options.drive.resolve()).as_posix()
    else:
        dest = work.as_posix()

    def cli(*args, cwd=work, expected=0, env=None):
        proc = sp.run([*app,*args], cwd=cwd, env=env, capture_output=True, timeout=240)
        out = proc.stdout.decode('utf-8')
        print(args[0], proc.returncode, out[:300], flush=True)
        if proc.returncode != expected:
            raise RuntimeError((args, proc.returncode, out[-1200:], proc.stderr[-500:]))
        return out

    def git(*args):
        return sp.check_output(['git','-c','core.autocrlf=false','-c','maintenance.auto=false',*args],cwd=project).strip()

    git('init','-q','-b','trunk')
    (project/'settings.json').write_bytes(b'{"retries":0}\n')
    (project/'AGENTS.md').write_bytes(b'Use integer retry limits.\n')
    git('add','.')
    git('-c','user.name=Fixture','-c','user.email=fixture@example.invalid','commit','-qm','baseline')
    base = git('rev-parse','HEAD')
    (project/'settings.json').write_bytes(b'not committed\n')
    (project/'scratch.txt').write_bytes(b'untouched\n')
    before = git('status','--porcelain')
    port = server.server_port
    assert 'GoshCoder' in cli('version',cwd=project)
    # Exercise the same workspacePath checks used when committing a wizard field.
    base_dir = dest.rsplit('/', 1)[0].replace('/', '\\')
    native = base_dir + r'\native path'
    objective = 'Check e\u0301 東京 🧪 “π” and "quoted text".'
    for target, code in [(base_dir + r'\existing project\inside', 1), (native, 0)]:
        cli('mission', target, 'trunk', objective,
            '@json-field settings.json retries 0', f'@openai-local planner {port}',
            f'@openai-local worker {port}', 'settings.json', cwd=project, expected=code)
    assert not (project/'inside').exists()
    assert (root/'native path'/'policy'/'objective').read_bytes() == objective.encode('utf-8')
    print('PASS UTF-8 objective via Windows command line', flush=True)
    assert (root/'native path'/'policy'/'verify').read_text() == '@json-field settings.json retries 0'
    cli('mission', dest, 'trunk', 'Set retries to 3 and add a short notice.',
        '@json-field settings.json retries 3', f'@openai-local planner {port}',
        f'@openai-local worker {port}', 'settings.json','notice.txt',cwd=project)
    (work/'policy'/'requests').write_bytes(b'6')
    (work/'policy'/'models').write_bytes(b'lead @openai-local planner\ncoder @openai-local worker\n')
    (work/'policy'/'single-task').touch()
    if options.wsl:
        (work/'policy'/'final').write_bytes(
            b"""python3 -B -c 'import json; assert json.load(open("settings.json"))["retries"]==3'""")
    else:
        if options.wine:
            (work/'policy'/'final').write_bytes(b"echo host-commands-disabled")
            assert 'WSL 2' in cli('setup',expected=1)
            assert not (work/'mission').exists()
        (work/'policy'/'final').write_bytes(b'@text notice.txt "Try three times.\\n"')
    (work/'policy'/'criteria').write_bytes(b'retry\tThree attempts\t@json-field settings.json retries 3')
    (work/'policy'/'files').write_bytes(b'settings.json\nSETTINGS.JSON\n')
    cli('doctor',expected=1)
    (work/'policy'/'files').write_bytes(b'settings.json\nnotice.txt\n')
    server.lock_test = lambda: cli('step', expected=3)
    cli('doctor')
    # Windows can list launchers without executing an unsupported adapter.
    launchers = root/'test clients'
    launchers.mkdir()
    (launchers/'muse.exe').write_bytes(options.app.read_bytes())
    for name in ('opencode.cmd', 'agy.bat'):
        (launchers/name).write_bytes(b'@echo called > called.txt\r\n')
    (launchers/'kimi.exe').mkdir()
    (work/'vibe.cmd').write_bytes(b'@echo called > called.txt\r\n')
    env = os.environ.copy()
    env['WINEPATH' if options.wine else 'PATH'] = '.;' + base_dir + r'\test clients'
    for args, code in [((), 0), (('probe', 'opencode'), 1)]:
        data = json.loads(cli('clients', *args, '--json', env=env, expected=code))
        clients = {item['command']: item for item in data['clients']}
        for name in ('opencode.cmd', 'agy.bat', 'muse.exe'):
            item = clients[name.split('.')[0]]
            assert item['installed'] and item['path'].endswith('/test clients/'+name), item
            assert not item['available'] and item['compatibility'] == 'unsupported-host'
        assert not clients['kimi']['installed'] and not clients['vibe']['installed']
    assert not (work/'called.txt').exists() and not server.calls
    print('PASS Windows PATH discovery without launching clients', flush=True)
    cli('setup')
    cli('step')
    cli('plan')
    cli('pause')
    cli('run', expected=9)
    paused = json.loads(cli('status', '--json'))
    assert paused['paused'] and paused['blocker'] == 'paused' and paused['phase'] == 'planned'
    cli('resume', expected=7)
    ready = json.loads(cli('status', '--json'))
    assert not ready['paused'] and ready['phase'] == 'planned'
    assert ready['event'] == paused['event'] and ready['requests'] == paused['requests'] == 1
    assert len(server.calls) == 1
    print('PASS pause, resume and authorization boundary', flush=True)
    cli('authorize')
    cli('run')
    state = json.loads(cli('status','--json'))
    assert state['phase']=='merged' and state['verificationCurrent'] and state['approvalCurrent']
    history = cli('history')
    assert 'verification-exit-1' in history
    assert 'sandbox=git-blob' in (work/'mission'/'test').read_text()
    assert [m for m,_ in server.calls]==['planner','worker','worker','planner']
    assert 'Actual Git diff' in server.calls[-1][1]
    assert json.loads(cli('usage','--json'))['knownTokens']==56
    branch = cli('export').strip()
    assert branch.startswith('refs/heads/goshcoder/')
    assert git('rev-parse',branch).decode()==state['head']
    assert git('rev-parse','HEAD')==base and git('status','--porcelain')==before
    assert (project/'scratch.txt').read_bytes()==b'untouched\n'
    assert (project/'settings.json').read_bytes()==b'not committed\n'
    assert json.loads(git('show',branch+':settings.json')) == {'retries':3}
    assert git('show',branch+':notice.txt')==b'Try three times.'
    print('PASS two-route PE mission, revision, verification, approval, accounting, guarded export')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--app', type=Path, default=Path('goshcoder.exe'))
    parser.add_argument('--archive', type=Path, help='Check the package and run its installed executable.')
    parser.add_argument('--wine', type=Path)
    parser.add_argument('--drive', type=Path)
    parser.add_argument('--wsl', action='store_true')
    args = parser.parse_args()
    if not __debug__:
        parser.error('Run with Python assertions enabled.')
    if args.wine and (not args.drive or args.wsl):
        parser.error('Emulation requires --drive and cannot exercise WSL.')
    if not args.wine and platform.system() != 'Windows':
        parser.error('Use a Windows host or specify Wine.')
    with HTTPServer(('127.0.0.1',0), LocalModel) as service, tempfile.TemporaryDirectory(
            dir=args.drive.resolve() if args.drive else None) as temp:
        if args.archive:
            args.app = installed_executable(args.archive, args.app, Path(temp)/'installed client')
        service.calls = []
        threading.Thread(target=service.serve_forever, daemon=True).start()
        try:
            exercise(args,service,Path(temp))
        finally:
            service.shutdown()
