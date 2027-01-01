"""Synthetic Grok and Muse schema replies, checked through the real project workflow."""

import hashlib
import inspect
import json
import platform
import sys
import unittest
from pathlib import Path

import headless
import projects
from headless_fixture import frames, grok, input_text


def schema_client(name, version, flags, profile, mode, files):
    """Copied into a disposable, pinned Python executable with the shared frame constructors."""
    args = sys.argv[1:]
    if args[-1] in ('--version', '--help'):
        assert not Path('/schema.json').exists()
        assert not (Path.home() / profile).exists()
        print(version if args[-1] == '--version' else flags)
        return
    prompt = input_text(name, args, mode)
    assert 'Do not use tools.' in prompt and 'src/total.py' in prompt
    if mode == 'denied':
        print('Login required DENIED_PRIVATE', file=sys.stderr)
        sys.exit(1)
    model = args[args.index('--model') + 1]
    prop = '--json-schema' if name == 'grok' else '--output-schema'
    assert mode != 'no_flag' and args.count(prop) == 1
    value = args[args.index(prop) + 1]
    if name == 'muse':
        assert value == '/schema.json'
        value = Path(value).read_text()
    schema = json.loads(value)
    assert schema['type'] == 'object' and schema['additionalProperties'] is False
    assert sorted(schema['required']) == sorted(files)
    assert schema['properties'] == {
        path: {'type': ['string', 'null'] if path == 'obsolete' else 'string'} for path in files
    }
    if mode in ('extra', 'splice_extra'):
        files['check.py'] = 'print(7)'
    elif mode == 'missing':
        del files['test_total.py']
    elif mode == 'missing_nullable':
        del files['obsolete']
    elif mode == 'substitution':
        files['unexpected.py'] = files.pop('test_total.py')
    elif mode == 'null':
        files['src/total.py'] = None
    elif mode == 'number':
        files['src/total.py'] = 5
    elif mode == 'nested':
        files['obsolete'] = {'operation': 'delete'}
    answer = json.dumps(files, ensure_ascii=False)
    if name == 'muse':
        rows = frames(name, model, answer)
        if mode == 'mismatch':
            rows[-1]['payload']['text'] = '{}'
        for record in rows:
            print(json.dumps(record))
        return
    result = grok(answer, model)
    # All three encodings of the object agree, even when the key order differs.
    result['structuredOutput'] = dict(reversed(list(files.items())))
    result['structured_output'] = files.copy()
    if mode == 'mismatch':
        result['result'] = '{}'
    elif mode == 'missing_alias':
        del result['structuredOutput']
    elif mode == 'missing_snake':
        del result['structured_output']
    elif mode == 'wrong_alias':
        result['structuredOutput']['obsolete'] = 'keep'
    elif mode == 'wrong_snake':
        result['structured_output']['src/total.py'] += '# mismatch'
    elif mode == 'extra_alias':
        result['structured_output']['other'] = 'extra'
    elif mode == 'schema_error':
        result['structuredOutputError'] = 'schema validation failed'
    elif mode == 'exit_zero_error':
        # Grok 1.0.122 can exit zero on failed schema validation.
        result.update(
            subtype='error_max_structured_output_retries',
            is_error=True,
            structuredOutput=None,
            structuredOutputError='invalid',
            errors=['invalid'],
        )
        del result['structured_output']
    print(json.dumps(result))


