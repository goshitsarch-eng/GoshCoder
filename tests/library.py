"""Exercise Coder lookups in a real private project, with no live providers."""
import json
import platform
import unittest

import discovery

PROPOSAL = """echo '{"src/lib/value.txt":"42"}'"""
RULES = 'docs/rules.md'
SKILL = discovery.SKILL


@unittest.skipUnless(platform.system() == 'Linux', 'requires project workspaces')
class Library(unittest.TestCase):
    git = discovery.Discovery.git
    cli = discovery.Discovery.cli

    def setUp(self):
        discovery.Discovery.setUp(self)
        self.policy = self.work/'policy'
        self.library = self.policy/'library'
        self.library.write_text(f'{RULES}\n{SKILL}\n')
        self.events = self.work/'mission'

    def start(self, program):
        (self.policy/'coder').write_text(program)
        for command in ('setup', 'step', 'authorize'):
            self.cli(command)

    def test_stateless_requests_and_independent_review(self):
        self.start(f"""if grep -q 'Use forty-two' "$1"; then
    {PROPOSAL}
elif grep -Fq 'literal [x]*' "$1"; then
    echo 'READ {SKILL} 1 1'
else
    echo 'SEARCH {RULES} [x]*'
fi""")
        self.assertIn(SKILL, self.cli('plan'))
        self.cli('step')
        self.cli('step')
        self.cli('run')
        first = (self.events/'input-5').read_text()
        self.assertNotIn('literal [x]*', first)
        self.assertNotIn('Use forty-two', first)
        self.assertIn('2 "literal [x]*"', (self.events/'input-7').read_text())
        prompt = (self.events/'input-9').read_text()
        self.assertIn('Use forty-two', prompt)
        self.assertIn('literal [x]*', prompt)
        for hidden in ('Run a local check.', 'local dirty edit', '--help'):
            self.assertNotIn(hidden, prompt)
        status = json.loads(self.cli('status', '--json'))
        self.assertEqual(status['requests'], 5)
        self.assertEqual(status['phase'], 'merged')
        self.assertTrue(status['approvalCurrent'])
        self.assertNotIn('Use forty-two', (self.events/'input-13').read_text())

    def test_denied_and_malformed_calls_consume_lookup_allowance(self):
        self.start("""if grep -q 'LIBRARY RESULT 2' "$1"; then
    echo 'READ docs/rules.md 1 41'
elif grep -q 'LIBRARY RESULT 1' "$1"; then
    printf 'SEARCH docs/rules.md literal\\nREAD docs/rules.md 1 2\\n'
else
    echo 'READ src/lib/AGENTS.md 1 2'
fi""")
        self.cli('run', code=5)
        self.assertIn('library-limit', self.cli('history'))
        prompt = (self.events/'input-11').read_text()
        for marker in ('outside the authorized library', 'Invalid range', 'Invalid lookup'):
            self.assertIn(marker, prompt)
        self.assertNotIn('Check pricing.', prompt)
        self.assertNotIn('literal [x]*', prompt)
        self.assertEqual(self.git('rev-parse', 'main', cwd=self.work), self.base)
        self.assertFalse((self.events/'source').exists())

    def test_invalid_catalog_and_structured_mode(self):
        for invalid in ('', RULES+'\n'+RULES, 'docs/*', 'AGENTS.md', discovery.FILE, 'absent',
                        'bin/tool', 'docs/link', 'data/nul', 'docs/../Makefile', 'docs/rules.md:1-2'):
            with self.subTest(catalog=invalid):
                self.library.write_text(invalid)
                self.cli('setup', code=1)
                self.assertFalse(self.events.exists())
        self.library.write_text(RULES)
        (self.policy/'structured').touch()
        self.cli('setup', code=1)

    def test_lookups_reset_at_a_verified_milestone(self):
        (self.policy/'lead').write_text("""if grep -q 'Actual Git diff' "$1"; then
    echo APPROVE
else
    echo 'TASK Set the value.'
    echo 'TASK Add a final newline.'
fi""")
        first = json.dumps({discovery.FILE: '42'})
        second = json.dumps({discovery.FILE: '42\n'})
        self.start(f"""if ! grep -q 'LIBRARY RESULT 3' "$1"; then
    echo 'READ {SKILL} 1 1'
elif grep -q 'Assignment 2:' "$1"; then
    printf '%s' '{second}'
else
    printf '%s' '{first}'
fi""")
        self.cli('run')
        status = json.loads(self.cli('status', '--json'))
        self.assertEqual(status['phase'], 'merged')
        self.assertEqual(status['requests'], 10)
        self.assertEqual(self.cli('history').count(' revision '), 6)

    def test_library_cannot_expand_a_selected_excerpt(self):
        self.context.write_text(RULES+':1-1')
        self.cli('setup', code=1)
        self.assertFalse(self.events.exists())

    def test_catalog_cannot_expand_after_authorization(self):
        self.start('echo READ src/lib/AGENTS.md 1 2')
        self.cli('step')
        self.library.write_text('src/lib/AGENTS.md')
        self.cli('step', code=6)
        self.assertFalse((self.events/'input-7').exists())

    def test_bounded_output_and_no_replay_of_changed_request(self):
        self.library.write_text('large\n'+SKILL)
        self.start('echo READ large 1 1')
        self.cli('step')
        self.cli('step')
        prompt = (self.events/'input-7').read_text()
        self.assertIn('excerpt limit', prompt)
        self.assertNotIn('q'*100, prompt)
        (self.events/'output-5').write_text(f'READ {SKILL} 1 1')
        self.cli('step')
        self.assertNotIn('Use forty-two', (self.events/'input-9').read_text())


if __name__ == '__main__':
    unittest.main()
