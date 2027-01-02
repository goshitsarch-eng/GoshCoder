"""Exercise real Linux mount isolation with simulated subscription clients."""
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import unittest
from unittest import mock

import integration


GEMINI = '@gemini-cli exact-gemini'
COPILOT = '@copilot exact-copilot'
FLAGS = {
    'gemini': '--model --output-format --prompt --policy --skip-trust --extensions --allowed-mcp-server-names',
    'copilot': ('--model --output-format --stream --available-tools --usage-output-file '
                '--no-custom-instructions --no-ask-user --no-auto-update --disable-builtin-mcps '
                '--disable-client-telemetry --sync-session[=<on|off>] --no-bash-env')
}
PROGRAM = r'''
from pathlib import Path
import json, os, sys
args = sys.argv[1:]
assert not os.getenv('GOSH_SECRET') and not os.getenv('GITHUB_TOKEN')
assert not Path(workspace).exists() and str(Path.cwd()) == '/tmp/work'
assert Path.home() == Path('/home/agent')
profile = Path.home()/('.' + client)
if args == ['--version'] or args == ['--help']:
    assert not profile.exists() and not os.getenv('COPILOT_PROVIDER_BASE_URL')
    version = 'GitHub Copilot CLI 1.0.129.' if client == 'copilot' else '0.74.1'
    print(version if args == ['--version'] else flags)
    sys.exit(0)
def value(key):
    return args[args.index(key) + 1]
model = value('--model')
assert model == 'exact-' + client and value('--output-format') == 'json'
assert 'Do not use tools' not in ' '.join(args)
local = 'COPILOT_PROVIDER_BASE_URL' in os.environ
if local:
    assert client == 'copilot' and not profile.exists()
    assert os.environ['COPILOT_MODEL'] == model
    assert os.environ['COPILOT_PROVIDER_BASE_URL'] == 'http://127.0.0.1:12345/v1'
else:
    assert (profile/'marker').read_text() == 'private fixture'
    (profile/'marker').write_text('private write')
    (profile/'new').touch()
if fault == 'auth':
    print("Authentication required GOSH_PRIVATE", file=sys.stderr)
    sys.exit(1)
prompt = sys.stdin.read()
assert 'Do not use tools.' in prompt
answer = 'TASK Complete assignment' if prompt.startswith('Plan') else (
    'APPROVE' if prompt.startswith('Review') else '42')
if fault == 'wrong-model':
    model = 'other'
if client == 'gemini':
    assert value('--extensions') == 'none' and '--skip-trust' in args
    assert value('--allowed-mcp-server-names') == 'no_mcp_for_goshcoder'
    rule = Path(value('--policy')).read_text()
    assert 'toolName = "*"' in rule and 'decision = "deny"' in rule
    tokens = dict(prompt=2, candidates=1, thoughts=1, total=9 if fault=='wrong-tokens' else 4)
    metric = dict(tokens=tokens, api=dict(totalRequests=1, totalErrors=0))
    stats = dict(models={model:metric}, tools=dict(totalCalls=int(fault == 'tool')),
                 files=dict(totalLinesAdded=int(fault=='edit'), totalLinesRemoved=0))
    result = dict(response=answer, stats=stats)
    if fault == 'error':
        result['error'] = {'message':'GOSH_PRIVATE'}
    print(json.dumps(result))
else:
    assert value('--available-tools') == 'no_tools_for_goshcoder'
    assert value('--stream') == 'off' and '--sync-session=off' in args
    assert all(flag in args for flag in flags.split() if flag.startswith(('--no-', '--disable-')))
    path = Path(value('--usage-output-file'))
    metric = dict(requests=dict(count=1), usage=dict(inputTokens=5, outputTokens=1,
                  cacheReadTokens=2, cacheWriteTokens=1, reasoningTokens=2 if fault=='bad-usage' else 0))
    usage = dict(totalUserRequests=1, modelMetrics={model:metric},
                 codeChanges=dict(filesModifiedCount=0,filesModified=[],linesAdded=0,linesRemoved=int(fault=='edit')))
    if fault == 'extra':
        usage['modelMetrics']['other'] = metric
    if fault != 'no-meter':
        path.with_suffix('.tmp').write_text(json.dumps(usage))
        path.with_suffix('.tmp').rename(path)
    def emit(kind, **fields):
        print(json.dumps(dict(type=kind, data=fields)))
    emit('session.start', selectedModel=model, sessionId='s')
    emit('session.mcp_servers_loaded', servers=[dict(status='running' if fault=='mcp' else 'disabled')])
    emit('user.message', content=prompt)
    emit('model.call_start', model=model)
    emit('model.call_finished', outcome='success', containsBuiltInFileEditRequest=False)
    emit('assistant.message', model=model, content=answer, toolRequests=['write'] if fault=='tool' else [])
    emit('model.call_final_result', model=model, result='success', isByok=(local != (fault=='route')))
    result = json.dumps(dict(type='result',sessionId='s',exitCode=0))
    print(result)
    if fault == 'duplicate':
        print(result)
sys.exit(int(fault == 'exit'))
'''


