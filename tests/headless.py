"""Controlled headless clients. Real Linux sandbox, dispatch, accounting and Git workflow."""

import hashlib
import json
import os
import platform
import subprocess as sp
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest.mock import patch

import integration

# The pinned scripts are complete executable fixtures, including their private
# configuration. They never search PATH for an actual vendor installation.
CLIENTS = {
    'muse': (
        '.config/muse',
        'Muse Code 1.5.5',
        (
            '--json --prompt-file --permission-profile --preset --model --max-model-steps '
            '--disable-shell --disable-write --disable-web-tools --disable-reminders '
            '--disable-request-user-input --no-foreign-personal-context --no-session-log'
        ),
    ),
    'agy': (
        '.gemini/antigravity-cli',
        '1.6.7',
        (
            '--sandbox --no-server --disable-slash-commands --model --settings --print '
            '--print-timeout --input-format --output-format'
        ),
    ),
    'opencode': ('.local/share/opencode', '1.19.6', '--format --title --model --pure'),
    'kimi': ('.kimi-code', '2.12.0', '--model --prompt --stdin --output-format --agent-file'),
    'vibe': (
        '.vibe',
        'vibe 3.2.10',
        '--prompt --output --model --max-turns --approval-policy --disabled-tools --time-limit --output-dir',
    ),
    'kiro-cli': (
        '.local/share/kiro-cli',
        'kiro-cli 3.14.0',
        '--v3 --no-interactive --trust-tools --agent --model --output-format',
    ),
    'devin': (
        '.local/share/devin',
        'devin 3000.18.13 (ff4183aacc5a)',
        '--model --permission-mode --respect-workspace-trust --process-model --config --verbosity --print',
    ),
    'grok': (
        '.grok',
        'grok 1.0.122 (6601fc1d2a9d)',
        (
            '--model --max-turns --output-format --no-subagents --no-memory '
            '--disable-web-search --tools --disallowed-tools --permission-mode --verbatim --prompt-file'
        ),
    ),
}
PROGRAM = Path(__file__).with_name('headless_fixture.py').read_text()
TOKENS = {'muse': 75, 'agy': 75, 'opencode': 75, 'vibe': 26}


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        n = int(self.headers['Content-Length'])
        assert 0 < n <= 1048576
        assert 'Authorization' not in self.headers
        packet = json.loads(self.rfile.read(n))
        self.server.calls.append((self.path, packet['model'], packet['stream']))
        if self.server.stall:
            self.server.started.set()
            self.server.release.wait(timeout=45)
            return
        rows = [
            {
                'choices': [
                    {'index': 0, 'delta': {'role': 'assistant', 'content': '42'}, 'finish_reason': None}
                ]
            },
            {'choices': [{'index': 0, 'delta': {}, 'finish_reason': 'stop'}]},
            {'choices': [], 'usage': {'prompt_tokens': 70, 'completion_tokens': 5, 'total_tokens': 75}},
        ]
        base = {'id': 'fixture', 'model': 'worker', 'object': 'chat.completion.chunk', 'created': 12345}
        chunks = [json.dumps(dict(base, **row)) for row in rows] + ['[DONE]']
        data = ''.join('data: ' + chunk + '\n\n' for chunk in chunks).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'text/event-stream')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


