"""Pinned local executables simulate both CLIs. No credentials, network or model calls."""
import hashlib
import json
import os
import platform
import sys
import unittest
from unittest import mock

import integration
import projects


CLAUDE = '@claude claude-test'
CODEX = '@codex openai-test'
FLAGS = ('--print --output-format --model --restricted --max-turns --no-session-persistence '
         '--permission-mode --tools --disallowedTools --disable-slash-commands '
         '--strict-mcp-config --mcp-config --settings')
PROGRAM = r'''
import json, os, pathlib, sys
args = sys.argv[1:]
assert not os.getenv("GOSH_SECRET") and not os.getenv("ANTHROPIC_API_KEY")
assert not pathlib.Path("policy").exists()
if args == ["--version"]:
    print("2.1.314 (Claude Code)")
    sys.exit(0)
if args == ["--help"]:
    print(flags)
    sys.exit(0)
prompt = sys.stdin.read()
assert prompt and "Do not use tools." in prompt
assert "Return exactly" not in " ".join(args)
model = args[args.index("--model")+1]
if prompt.startswith("Plan"):
    answer = "TASK Complete the requested assignment"
elif prompt.startswith("Review"):
    answer = "APPROVE"
else:
    answer = proposal
with open(log, "a") as stream:
    print(json.dumps([name, model, prompt.splitlines()[0]]), file=stream)
if name == "codex":
    assert "CLAUDE_CONFIG_DIR" not in os.environ
    assert args[0] == "exec" and args[-1] == "-" and "--json" in args
    print(json.dumps(dict(type="item.completed", item=dict(type="agent_message", text=answer))))
    print(json.dumps(dict(type="turn.completed", usage=dict(input_tokens=2, output_tokens=1))))
else:
    assert not os.getenv("CODEX_HOME") and os.path.isabs(os.environ["HOME"])
    assert os.getenv("CLAUDE_CODE_DISABLE_ARTIFACT") == "1"
    assert os.getenv("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC") == "1"
    if "solution.txt" in prompt:
        assert os.getenv("CLAUDE_CONFIG_DIR") == "/tmp/account-path-only"
    assert args == ["--print", "--output-format", "json", "--model", model,
                    "--restricted", "--max-turns", "1", "--no-session-persistence",
                    "--permission-mode", "dontAsk", "--tools", "", "--disallowedTools", "mcp__*",
                    "--disable-slash-commands", "--strict-mcp-config", "--mcp-config",
                    '{"mcpServers":{}}', "--settings", '{"disableAllHooks":true,"enableArtifact":false}']
    reply = dict(type="result", subtype="success", is_error=False, stop_reason="end_turn",
                 result=answer, permission_denials=[], num_turns=1, modelUsage={model:dict(inputTokens=2)},
                 usage=dict(input_tokens=2, cache_creation_input_tokens=3,
                            cache_read_input_tokens=4, output_tokens=1))
    reply.update(changes)
    print(json.dumps(reply))
    sys.exit(status)
'''


def install(policy, name, proposal='42', flags=FLAGS, status=0, **changes):
    client = policy.parent.parent/('simulated-' + name)
    settings = dict(log=str(client.parent/'calls'), name=name, flags=flags,
                    changes=changes, status=status, proposal=proposal)
    client.write_text('#!' + sys.executable + '\n' +
                      ''.join(f'{key} = {value!r}\n' for key, value in settings.items()) + PROGRAM)
    client.chmod(0o700)
    pin = hashlib.sha256(client.read_bytes()).hexdigest()
    (policy/name).write_text(str(client.resolve())+' '+pin)
    return client