@unittest.skipUnless(platform.system() == 'Linux', 'requires Linux bubblewrap')
class Schema(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def prepare(self, name, mode):
        if mode.startswith('splice'):
            self.init(
                lead='if grep -q "Actual Git diff" "$1"; then echo APPROVE; else echo "TASK fix total"; fi',
                paths=['src/total.py'],
                check='python3 -B check.py',
            )
            (self.policy / 'splice').touch()
            self.files = {'src/total.py': self.files['src/total.py']}
            proposal = {'find': 'a-b', 'replace': 'a+b'}
        else:
            self.init()
            self.files['docs/prices.md'] += 'Whole cents • € and Ω.\n'
            proposal = self.files
        profile, version, flags = headless.CLIENTS[name]
        flag = '--json-schema' if name == 'grok' else '--output-schema'
        if mode != 'no_flag':
            flags += ' ' + flag
        folder = self.root / profile
        folder.mkdir(parents=True)
        exe = self.root / name
        params = (name, version, flags, profile, mode, proposal)
        exe.write_text(
            '#!/usr/bin/python3\n'
            + headless.PROGRAM
            + '\n'
            + inspect.getsource(schema_client)
            + f'\nschema_client(*{params!r})\n'
        )
        exe.chmod(0o700)
        pin = hashlib.sha256(exe.read_bytes()).hexdigest()
        (self.policy / name).write_text(f'{exe} {pin}')
        (self.policy / (name + '-home')).write_text(str(folder))
        (self.policy / 'coder').write_text('@' + name + ' worker')
        (self.policy / 'structured').touch()
        if mode in ('ok', 'no_flag'):
            report = json.loads(self.cli('clients', 'probe', name, '--json'))
            info = next(entry for entry in report['clients'] if entry['command'] == name)
            self.assertEqual(info['vendorSchemaFlag'], flag if mode == 'ok' else 'not-observed')
            self.assertEqual(info['structured'], 'advertised' if mode == 'ok' else 'disabled')
        self.start()

    def test_sign_in_failure_blocks_without_repeating_project_turn(self):
        self.prepare('muse', 'denied')
        result = self.cli('step')
        self.assertIn('Check vendor sign-in', result)
        self.assertNotIn('DENIED_PRIVATE', result)
        state = self.snapshot()
        self.assertEqual((state['phase'], state['requests']), ('blocked', 2))
        self.assertNotIn('DENIED_PRIVATE', (self.journal/'output-5').read_text())
        self.assertEqual(self.git('rev-parse','main',cwd=self.work), self.base)

    def exercise(self, name, mode):
        self.prepare(name, mode)
        result = self.cli('step')
        if mode in ('ok', 'splice'):
            self.assertEqual(self.snapshot()['phase'], 'generated', result)
            self.assertEqual(json.loads((self.journal / 'source').read_text()), self.files)
            self.cli('run')
            state = self.snapshot()
            self.assertEqual(state['phase'], 'merged')
            self.assertTrue(state['verificationCurrent'] and state['approvalCurrent'])
        else:
            self.assertEqual(self.snapshot()['phase'], 'revision', result)
            self.assertNotIn('Installed command exited', result)
            self.assertFalse((self.journal / 'source').exists())
            self.assertEqual((self.journal / 'output-5').read_bytes(), b'')
            self.assertNotIn(' generated ', self.cli('history'))
            self.assertEqual(self.snapshot()['head'], self.base)
            if mode != 'no_flag':
                self.assertGreater(int((self.journal / 'client-bytes-5').read_text()), 0)
            else:
                self.assertIn('does not advertise', result)
                self.assertFalse((self.journal / 'client-bytes-5').exists())
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)
        self.assertEqual(self.git('rev-parse', 'HEAD'), self.base)


def scenario(name, mode):
    def test(self):
        self.exercise(name, mode)

    return test


for client in ['grok', 'muse']:
    cases = [
        'ok',
        'extra',
        'missing',
        'missing_nullable',
        'substitution',
        'null',
        'number',
        'nested',
        'mismatch',
        'no_flag',
        'splice',
        'splice_extra',
    ]
    if client == 'grok':
        cases += [
            'missing_alias',
            'missing_snake',
            'wrong_alias',
            'wrong_snake',
            'extra_alias',
            'schema_error',
            'exit_zero_error',
        ]
    for fault in cases:
        setattr(Schema, f'test_{client}_{fault}', scenario(client, fault))


if __name__ == '__main__':
    unittest.main()