@unittest.skipUnless(platform.system() == 'Linux', 'requires Linux bubblewrap')
class Headless(unittest.TestCase):
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged
    start = integration.Mission.start

    def setUp(self):
        integration.Mission.setUp(self)
        self.policy = self.root / 'policy'
        fake = patch.dict(os.environ, GOSH_SECRET='private-sentinel')
        fake.start()
        self.addCleanup(fake.stop)

    def call(self, command, ok=True):
        r = sp.run(
            [integration.APP, *command.split()],
            check=False,
            cwd=self.root,
            text=True,
            capture_output=True,
            timeout=45,
        )
        self.assertGreaterEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.returncode == 0, ok, (command, r.stdout, r.stderr))
        for marker in ['private-sentinel', 'PRIVATE_FAILURE', 'PRIVATE_PARTIAL']:
            self.assertNotIn(marker, r.stdout + r.stderr)
        return r.stdout

    def install(self, name, mode='ok'):
        profile, version, flags = CLIENTS[name]
        model = 'local/worker' if name == 'opencode' else 'worker'
        if mode == 'flag':
            flags = flags.replace('--model', '--model-old')
        folder = self.root.parent
        self.home = folder / profile
        self.home.mkdir(parents=True)
        (self.home / 'marker').write_text('private fixture')
        if name == 'opencode':
            self.server = ThreadingHTTPServer(('127.0.0.1', 0), Provider)
            self.server.calls = []
            self.server.stall = mode == 'stall'
            self.server.started = threading.Event()
            self.server.release = threading.Event()
            self.addCleanup(self.server.server_close)
            self.addCleanup(self.server.shutdown)
            self.addCleanup(self.server.release.set)
            threading.Thread(target=self.server.serve_forever, args=(0.02,), daemon=True).start()
            (self.policy / 'opencode-local').write_text(str(self.server.server_port))
        else:
            (self.policy / (name + '-home')).write_text(str(self.home))
        args = (name, model, mode, profile, str(self.root), version, flags)
        self.binary = folder / name
        self.binary.write_text('#!/usr/bin/python3\n' + PROGRAM + f'\nmain(*{args!r})\n')
        self.binary.chmod(0o700)
        pin = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        (self.policy / name).write_text(f'{self.binary} {pin}')
        self.route = f'@{name} {model}'
        (self.policy / 'coder').write_text(self.route)
        (self.policy / 'finance').write_text(
            'mission 400\nlead 100 100\ncoder 100 200\nadvisor 100 100\n'
            'tokens 100 400\nrate.coder 1000 1000\n'
        )
        return self.route

    def private(self, name):
        self.assertEqual((self.home / 'marker').read_text(), 'private fixture')
        self.assertFalse((self.home / 'new').exists())
        if name == 'opencode':
            self.assertEqual(self.server.calls, [('/v1/chat/completions', 'worker', True)])

    def success(self, name):
        self.install(name)
        report = json.loads(self.call(f'clients probe {name} --json'))
        info = next(row for row in report['clients'] if row['command'] == name)
        self.assertEqual(info['compatibility'], 'flags-advertised')
        self.assertEqual(info['authentication'], 'unknown')
        self.assertEqual(info['cancellation'], 'controller-abort')
        self.assertEqual(info['continuation'], 'fresh-session')
        self.start()
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        status = json.loads(self.call('status --json'))
        self.assertEqual(status['phase'], 'merged')
        self.assertTrue(status['approvalCurrent'] and status['verificationCurrent'])
        self.assertEqual(status['requests'], 3)
        event = json.loads(self.call('usage --json'))['events'][1]
        self.assertEqual(event['adapter'], '@' + name)
        self.assertEqual(event['route']['model'], self.route.split()[1])
        self.assertEqual(event['reportedTokens'], TOKENS.get(name))
        self.assertEqual(event['estimatedMicrousd'], TOKENS.get(name))
        self.assertEqual(event['reservedMicrousd'], 100)
        self.assertIsNone(event['actualMicrousd'])
        self.private(name)

    def rejected(self, name, mode):
        self.install(name, mode)
        self.start()
        output = self.call('step')
        message = {
            'error': 'exited 7',
            'large': 'oversized client output',
            'stderr': 'oversized diagnostics',
        }.get(mode, 'Rejected invalid')
        if mode == 'empty':
            message = '@grok failed'
        if mode == 'utf8':
            message = 'Invalid or oversized client output'
        if name == 'kiro-cli' and mode == 'identity':
            message = 'Kiro issued a warning'
        if mode.startswith('relay_'):
            # Even a successful exit and valid transcript cannot replace the HTTP witness.
            message = 'OpenCode did not complete exactly one valid local request'
            self.assertNotIn('Installed command exited', output)
            self.assertGreater(int((self.m / 'client-bytes-5').read_text()), 0)
        self.assertIn(message, output)
        self.assertEqual(json.loads(self.call('status --json'))['phase'], 'revision')
        self.assertEqual((self.m / 'output-5').read_bytes(), b'')
        self.assertFalse((self.m / 'source').exists())
        event = json.loads(self.call('usage --json'))['events'][1]
        self.assertEqual(event['reservedMicrousd'], 100)
        if mode in ('relay_model', 'relay_missing', 'relay_path'):
            self.assertEqual(self.server.calls, [])
        else:
            self.private(name)
        self.unchanged()

    def test_vibe_managed_python_is_scoped(self):
        home = self.root.parent/'mock-home'
        uv = home/'.local/share/uv'
        tool = uv/'tools/mistral-vibe'
        runtime = uv/'python/cpython-3.13.18-linux-aarch64-gnu'
        for folder in (tool, runtime, uv/'python/unrelated'):
            (folder/'bin').mkdir(parents=True)
        (tool/'pyvenv.cfg').write_text('home = ' + str(runtime/'bin'))
        python = runtime/'bin/python3.13'
        python.write_text('#!/bin/sh\nexit 1\n')
        python.chmod(0o700)
        (tool/'bin/python').symlink_to(python)
        exe = tool/'bin/vibe'
        exe.write_text(f'''#!/bin/sh
test -x "{python}" || exit 1
test ! -e "{uv}/python/unrelated" || exit 2
case "$1" in
    --version) echo 'vibe 3.2.10' ;;
    --help) echo '{CLIENTS["vibe"][2]}' ;;
    *) exit 3 ;;
esac
''')
        exe.chmod(0o700)
        with patch.dict(os.environ, HOME=str(home), PATH='/usr/bin'):
            self.call('clients pin vibe')
            self.assertIn(str(exe), (self.policy/'vibe').read_text())
            self.assertIn('flags-advertised', self.call('clients probe vibe'))
            (self.policy/'repository').write_text(str(runtime/'project'))
            self.assertIn('probe-failed', self.call('clients probe vibe', False))
            (self.policy/'repository').unlink()
            (tool/'bin/python').unlink()
            (tool/'bin/python').symlink_to(uv/'python/unrelated/bin/python3.13')
            self.assertIn('probe-failed', self.call('clients probe vibe', False))

    def test_muse_grok_vibe_smoke_commands(self):
        for name in ('muse', 'grok', 'vibe'):
            with self.subTest(name=name):
                self.install(name, 'smoke')
                (self.policy/name).unlink()
                with patch.dict(os.environ, PATH=str(self.binary.parent)):
                    self.call(f'clients pin {name}')
                self.assertIn('flags-advertised', self.call(f'clients probe {name}'))
                text = self.call(f'clients test {name} worker --live')
                self.assertIn('Received 42', text)
                self.assertIn('Reported tokens ' + str(TOKENS.get(name, 'unknown')), text)
                self.assertFalse(self.m.exists())
                self.private(name)

    def test_opencode_standalone_profile(self):
        model = 'openrouter/amazon/ergo-1.0'
        self.install('opencode')
        (self.policy/'opencode-local').unlink()
        (self.policy/'opencode-home').write_text(str(self.home))
        (self.policy/'coder').write_text('@opencode ' + model)
        program = r'''
if sys.argv[-1] == '--version':
    print('opencode v2.6.7')
elif sys.argv[-1] == '--help':
    print('--model, -m --title --standalone --format')
else:
    assert '--standalone' in sys.argv and '--pure' not in sys.argv
    assert sys.argv[sys.argv.index('--model') + 1] == 'openrouter/amazon/ergo-1.0'
    assert os.environ['OPENCODE_DISABLE_PROJECT_CONFIG'] == '1'
    assert os.environ['OPENCODE_DISABLE_DEFAULT_PLUGINS'] == '1'
    config = json.loads(os.environ['OPENCODE_CONFIG_CONTENT'])
    assert config['enabled_providers'] == ['openrouter']
    assert config['agent']['build']['steps'] == 1 and config['permission'] == {'*': 'deny'}
    profile = Path.home()/'.local/share/opencode'
    assert (profile/'marker').read_text() == 'private fixture'
    (profile/'marker').write_text('temporary')
    prompt = sys.stdin.read()
    assert 'Do not use tools.' in prompt
    rows = frames('opencode', 'openrouter/amazon/ergo-1.0', '42')
    tokens = rows[-1]['part']['tokens']
    del tokens['total']
    tokens['reasoning'] = 3
    for row in rows:
        print(json.dumps(row))
'''
        self.binary.write_text('#!/usr/bin/python3\n' + PROGRAM + program)
        pin = hashlib.sha256(self.binary.read_bytes()).hexdigest()
        (self.policy/'opencode').write_text(f'{self.binary} {pin}')
        response = self.call(f'clients test opencode {model} --live')
        self.assertIn('Reported tokens 78', response)
        self.assertFalse(self.m.exists())
        self.start()
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        self.assertEqual((self.home/'marker').read_text(), 'private fixture')
        self.assertEqual(self.server.calls, [])
        event = json.loads(self.call('usage --json'))['events'][1]
        self.assertEqual(event['reportedTokens'], 78)
        self.assertEqual(event['route']['model'], model)

    def test_openrouter_refuses_legacy_opencode(self):
        self.install('opencode')
        (self.policy/'opencode-local').unlink()
        (self.policy/'opencode-home').write_text(str(self.home))
        result = self.call('clients test opencode openrouter/amazon/ergo-1.0 --live', False)
        self.assertIn('requires OpenCode 2', result)
        self.assertFalse(self.m.exists())
        self.assertEqual(self.server.calls, [])

    def test_opencode_rejects_mixed_routes(self):
        self.install('opencode')
        (self.policy/'lead').write_text('@opencode local/planner')
        (self.policy/'coder').write_text('@opencode openrouter/amazon/ergo-1.0')
        self.call('setup', False)
        self.assertEqual(self.server.calls, [])
        self.unchanged()

    def test_opencode_local_only(self):
        self.install('opencode')
        (self.policy / 'opencode-local').unlink()
        (self.policy / 'opencode-home').write_text(str(self.home))
        self.call('setup', False)
        self.unchanged()

    def test_opencode_stalled_provider_cancellation(self):
        self.install('opencode', 'stall')
        self.start()
        with sp.Popen(
            [integration.APP, 'run'], cwd=self.root, stdout=sp.PIPE, stderr=sp.PIPE, text=True
        ) as child:
            try:
                self.assertTrue(self.server.started.wait(timeout=20))
                self.assertIsNone(child.poll())
                self.call('cancel')
                out, err = child.communicate(timeout=12)
                self.assertNotEqual(child.returncode, 0, (out, err))
                self.assertFalse(self.server.release.is_set())
            finally:
                self.server.release.set()
                if child.poll() is None:
                    child.kill()
        state = json.loads(self.call('status --json'))
        self.assertEqual(state['phase'], 'cancelled')
        self.assertEqual(state['requests'], 2)
        self.assertEqual((self.m / 'output-5').read_bytes(), b'')
        self.private('opencode')
        self.unchanged()

    def test_opencode_same_model_cannot_review(self):
        route = self.install('opencode')
        worker = self.install('devin')
        (self.policy / 'coder').write_text(route)
        (self.policy / 'advisor').write_text(worker)
        self.call('setup', False)
        (self.policy / 'advisor').write_text('@devin reviewer')
        self.call('setup')
        self.assertEqual(self.server.calls, [])
        self.unchanged()

    def test_opencode_same_model_cannot_lead(self):
        self.install('opencode')
        (self.policy / 'lead').write_text('@openai-local worker 11044')
        self.call('setup', False)
        (self.policy / 'lead').write_text('@openai-local planner 11044')
        self.call('setup')
        self.assertEqual(self.server.calls, [])
        self.unchanged()

    def test_cancel_active_stream(self):
        self.install('devin', 'hold')
        self.start()
        with sp.Popen(
            [integration.APP, 'run'], cwd=self.root, stdout=sp.PIPE, stderr=sp.PIPE, text=True
        ) as child:
            try:
                until = time.monotonic() + 20
                while not (self.m / 'client-bytes-5').exists() and time.monotonic() < until:
                    if child.poll() is not None:
                        self.fail(child.communicate())
                    time.sleep(0.02)
                status = json.loads(self.call('status --json'))
                self.assertEqual(status['clientBytesReceived'], len('PRIVATE_PARTIAL\n'))
                self.assertIn('bytes received', self.call('status'))
                self.call('cancel')
                out, err = child.communicate(timeout=12)
                self.assertNotIn('PRIVATE_PARTIAL', out + err)
                self.assertNotEqual(child.returncode, 0)
            finally:
                if child.poll() is None:
                    child.kill()
        self.assertEqual(json.loads(self.call('status --json'))['phase'], 'cancelled')
        self.assertEqual((self.m / 'output-5').read_bytes(), b'')
        self.unchanged()

    def test_recovery(self):
        self.install('grok', 'recover')
        external = self.home / 'mode'
        external.write_text('error')
        self.start()
        self.assertIn('exited 7', self.call('step'))
        self.unchanged()
        external.write_text('ok')
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        events = json.loads(self.call('usage --json'))['events']
        self.assertEqual([event['role'] for event in events], ['lead', 'coder', 'coder', 'advisor'])
        self.assertEqual([event['reservedMicrousd'] for event in events], [100] * 4)

    def test_sign_in_failure_blocks_without_repeating_coder(self):
        self.install('devin', 'denied')
        self.start()
        self.assertIn('Check vendor sign-in', self.call('step'))
        state = json.loads(self.call('status --json'))
        self.assertEqual((state['phase'], state['requests']), ('blocked', 2))
        self.unchanged()

    def denied_assignment(self, role, requests, **settings):
        route = self.install('devin', 'denied')
        (self.policy / 'finance').unlink()
        self.start(coder='echo 42', **{role:route}, **settings)
        self.assertIn('Check vendor sign-in', self.call('run', False))
        state = json.loads(self.call('status --json'))
        self.assertEqual((state['phase'],state['requests']), ('blocked',requests))
        self.assertIn('client-sign-in-required', self.call('history'))
        self.unchanged()

    def test_sign_in_denied_simple_review(self):
        self.denied_assignment('advisor', 3)

    def test_sign_in_denied_simple_arbitration(self):
        self.denied_assignment('arbitrator', 4, advisor='echo REVISE')

    def test_sign_in_denied_paired_assignment(self):
        self.denied_assignment('specialist', 3, **{'second-file':'other.txt'})

    def test_opencode_exact_model_cap(self):
        self.install('opencode')
        self.start(caps='model.local/worker 0')
        self.assertIn('budget exhausted', self.call('run', False))
        self.assertFalse(self.server.calls)
        self.unchanged()

    def test_cap_prevents_retry(self):
        self.install('devin', 'error')
        self.start(caps='@devin 1')
        self.assertIn('exited 7', self.call('step'))
        self.assertIn('budget exhausted', self.call('run', False))
        self.assertEqual(json.loads(self.call('status --json'))['requests'], 2)
        self.unchanged()

    def test_changed_binary(self):
        self.install('muse')
        self.start()
        self.binary.write_text(self.binary.read_text() + '\n')
        self.assertIn('pin', self.call('step'))
        self.unchanged()

    def test_incompatible_help(self):
        self.install('kiro-cli', 'flag')
        self.assertIn('unsupported-version', self.call('clients probe kiro-cli --json', False))
        self.start()
        self.assertIn('probe failed', self.call('step'))
        self.unchanged()

    def test_mixed_or_unpinned_route(self):
        self.install('grok')
        extra = self.policy / 'grok-local'
        extra.write_text('12345')
        self.call('setup', False)
        extra.unlink()
        (self.policy / 'coder').write_text('@grok AUTO')
        self.call('setup', False)
        self.unchanged()


def cases():
    for name in CLIENTS:
        yield name, 'ok'
        for mode in ['error', 'malformed', 'tool']:
            yield name, mode
        if name != 'devin':
            yield name, 'identity'
        if name not in ('kiro-cli', 'devin'):
            yield name, 'duplicate'
            yield name, 'truncate'
        if name in TOKENS or name == 'grok':
            yield name, 'usage'
    for mode in ['escape', 'large', 'stderr']:
        yield 'devin', mode
    for mode in ['relay_missing', 'relay_model', 'relay_path', 'relay_repeat', 'relay_split']:
        yield 'opencode', mode
    yield 'vibe', 'missing'
    yield 'grok', 'empty'
    yield 'devin', 'utf8'


def scenario(name, mode):
    def test(self):
        if mode == 'ok':
            self.success(name)
        else:
            self.rejected(name, mode)

    return test


for client, fault in cases():
    setattr(Headless, f'test_{client.replace("-", "_")}_{fault}', scenario(client, fault))


if __name__ == '__main__':
    unittest.main()
