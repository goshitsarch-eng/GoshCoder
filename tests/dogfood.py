"""Offline Linux acceptance. Exercise GoshCoder on a disposable copy of its packager."""
import hashlib
import http.server
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import threading
import time

APP = Path('goshcoder').resolve()
ROOT = Path(__file__).resolve().parents[1]
TOOL = 'tools/dev_archive.py'
TEST = 'tests/archive_digest.py'
GUIDE = 'tools/CHECKSUMS.md'
OBJECTIVE = ('Stream the release archive SHA-256 digest in bounded memory. Preserve the '
             'checksum sidecar format. Add regression coverage and document the memory bound.')
PLAN = 'TASK Change archive_digest and the sidecar writer together, add tests and a short guide.'
REVIEW = 'Missing documentation. Explain bounded memory in tools/CHECKSUMS.md.'
ORIGINAL = 'hashlib.sha256(path.read_bytes()).hexdigest()'

# The controller runs this fixed check even when the Coder changes its own test.
CHECK = r"""python3 -B - <<'CHECK'
import hashlib, pathlib, tempfile, tracemalloc
from unittest.mock import patch
from tools import dev_archive as package
assert hasattr(package, 'archive_digest'), 'archive digest helper missing'
with tempfile.TemporaryDirectory() as directory:
    root = pathlib.Path(directory)
    sample = root/'payload'
    payload = bytes(range(256)) * 16384 + b'odd-length tail'
    sample.write_bytes(payload)
    tracemalloc.start()
    computed = package.archive_digest(sample)
    peak = tracemalloc.get_traced_memory()[1]
    tracemalloc.stop()
    print('peak_bytes', peak)
    assert computed == hashlib.sha256(payload).hexdigest()
    assert peak < 1048576, 'digest exceeded 1 MiB'
    # Exercise the actual archive writer without shipping a running binary.
    version = (package.ROOT/'VERSION').read_text().strip()
    package.FILES = ('LICENSE', 'VERSION')
    with patch.object(package, 'target', return_value='test'), \
         patch.object(package.subprocess, 'check_output', return_value='GoshCoder '+version+'-dev'), \
         patch.object(package, 'archive_digest', wraps=package.archive_digest) as helper:
        archive = package.archive(root)
        helper.assert_called_once()
    expected = hashlib.sha256(archive.read_bytes()).hexdigest() + '  ' + archive.name + '\n'
    assert (root/(archive.name+'.sha256')).read_text() == expected
    print('sidecar verified')
CHECK
python3 -B -m tests.archive_digest"""
REGRESSION = '''import hashlib
import tempfile
from pathlib import Path
from tools.dev_archive import archive_digest

with tempfile.TemporaryDirectory() as directory:
    path = Path(directory)/'archive'
    for payload in (b'', b'abc', bytes(range(256))*4096 + b'last'):
        path.write_bytes(payload)
        assert archive_digest(path) == hashlib.sha256(payload).hexdigest()
'''


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def run(cwd, *args):
    result = subprocess.run(args, cwd=cwd, text=True, capture_output=True, timeout=60,
                            env={'PATH': '/usr/bin:/bin', 'GIT_CONFIG_NOSYSTEM': '1',
                                 'GIT_CONFIG_GLOBAL': '/dev/null'})
    require(result.returncode == 0, f'{args[0]} failed: {result.stdout} {result.stderr}')
    return result.stdout.strip()


def snapshot(dest):
    """Copy application sources only, including on CMake workers without .git."""
    dest.mkdir()
    for folder in ('tools', 'src', 'unit', 'tests'):
        shutil.copytree(ROOT/folder, dest/folder, symlinks=True,
                        ignore=shutil.ignore_patterns('__pycache__', '*.pyc'))
    for name in ('native.c', 'Makefile', 'VERSION', 'LICENSE', 'foundation.package', 'foundation.lock'):
        shutil.copyfile(ROOT/name, dest/name)
    run(dest, 'git', 'init', '-qb', 'packaging')
    run(dest, 'git', 'add', '.')
    run(dest, 'git', '-c', 'user.name=Fixture', '-c', 'user.email=fixture@localhost',
        'commit', '-qm', 'GoshCoder source snapshot')
    return run(dest, 'git', 'rev-parse', 'HEAD')