@unittest.skipUnless(platform.system() == 'Linux', 'requires Linux bubblewrap')
class Installed(unittest.TestCase):
    call = integration.Mission.call
    start = integration.Mission.start
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged

    def setUp(self):
        integration.Mission.setUp(self)
        self.policy = self.root/'policy'
        fake = mock.patch.dict(os.environ, GOSH_SECRET='private', GITHUB_TOKEN='private')
        fake.start()
        self.addCleanup(fake.stop)
        for client in FLAGS:
            profile = self.root.parent/('.' + client)
            profile.mkdir()
            (profile/'marker').write_text('private fixture')
            (self.policy/(client+'-home')).write_text(str(profile))
        self.pin('gemini-node', Path('/usr/bin/true').resolve())
        (self.root.parent/'bundle').mkdir()
        (self.root.parent/'package.json').write_text('{}')

    def pin(self, name, binary):
        digest = hashlib.sha256(binary.read_bytes()).hexdigest()
        (self.policy/name).write_text(str(binary)+' '+digest)

    def install(self, name, fault='', flags=None):
        binary = self.root.parent/('bundle/gemini.js' if name == 'gemini' else name)
        settings = dict(workspace=str(self.root), client=name, fault=fault, flags=flags or FLAGS[name])
        binary.write_text('#!/usr/bin/python3\n'+''.join(f'{k} = {v!r}\n' for k,v in settings.items())+PROGRAM)
        binary.chmod(0o700)
        self.pin(name, binary)
        return binary

    def exercise(self, lead, coder):
        for client in FLAGS:
            self.install(client)
        (self.policy/'advisor').unlink()
        self.start(lead=lead, coder=coder, caps='@gemini-cli 2\n@copilot 2\nmodel.exact-gemini 2',
                   finance='mission 30\nlead 10 20\ncoder 10 10\n@copilot 20\n@gemini-cli 20\n'
                           'tokens 10 30\nrate.lead 1000 1000\nrate.coder 1000 1000')
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        for name in FLAGS:
            profile = self.root.parent/('.'+name)
            self.assertEqual((profile/'marker').read_text(), 'private fixture')
            self.assertFalse((profile/'new').exists())
        total = 14 if lead == GEMINI else 16
        usage = self.call('usage')
        self.assertIn(f'Known tokens {total}', usage)
        self.assertIn(f'Estimated {total} micro-USD for 3/3 events', usage)
        self.assertIn('Reserved 30 / 30 micro-USD', usage)

    def test_gemini_leads(self):
        self.exercise(GEMINI, COPILOT)

    def test_copilot_leads(self):
        self.exercise(COPILOT, GEMINI)

    def test_loopback_provider(self):
        self.install('copilot')
        (self.policy/'copilot-local').write_text('12345')
        (self.policy/'copilot-home').unlink()
        self.start(advisor=COPILOT)
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        usage = subprocess.check_output([integration.APP,'usage','--json'],cwd=self.root,text=True)
        self.assertIn('http://127.0.0.1:12345/v1', usage)

    def test_scope(self):
        self.install('copilot')
        (self.policy/'lead').write_text(COPILOT)
        port = self.policy/'copilot-local'
        port.write_text('12345')
        self.call('setup', False)
        scope = self.policy/'copilot-home'
        scope.unlink()
        for value in ('0', '65536', '12345/x', '0012345', '100'):
            port.write_text(value)
            self.call('setup', False)
        port.unlink()
        self.call('setup', False)
        (self.root/'.copilot').mkdir()
        scope.write_text(str(self.root/'.copilot'))
        self.call('setup', False)
        nested = self.root.parent/'other'/'.copilot'
        nested.parent.mkdir()
        nested.symlink_to(self.root.parent/'.copilot')
        scope.write_text(str(nested))
        self.call('setup', False)

    def test_same_model(self):
        self.install('copilot')
        self.install('gemini')
        (self.policy/'lead').write_text(COPILOT)
        (self.policy/'coder').write_text('@gemini-cli exact-copilot')
        self.call('setup', False)

    def test_node_pin_mismatch(self):
        self.install('gemini')
        (self.policy/'lead').write_text(GEMINI)
        (self.policy/'gemini-node').write_text('/usr/bin/true ' + 'a'*64)
        self.assertIn('node', self.call('setup', False))

    def test_pin_mismatch(self):
        binary = self.install('copilot')
        self.start(advisor=COPILOT, requests='3')
        binary.write_text(binary.read_text()+'\n')
        self.assertIn('pin', self.call('run', False))
        self.unchanged()

    def test_policy_change(self):
        self.install('gemini')
        self.start(advisor=GEMINI)
        (self.policy/'gemini-node').unlink()
        self.call('run', False)
        self.unchanged()

    def test_cap(self):
        self.install('gemini')
        self.start(advisor=GEMINI, caps='@gemini-cli 0')
        self.call('run', False)
        self.unchanged()

    def test_client_checks_use_disposable_profiles(self):
        for name, total in [('copilot', 6), ('gemini', 4)]:
            self.install(name)
            result = subprocess.run([integration.APP, 'clients', 'test', name, 'exact-'+name,
                                     '--live'], cwd=self.root, capture_output=True, text=True,
                                    timeout=20)
            self.assertEqual(result.returncode, 0, result)
            self.assertIn(f'Reported tokens {total}', result.stdout)
            self.assertFalse(self.m.exists())
            home = self.root.parent/('.'+name)
            self.assertEqual((home/'marker').read_text(), 'private fixture')
            self.assertFalse((home/'new').exists())

    def test_copilot_sign_in_hint_hides_diagnostics(self):
        self.install('copilot', 'auth')
        result = subprocess.run([integration.APP, 'clients', 'test', 'copilot',
                                 'exact-copilot', '--live'], cwd=self.root, capture_output=True,
                                text=True, timeout=20)
        self.assertEqual(result.returncode, 1, result)
        self.assertIn('Check vendor sign-in', result.stdout)
        self.assertNotIn('GOSH_PRIVATE', result.stdout + result.stderr)
        self.assertFalse(self.m.exists())

    def test_probe(self):
        for name, flags in FLAGS.items():
            for code, subset in ((0,flags),(1,flags.replace('--model','--model-old'))):
                self.install(name, flags=subset)
                result = subprocess.run([integration.APP,'clients','probe',name,'--json'],
                                        cwd=self.root, capture_output=True, text=True, timeout=20)
                self.assertEqual(result.returncode, code, result)
                row = next(x for x in json.loads(result.stdout)['clients'] if x['command']==name)
                self.assertEqual(row['compatibility'], 'unsupported-version' if code else 'flags-advertised')
                self.assertEqual(row['authentication'], 'unknown')

    def rejected(self, name, fault):
        self.install(name, fault)
        self.start(advisor=COPILOT if name == 'copilot' else GEMINI, requests='3')
        self.assertNotIn('GOSH_PRIVATE', self.call('run', False))
        self.unchanged()
        if fault in ('exit', 'tool', 'duplicate'):
            tokens = 6 if name == 'copilot' else 4
            self.assertIn(f'Known tokens {tokens}', self.call('usage'))


for client, faults in {'gemini':['error','wrong-tokens'], 'copilot':['duplicate','route','mcp','extra','no-meter','bad-usage']}.items():
    for fault in ['tool','exit','wrong-model','edit',*faults]:
        setattr(Installed, f'test_{client}_{fault.replace("-","_")}',
                lambda self, c=client, f=fault: self.rejected(c, f))

if __name__ == '__main__':
    unittest.main()
