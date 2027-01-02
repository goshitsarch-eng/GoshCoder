"""Filesystem inventory and simulated Codex option checks, entirely offline."""
import hashlib
import json
from pathlib import Path
import shlex
import subprocess
import tempfile
import unittest


APP = Path('goshcoder').resolve()
FLAGS = ('--json --sandbox [possible values: read-only, workspace-write] '
         '--ephemeral --ignore-user-config --skip-git-repo-check '
         '--disable --model -c, --config --output-schema')


class Clients(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name).resolve()
        self.bin = self.root/'bin'
        self.bin.mkdir()
        self.log = self.root/'ran'
        self.policy = self.root/'policy'
        self.policy.mkdir()
        self.pin = self.policy/'codex'

    def call(self, *args, code=0, path=None):
        result = subprocess.run([APP, 'clients', *args], cwd=self.root, capture_output=True,
                                timeout=12, text=True, env=dict(
                                    PATH=path if path is not None else str(self.bin),
                                    HOME=str(self.root), CODEX_HOME=str(self.root/'secret'),
                                    FAKE_SECRET='never-forward'))
        self.assertEqual(result.returncode, code, result)
        self.assertNotIn('never-forward', result.stdout + result.stderr)
        return result.stdout

    def rows(self, *args, **kwargs):
        data = json.loads(self.call(*args, '--json', **kwargs))
        return {item['command']: item for item in data['clients']}

    def fixture(self, flags=FLAGS, version='codex-cli 1.2.3'):
        client = self.root/'trusted'
        client.write_text(f'''#!/bin/sh
[ -z "$FAKE_SECRET" ] && [ "$HOME" = "$CODEX_HOME" ] || exit 22
[ "$(pwd -P)" = "$(cd "$HOME" && pwd -P)" ] || exit 23
printf '%s\\n' "$*" >> {shlex.quote(str(self.log))}
case "$*" in
    --version) echo {shlex.quote(version)} ;;
    "exec --help") echo {shlex.quote(flags)} ;;
    *) exit 24 ;;
esac
''')
        client.chmod(0o700)
        self.pin.write_text(str(client) + ' ' + hashlib.sha256(client.read_bytes()).hexdigest())
        return client

    def test_inventory_never_executes(self):
        client = self.fixture()
        for name in ('codex', 'claude', 'gemini', 'copilot', 'muse', 'agy', 'opencode', 'kimi', 'vibe',
                     'kiro-cli', 'devin', 'grok'):
            (self.bin/name).symlink_to(client)
        rows = self.rows()
        self.assertEqual(len(rows), 12)
        self.assertEqual(rows['codex']['compatibility'], 'unverified')
        self.assertEqual(rows['vibe']['name'], 'Mistral Vibe')
        self.assertEqual(rows['agy']['name'], 'Antigravity')
        self.assertEqual(rows['muse']['name'], 'Muse Code')
        self.assertEqual({i['compatibility'] for i in rows.values()}, {'unverified'})
        self.assertTrue(all(i['authentication'] == 'unknown' for i in rows.values()))
        self.assertEqual(sum(i['available'] for i in rows.values()), 12)
        self.assertIn('Authentication unknown', self.call())
        self.assertFalse(self.log.exists())

    def test_relative_links_and_cycles(self):
        client = self.fixture()
        (self.bin/'claude').symlink_to('../trusted')
        (self.bin/'codex').symlink_to('missing')
        (self.bin/'opencode').symlink_to('vibe')
        (self.bin/'vibe').symlink_to('opencode')
        rows = self.rows()
        self.assertEqual(rows['claude']['path'], str(client))
        self.assertFalse(rows['opencode']['installed'])
        self.assertFalse(rows['vibe']['installed'])
        self.assertFalse(rows['codex']['installed'])
        self.assertFalse(self.log.exists())

    def test_regular_and_executable_are_different(self):
        (self.bin/'codex').write_text('unavailable')
        (self.bin/'claude').mkdir()
        (self.root/'gemini').symlink_to(self.fixture())
        rows = self.rows(path=':.:../bin:' + str(self.bin))
        self.assertTrue(rows['codex']['installed'])
        self.assertFalse(rows['codex']['available'])
        self.assertFalse(rows['claude']['installed'])
        self.assertFalse(rows['gemini']['installed'])
        self.assertFalse(self.log.exists())

    def test_pinned_probe_ignores_path(self):
        client = self.fixture()
        (self.bin/'codex').write_text('#!/bin/sh\nexit 12\n')
        (self.bin/'codex').chmod(0o700)
        info = self.rows('probe')['codex']
        self.assertEqual(info['path'], str(client))
        self.assertEqual(info['source'], 'policy/codex')
        self.assertEqual(info['compatibility'], 'flags-advertised')
        self.assertEqual(info['version'], '1.2.3')
        self.assertEqual(info['structured'], 'advertised')
        self.assertEqual(info['authentication'], 'unknown')
        self.assertEqual(info['readOnly'], 'client-requested')
        self.assertEqual(info['cancellation'], 'deadline-only')
        self.assertEqual(info['continuation'], 'disabled')
        self.assertEqual(info['usage'], 'when-reported')
        self.assertEqual(self.log.read_text().splitlines(), ['--version', 'exec --help'])

    def test_missing_or_changed_pin(self):
        self.assertEqual(self.rows('probe', code=1)['codex']['compatibility'], 'invalid-pin')
        client = self.fixture()
        client.write_text(client.read_text() + '\n')
        self.assertEqual(self.rows('probe', code=1)['codex']['compatibility'], 'invalid-pin')
        self.assertFalse(self.log.exists())

    def test_no_schema(self):
        self.fixture(FLAGS.replace('--output-schema', '--output-schema-old'))
        self.assertEqual(self.rows('probe')['codex']['structured'], 'missing')

    def test_incompatible_interface(self):
        self.fixture(FLAGS.replace('--sandbox', '--sandbox-old'))
        info = self.rows('probe', code=1)['codex']
        self.assertEqual(info['compatibility'], 'unsupported-version')
        self.assertEqual(info['missingFlag'], '--sandbox')
        self.assertEqual(info['readOnly'], 'unknown')

    def test_oversized_help(self):
        self.fixture(FLAGS + ' ' + 'x'*65536)
        info = self.rows('probe', code=1)['codex']
        self.assertEqual(info['compatibility'], 'probe-failed')

    def test_prerelease_build_and_invalid_suffix(self):
        for suffix in ('alpha.2', 'beta.1', 'rc.4'):
            self.fixture(version='codex-cli 0.172.0-' + suffix)
            info = self.rows('probe')['codex']
            self.assertEqual(info['version'], '0.172.0-' + suffix)
            self.assertEqual(info['compatibility'], 'flags-advertised')
        for suffix in ('never-forward', 'alpha.no', 'rc.1.2', 'beta.', 'rc.+1'):
            self.fixture(version='codex-cli 0.172.0-' + suffix)
            info = self.rows('probe', code=1)['codex']
            self.assertEqual(info['version'], '')

    def test_unknown_version_not_echoed(self):
        self.fixture(version='never-forward')
        info = self.rows('probe', code=1)['codex']
        self.assertEqual(info['compatibility'], 'probe-failed')
        self.assertEqual(self.log.read_text(), '--version\n')

    def test_pin_from_home_without_starting_client(self):
        client = self.fixture()
        self.pin.unlink()
        folder = self.root/'.local/bin'
        folder.mkdir(parents=True)
        (folder/'codex').symlink_to(client)
        info = self.rows()['codex']
        self.assertEqual(info['source'], 'HOME')
        self.assertEqual(info['path'], str(client))
        self.call('pin', 'codex')
        self.assertEqual(self.pin.read_text(),
                         str(client)+' '+hashlib.sha256(client.read_bytes()).hexdigest())
        self.assertFalse(self.log.exists())
        self.call('pin', 'codex', code=1)
        self.assertEqual(self.rows('probe')['codex']['compatibility'], 'flags-advertised')
        client.write_text('replaced')
        self.call('test', 'codex', 'worker', '--live', code=1)
        self.assertEqual(self.log.read_text().splitlines(), ['--version', 'exec --help'])

    def test_vendor_directories_without_path_entries(self):
        for name, folder in [('grok', '.grok/bin'), ('opencode', '.opencode/bin'),
                             ('codex', '.codex/packages/standalone/current/bin'),
                             ('vibe', '.local/share/pipx/venvs/mistral-vibe/bin')]:
            target = self.root/folder/name
            target.parent.mkdir(parents=True)
            target.touch(mode=0o700)
            info = self.rows(path='')[name]
            self.assertEqual(info['source'], 'HOME')
            self.assertEqual(info['path'], str(target))
            self.assertTrue(info['available'])

    def test_path_precedence_explicit_path_and_muse(self):
        other = self.fixture()
        self.pin.unlink()
        client = self.bin/'codex'
        client.write_text('#!/bin/sh\nexit 1')
        client.chmod(0o700)
        folder = self.root/'.local/bin'
        folder.mkdir(parents=True)
        (folder/'codex').symlink_to(other)
        self.assertEqual(self.rows()['codex']['path'], str(client))
        self.call('pin', 'codex', str(folder/'codex'))
        self.assertEqual(self.pin.read_text().split()[0], str(other))
        (self.bin/'muse').symlink_to(client)
        marker = self.bin/'.muse-version'
        marker.write_text('../trusted')
        self.call('pin', 'muse', code=1)
        marker.write_text('1.5.5-R11585.1\n')
        binary = self.bin/'muse-bin-1.5.5-R11585.1'
        binary.write_bytes(client.read_bytes())
        binary.chmod(0o700)
        self.call('pin', 'muse')
        self.assertEqual((self.policy/'muse').read_text().split()[0], str(binary))
        self.assertFalse(self.log.exists())

    def test_pin_rejects_ambiguous_or_locked_destinations(self):
        client = self.fixture()
        self.pin.unlink()
        (self.bin/'codex').symlink_to(client)
        self.call('pin', '../codex', code=2)
        self.call('pin', 'codex', 'bin/codex', code=2)
        self.call('pin', 'codex', code=1, path='/bin:'*257)
        self.bin.rename(self.root/'other')
        self.call('pin', 'codex', path='.:other', code=1)
        (self.root/'other').rename(self.bin)
        for path in [self.root/'bad name', self.root/'bad\nname', self.root/'bad ']:
            path.touch(mode=0o700)
            self.call('pin', 'codex', str(path), code=1)
        self.pin.symlink_to(self.root/'unwritten')
        self.call('pin', 'codex', code=1)
        self.assertTrue(self.pin.is_symlink())
        self.pin.unlink()
        (self.root/'mission').mkdir()
        self.call('pin', 'codex', code=1)
        (self.root/'mission').rmdir()
        self.policy.rename(self.root/'elsewhere')
        self.policy.symlink_to(self.root/'elsewhere')
        self.call('pin', 'codex', code=1)
        self.assertFalse(self.pin.exists())
        self.assertFalse(self.log.exists())

    def test_live_requires_opt_in_and_isolates_inputs(self):
        client = self.bin/'codex'
        client.write_text(f'''#!/usr/bin/python3
import os, pathlib, sys, json
args = sys.argv[1:]
assert "FAKE_SECRET" not in os.environ
if args == ["--version"]:
    print("codex-cli 0.180.0")
elif args == ["exec", "--help"]:
    print({FLAGS!r})
else:
    assert args[args.index("--model")+1] == "luna"
    assert "read-only" in args and "--ephemeral" in args and "--json" in args
    assert 'model_reasoning_effort="low"' in args
    assert not pathlib.Path("policy").exists()
    assert sys.stdin.read() == "Do not use tools. Reply only with the number equal to 17 plus 25."
    pathlib.Path({str(self.log)!r}).write_text(os.getcwd())
    print(json.dumps(dict(type="item.completed",item=dict(type="agent_message",text="42"))))
    print(json.dumps(dict(type="turn.completed",usage=dict(input_tokens=3,output_tokens=2))))
''')
        client.chmod(0o700)
        (self.policy/'objective').write_text('never-forward')
        self.call('pin', 'codex')
        self.call('test', 'codex', 'luna', code=2)
        self.call('test', 'codex', '--help', '--live', code=2)
        self.call('test', 'codex', 'auto', '--live', code=2)
        self.call('test', 'unknown', 'luna', '--live', code=2)
        self.assertFalse(self.log.exists())
        before = {p: p.read_bytes() for p in self.policy.iterdir()}
        self.assertIn('Reported tokens 5', self.call('test', 'codex', 'luna', '--live'))
        self.assertFalse(Path(self.log.read_text()).exists())
        self.assertFalse((self.root/'mission').exists())
        self.assertEqual(before, {p: p.read_bytes() for p in self.policy.iterdir()})
        self.pin.unlink()
        client.write_text(client.read_text().replace('text="42"', 'text="never-forward"'))
        self.call('pin', 'codex')
        self.assertIn('Unexpected reply', self.call('test', 'codex', 'luna', '--live', code=1))
        (self.root/'mission').mkdir()
        self.log.unlink()
        self.call('test', 'codex', 'luna', '--live', code=1)
        self.assertFalse(self.log.exists())

    def test_limits_and_options(self):
        self.fixture()
        self.call('probe', '--login', code=2)
        self.call('--json', 'probe', code=2)
        self.call('--json', path='/bin:'*256 + '/opt', code=2)
        self.call('--json', path='/' + 'x'*32768, code=2)
        self.assertFalse(self.log.exists())


if __name__ == '__main__':
    unittest.main()