def answer(model, prompt, count):
    require(OBJECTIVE in prompt, 'lost original objective')
    if count == 1:
        require(model == 'lead' and 'archive digest helper missing' in prompt, 'baseline absent')
        return PLAN
    require(PLAN in prompt, 'lost accepted task')
    if model == 'coder':
        # Derive proposals from what the controller actually sent to the worker.
        original = json.loads(prompt.split('Current files (null means absent)\n', 1)[1].splitlines()[0])
        source = original[TOOL]
        require(ORIGINAL in source, 'update the exercise for changes to the packager')
        correction = prompt.partition('\nCorrection\n')[2]
        body = '    return ' + ORIGINAL
        if count > 2:
            if count == 3:
                require('AssertionError: digest exceeded 1 MiB' in correction, 'missing diagnostic')
            body = "    with path.open('rb') as stream:\n        return hashlib.file_digest(stream, 'sha256').hexdigest()"
        updated = source.replace(ORIGINAL, 'archive_digest(path)').replace(
            'def archive(directory):', 'def archive_digest(path):\n' + body + '\n\n\ndef archive(directory):')
        changes = {TOOL: updated, TEST: REGRESSION}
        if REVIEW in correction:
            changes[GUIDE] = '# Checksums\n\nThe digest uses a fixed 256 KiB read buffer on CPython.\n'
        return json.dumps(changes)
    evidence = prompt.split('\nEVIDENCE\n', 1)[1]
    require('exit=0' in evidence and 'sidecar verified' in evidence, 'missing test evidence')
    require(f'diff --git a/{TOOL}' in evidence and f'diff --git a/{TEST}' in evidence,
            'review lacks the implementation or tests')
    return 'APPROVE' if '+The digest uses a fixed 256 KiB' in evidence else REVIEW


def exercise(tmp):
    repo, work = tmp/'source', tmp/'private'
    base = snapshot(repo)
    original = (repo/TOOL).read_bytes()
    calls, errors = [], []

    class Handler(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            try:
                req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                model = req['model']
                calls.append(model)
                content = answer(model, req['messages'][1]['content'], len(calls))
                payload = dict(model=model, usage={'total_tokens': 10},
                               choices=[dict(message=dict(content=content), finish_reason='stop')])
                data = json.dumps(payload).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)
            except Exception as error:
                errors.append(str(error))
                self.send_error(422)

    with http.server.HTTPServer(('127.0.0.1', 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        try:
            run(repo, APP, 'mission', work, 'packaging', OBJECTIVE, CHECK,
                f'@openai-local lead {server.server_port}', f'@openai-local coder {server.server_port}',
                TOOL, TEST, GUIDE)
            (work/'policy/models').write_text('lead @openai-local lead\ncoder @openai-local coder\n')
            (work/'policy/finance').write_text('mission 9\nlead 2 6\ncoder 1 3\n')
            for command in ('setup', 'step', 'authorize', 'run'):
                run(work, APP, command)
        finally:
            server.shutdown()
            thread.join()
            require(not errors, errors)
    require(calls == ['lead', 'coder', 'coder', 'lead', 'coder', 'lead'], calls)
    status = json.loads(run(work, APP, 'status', '--json'))
    require(status['phase'] == 'merged' and status['approvalCurrent'] and status['verificationCurrent'],
            status)
    require(status['reservedMicrousd'] == 9 and status['requests'] == len(calls), status)
    history = run(work, APP, 'history')
    require('verification-exit-1' in history and 'review-rejected' in history, history)
    branch = run(work, APP, 'export').splitlines()[-1]
    require(run(repo, 'git', 'rev-parse', branch) == status['head'], 'export mismatch')
    require(run(repo, 'git', 'rev-parse', 'HEAD') == base and (repo/TOOL).read_bytes() == original,
            'source checkout changed')
    changed = run(repo, 'git', 'diff', '--name-only', base, branch).splitlines()
    require(set(changed) == {TOOL, TEST, GUIDE}, changed)
    peaks = [int(line.split()[1]) for report in (work/'mission').glob('report-*')
             for line in report.read_text().splitlines() if line.startswith('peak_bytes ')]
    require(len(peaks) == 3 and max(peaks) > 4194304 and min(peaks) < 1048576, peaks)
    return dict(models='two simulated', requests=len(calls), files=changed, events=status['event'],
                digest_before_bytes=max(peaks), digest_after_bytes=min(peaks))


if __name__ == '__main__':
    started = time.monotonic()
    before = hashlib.sha256(APP.read_bytes()).digest()
    with tempfile.TemporaryDirectory() as temporary:
        result = exercise(Path(temporary))
    require(before == hashlib.sha256(APP.read_bytes()).digest(), 'running build changed')
    result['seconds'] = round(time.monotonic()-started, 3)
    print(json.dumps(result))