class Claude(unittest.TestCase):
    call = integration.Mission.call
    start = integration.Mission.start
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged

    def setUp(self):
        integration.Mission.setUp(self)
        self.policy = self.root/'policy'
        self.log = self.root.parent/'calls'
        fake = mock.patch.dict(os.environ, GOSH_SECRET='private', ANTHROPIC_API_KEY='private',
                               CODEX_HOME='/tmp/private', CLAUDE_CONFIG_DIR='/tmp/account-path-only')
        fake.start()
        self.addCleanup(fake.stop)

    def exercise(self, lead, coder):
        install(self.policy, 'codex')
        install(self.policy, 'claude')
        (self.policy/'advisor').unlink()
        self.start(lead=lead, coder=coder, caps='@claude 2\nmodel.claude-test 2',
                   finance='mission 50\nlead 20 40\ncoder 10 10\n@claude 40\ntokens 10 30\n'
                           'rate.lead 1000 1000\nrate.coder 1000 1000')
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual([[name, model] for name, model, _ in calls],
                         [route[1:].split() for route in (lead, coder, lead)])
        self.assertTrue(calls[2][2].startswith('Review'))
        usage = self.call('usage')
        tokens = 23 if lead == CLAUDE else 16
        self.assertIn(f'Known tokens {tokens}', usage)
        self.assertIn(f'Estimated {tokens} micro-USD for 3/3 events', usage)
        self.assertIn('Reserved 50 / 50 micro-USD', usage)

    def test_claude_leads_codex(self):
        self.exercise(CLAUDE, CODEX)

    def test_codex_leads_claude(self):
        self.exercise(CODEX, CLAUDE)

    def test_explicit_reviewer(self):
        install(self.policy, 'claude')
        self.start(advisor=CLAUDE)
        self.call('run')
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        self.assertIn('Known tokens 10', self.call('usage'))

    def rejected(self, **changes):
        install(self.policy, 'claude', **changes)
        self.start(advisor=CLAUDE, requests='3')
        self.call('run', False)
        self.assertEqual((self.m/'review').read_text(), '')
        self.unchanged()

    def test_error_with_success_subtype(self):
        self.rejected(is_error=True)
        self.assertIn('Known tokens 10', self.call('usage'))

    def test_truncation(self):
        self.rejected(stop_reason='max_tokens')

    def test_model_alias_rejected(self):
        self.rejected(modelUsage=dict(other=dict(inputTokens=1)))

    def test_denied_tool(self):
        self.rejected(permission_denials=[{'tool_name': 'Bash'}])

    def test_unexpected_tool(self):
        self.rejected(deferred_tool_use=dict(name='Edit'))

    def test_invalid_usage(self):
        self.rejected(usage=dict(input_tokens=0, output_tokens=2, cache_read_input_tokens=-1))

    def test_nonzero_exit(self):
        self.rejected(status=1)

    def test_changed_executable(self):
        path = install(self.policy, 'claude')
        self.start(coder=CLAUDE, requests='3')
        path.write_text(path.read_text() + '\n')
        self.call('run', False)
        self.assertFalse(self.log.exists())
        self.unchanged()

    def test_changed_policy(self):
        install(self.policy, 'claude')
        self.start(coder=CLAUDE)
        (self.policy/'claude').write_text('/different/client ' + '0'*64)
        self.call('run', False)
        self.assertFalse(self.log.exists())
        self.unchanged()

    def test_relative_config_dir_fails_closed(self):
        install(self.policy, 'claude')
        self.start(advisor=CLAUDE, requests='3')
        with mock.patch.dict(os.environ, CLAUDE_CONFIG_DIR='relative'):
            self.call('run', False)
        self.assertFalse(self.log.exists())
        self.unchanged()

    def test_missing_usage_rejected(self):
        self.rejected(usage=None)

    def test_error_subtype_rejected(self):
        self.rejected(subtype='error_max_turns')

    def test_multi_turn_rejected(self):
        self.rejected(num_turns=2)

    def test_multiple_models_rejected(self):
        self.rejected(modelUsage={'claude-test': {'inputTokens': 1}, 'other': {'inputTokens': 2}})

    def test_missing_pin(self):
        (self.policy/'coder').write_text(CLAUDE)
        self.call('setup', False)

    def test_same_model_across_clients(self):
        install(self.policy, 'claude')
        install(self.policy, 'codex')
        (self.policy/'lead').write_text(CLAUDE)
        (self.policy/'coder').write_text('@codex claude-test')
        self.call('setup', False)

    def test_client_cap(self):
        install(self.policy, 'claude')
        self.start(coder=CLAUDE, caps='@claude 0')
        self.call('run', False)
        self.assertFalse(self.log.exists())
        self.unchanged()

    def test_probe_claude(self):
        import subprocess
        def probe(code):
            result = subprocess.run([integration.APP, 'clients', 'probe', 'claude', '--json'],
                                    cwd=self.root, timeout=15, text=True, capture_output=True)
            self.assertEqual(result.returncode, code, result)
            return {x['command']: x for x in json.loads(result.stdout)['clients']}
        self.assertEqual(probe(1)['claude']['compatibility'], 'invalid-pin')
        install(self.policy, 'claude')
        info = probe(0)
        self.assertEqual(info['claude']['version'], '2.1.314')
        self.assertEqual(info['claude']['compatibility'], 'flags-advertised')
        self.assertEqual(info['claude']['authentication'], 'unknown')
        self.assertEqual(info['codex']['source'], 'PATH')
        install(self.policy, 'claude', flags=FLAGS.replace('--restricted', ''))
        self.assertEqual(probe(1)['claude']['compatibility'], 'unsupported-version')
        self.assertFalse(self.log.exists())


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class InstalledProject(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot

    def test_claude_project_proposal(self):
        self.init(coder=CLAUDE)
        install(self.policy, 'claude', proposal=json.dumps(self.files))
        (self.policy/'structured').touch()
        self.cli('setup', code=1)
        (self.policy/'structured').unlink()
        for cmd in ('setup', 'step', 'authorize', 'run'):
            self.cli(cmd)
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)


if __name__ == '__main__':
    unittest.main()
