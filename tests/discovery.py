"""Local discovery and explicit reference selection against a real snapshot."""
import fcntl
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile
import unittest

APP = Path('goshcoder').resolve()
SKILL = '.agents/skills/prices/SKILL.md'
FILE = 'src/lib/value.txt'
CHECK = 'grep -qx 42 src/lib/value.txt'
LEAD = """if grep -q 'Actual Git diff' "$1"; then
    echo APPROVE
else
    echo 'TASK Set the value using the selected pricing rule.'
fi"""
CODER = """grep -q 'Use forty-two' "$1" && echo '{"src/lib/value.txt":"42"}'"""


@unittest.skipUnless(platform.system() == 'Linux', 'requires project workspaces')
class Discovery(unittest.TestCase):
    def setUp(self):
        area = tempfile.TemporaryDirectory()
        self.addCleanup(area.cleanup)
        self.repo = Path(area.name)/'repo'
        self.work = Path(area.name)/'work'
        self.context = self.work/'policy/context'
        self.repo.mkdir()
        self.git('init', '-qb', 'feature')
        sources = {
            'AGENTS.md': 'Keep the public API.',
            'src/AGENTS.md': 'Only change the assigned paths.',
            'src/lib/AGENTS.md': 'Check pricing.',
            'src/lib2/AGENTS.md': 'Separate component.',
            'src/pyproject.toml': '# pyproject',
            'other/Makefile': 'all:\n\tfalse',
            'Makefile': 'all:\n\tfalse',
            SKILL: 'Use forty-two.\nRun a local check.',
            '.claude/skills/style/SKILL.md': 'Other tool.',
            '.agents/skills/prices/tools/ignored.txt': 'Ignored',
            '.hidden': 'private-value',
            'docs/rules.md': 'literal [x]*\nliteral [x]*\n--help\n\x1b[31m日本語',
            FILE: 'old value',
            'src/readme.md': 'literal [x]*',
            'bin/tool': '#!/bin/sh\nexit 7',
            'data/nul': 'abc\0xyz',
            'large': 'q'*262144,
        }
        for name, content in sources.items():
            path = self.repo/name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        (self.repo/'bin/tool').chmod(0o755)
        (self.repo/'docs/link').symlink_to('../.hidden')
        self.git('add', '.')
        self.git('-c', 'maintenance.auto=false', '-c', 'user.name=Tester',
                 '-c', 'user.email=t@example.invalid', 'commit', '-qm', 'base')
        self.base = self.git('rev-parse', 'HEAD')
        (self.repo/SKILL).write_text('local dirty edit')
        (self.repo/'untracked').write_text('literal [x]*')
        self.cli('mission', self.work, 'feature', 'Apply the rule', CHECK, LEAD, CODER,
                 FILE, cwd=self.repo)

    def test_detect_checks_without_executing_or_changing_policy(self):
        (self.repo/'Makefile').write_text('test:\n\ttouch SIDE_EFFECT\ncheck:=value\n')
        (self.repo/'src/package.json').write_text(json.dumps({
            'scripts': {'test': 'echo anything; touch SIDE_EFFECT', 'lint': 'lint',
                        'build': 17, 'other': 'echo ignored'}
        }))
        self.git('add','Makefile','src/package.json')
        self.git('-c','user.email=user@example.invalid','-c','user.name=test',
                 'commit','-qm','build commands')
        other = self.repo.parent/'new project'
        self.cli('mission',other,'feature','Apply the rule',CHECK,LEAD,CODER,FILE,cwd=self.repo)
        data = json.loads(self.cli('discover','checks','--json',cwd=other))
        self.assertEqual([r['command'] for r in data['suggestions']],
                         ['make test','cd src/ && npm run test','cd src/ && npm run lint',
                          'cd src/ && python3 -m pytest'])
        self.assertNotIn('SIDE_EFFECT',self.cli('discover','checks',cwd=other))
        self.assertFalse((self.repo/'SIDE_EFFECT').exists())
        self.assertEqual((other/'policy/verify').read_text(),CHECK)
        self.assertFalse((other/'mission').exists())
        self.assertNotIn('make test',self.cli('discover','checks'))

    def git(self, *args, cwd=None):
        return subprocess.check_output(['git', *args], cwd=cwd or self.repo, text=True).strip()

    def cli(self, *args, code=0, cwd=None):
        result = subprocess.run([APP, *args], cwd=cwd or self.work, capture_output=True,
                                timeout=20, text=True)
        self.assertEqual(result.returncode, code, (args, result.stdout[-300:], result.stderr))
        return result.stdout

    def refreshed_snapshot(self, *paths):
        self.git('add', '-A', '--', *paths)
        self.git('-c', 'maintenance.auto=false', '-c', 'user.name=Tester',
                 '-c', 'user.email=t@example.invalid', 'commit', '-qm', 'guide fixtures')
        self.work = self.work.with_name(self.work.name + '-next')
        self.context = self.work/'policy/context'
        self.cli('mission', self.work, 'feature', 'Apply the rule', CHECK, LEAD, CODER,
                 FILE, cwd=self.repo)

    def test_instructions_preserve_ranges_and_snapshot(self):
        (self.repo/'src/AGENTS.md').write_text('First selected rule.\nKeep second line private.')
        self.refreshed_snapshot('src/AGENTS.md')
        (self.repo/'src/lib/AGENTS.md').write_text('Dirty guide.')
        self.cli('discover', 'clear')
        self.cli('discover', 'attach', SKILL+':1-1', 'src/AGENTS.md:1-1')
        expected = [SKILL+':1-1', 'src/AGENTS.md:1-1', 'AGENTS.md', 'src/lib/AGENTS.md']
        message = self.cli('discover', 'instructions')
        self.assertIn('src/AGENTS.md:1-1', message)
        self.assertNotIn('First selected rule', message)
        self.assertEqual(self.context.read_text().splitlines(), expected)
        self.assertEqual(json.loads(self.cli('discover', '--json'))['selected'], expected)
        before = self.context.stat()
        self.cli('discover', 'instructions')
        self.assertEqual(before.st_ino, self.context.stat().st_ino)
        self.cli('discover', 'instructions', 'extra', code=2)
        self.cli('setup')
        self.cli('discover', 'instructions', code=1)
        for action in ['step', 'authorize', 'run']:
            self.cli(action)
        for event in (2, 5, 9):
            prompt = (self.work/f'mission/input-{event}').read_text()
            for rule in ['First selected rule.', 'Keep the public API.', 'Check pricing.']:
                self.assertIn(rule, prompt)
            for rule in ['second line private', 'Dirty guide.', 'Separate component.']:
                self.assertNotIn(rule, prompt)

    def test_instructions_cover_new_and_removable_ancestors_once(self):
        (self.work/'policy/files').write_text(
            FILE+'\nsrc/lib/new/source.txt\n-src/lib2/old.txt\nnew/future.txt\n')
        self.cli('discover', 'instructions')
        self.assertEqual(self.context.read_text().splitlines(),
                         ['AGENTS.md', 'src/AGENTS.md', 'src/lib/AGENTS.md', 'src/lib2/AGENTS.md'])

    def test_refuse_mixed_permissions(self):
        files = self.work/'policy/files'
        previous = self.context.read_bytes()
        files.write_text(FILE+'\n-src/lib/AGENTS.md\n')
        self.assertIn('writable', self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_bytes(), previous)
        files.write_text(FILE+'\n')
        (self.work/'policy/library').write_text('src/lib/AGENTS.md\n')
        self.assertIn('policy/library', self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_bytes(), previous)

    def test_refuse_non_regular_binary_and_ambiguous_guides(self):
        guide = 'src/lib/AGENTS.md'
        path = self.repo/guide
        for content in (b'binary\0data', b'\xff', b'q'*262145):
            path.write_bytes(content)
            self.refreshed_snapshot(guide)
            self.assertIn(guide, self.cli('discover', 'instructions', code=1))
            self.assertEqual(self.context.read_text(), 'AGENTS.md')
        path.write_text('Run')
        path.chmod(0o755)
        self.refreshed_snapshot(guide)
        self.assertIn(guide, self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_text(), 'AGENTS.md')
        path.unlink()
        path.symlink_to('../../.hidden')
        self.refreshed_snapshot(guide)
        self.assertIn(guide, self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_text(), 'AGENTS.md')
        path.unlink()
        path.write_text('One')
        (self.repo/'src/lib/agents.md').write_text('Two')
        self.refreshed_snapshot('src/lib')
        self.assertIn('Ambiguous', self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_text(), 'AGENTS.md')

    def test_invalid_prior_selection_is_not_rewritten(self):
        for before in (b'AGENTS.md\nAGENTS.md', b'src/AGENTS.md:2-1', b'missing'):
            self.context.write_bytes(before)
            self.assertIn('Check paths', self.cli('discover', 'instructions', code=1))
            self.assertEqual(self.context.read_bytes(), before)

    def test_directory_cannot_be_a_guide(self):
        guide = self.repo/'src/lib/AGENTS.md'
        guide.unlink()
        guide.mkdir()
        (guide/'child').write_text('Never attach directory contents.')
        self.refreshed_snapshot('src/lib/AGENTS.md')
        message = self.cli('discover', 'instructions', code=1)
        self.assertIn('src/lib/AGENTS.md', message)
        self.assertEqual(self.context.read_text(), 'AGENTS.md')

    def test_atomic_combined_reference_limits(self):
        names = [f'docs/{i}.md' for i in range(14)]
        for path in names:
            (self.repo/path).write_text('Other references')
        self.refreshed_snapshot(*names)
        self.cli('discover', 'attach', *names)
        previous = self.context.read_bytes()
        self.assertIn('16', self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_bytes(), previous)
        self.cli('discover', 'clear')
        self.cli('discover', 'attach', *names[:-1])
        self.cli('discover', 'instructions')
        self.assertEqual(len(self.context.read_text().splitlines()), 16)
        (self.repo/'src/lib/AGENTS.md').write_text('"'*131072)
        self.refreshed_snapshot('src/lib/AGENTS.md')
        self.assertIn('256 KiB', self.cli('discover', 'instructions', code=1))
        self.assertEqual(self.context.read_text(), 'AGENTS.md')

    def test_no_instructions_no_implicit_context(self):
        names = ['AGENTS.md', 'src/AGENTS.md', 'src/lib/AGENTS.md']
        for name in names:
            (self.repo/name).unlink()
        self.refreshed_snapshot(*names)
        self.assertIn('No applicable', self.cli('discover', 'instructions'))
        self.assertFalse(self.context.exists())

    def test_selected_range_only(self):
        self.cli('discover', 'attach', FILE+':1-1', code=1)
        for bounds in ('0-1', '1-9', '2-1', '1-1:2-2'):
            self.cli('discover', 'attach', SKILL+':'+bounds, code=1)
        self.cli('discover', 'attach', SKILL+':1-1')
        self.assertEqual(self.cli('discover', 'show', SKILL+':1-1').strip(), 'Use forty-two.')
        self.cli('setup')
        self.cli('step')
        prompt = (self.work/'mission/input-2').read_text()
        self.assertIn('Use forty-two.', prompt)
        self.assertNotIn('Run a local check.', prompt)

    def test_inventory_only_shows_applicable_guides_and_metadata(self):
        output = self.cli('discover')
        self.assertIn('src/lib/AGENTS.md', output)
        self.assertNotIn('Use forty-two', output)
        data = json.loads(self.cli('discover', '--json'))
        self.assertEqual(data['base'], self.base)
        self.assertEqual(data['selected'], ['AGENTS.md'])
        self.assertEqual({r['path']: r['kind'] for r in data['discovered']}, {
            'Makefile': 'build', 'src/pyproject.toml': 'build', SKILL: 'skill',
            '.claude/skills/style/SKILL.md': 'skill', 'AGENTS.md': 'instructions',
            'src/AGENTS.md': 'instructions', 'src/lib/AGENTS.md': 'instructions',
        })
        self.assertFalse((self.work/'mission').exists())

    def test_search_is_literal_scoped_and_local(self):
        paths = self.cli('discover', 'search', '[x]*')
        self.assertEqual(paths.splitlines(), ['docs/rules.md  2', 'src/readme.md  1'])
        self.assertEqual(self.cli('discover', 'search', '--help', 'docs'), 'docs/rules.md  1\n')
        self.assertEqual(self.cli('discover', 'search', 'forty-two', SKILL), SKILL+'  1\n')
        self.cli('discover', 'search', 'private-value', code=1)
        self.cli('discover', 'search', 'dirty edit', code=1)
        self.cli('discover', 'search', 'bad\npattern', code=2)
        self.cli('discover', 'search', 'literal', '../', code=2)
        shown = self.cli('discover', 'show', 'docs/rules.md')
        self.assertIn('日本語', shown)
        self.assertNotIn('\x1b', shown)
        self.assertIn('forty-two', self.cli('discover', 'show', SKILL))
        self.assertEqual(self.context.read_text(), 'AGENTS.md')

    def test_only_selected_text_reaches_the_team(self):
        self.cli('discover', 'clear')
        self.assertFalse(self.context.exists())
        self.cli('discover', 'attach', SKILL, 'src/AGENTS.md')
        self.assertEqual(self.context.read_text().splitlines(), [SKILL, 'src/AGENTS.md'])
        self.cli('setup')
        self.cli('discover', 'clear', code=1)
        self.cli('discover', 'attach', 'docs/rules.md', code=1)
        for action in ['step', 'authorize', 'run']:
            self.cli(action)
        self.assertEqual(self.git('show', 'main:'+FILE, cwd=self.work), '42')
        for event in (2, 5, 9):
            prompt = (self.work/f'mission/input-{event}').read_text()
            self.assertIn('Use forty-two.', prompt)
            self.assertIn('Only change the assigned paths.', prompt)
            for unwanted in ['Keep the public API.', 'Check pricing.', 'local dirty edit']:
                self.assertNotIn(unwanted, prompt)
        self.assertIn('old value', self.cli('discover', 'show', FILE))
        self.assertEqual(self.git('show', 'HEAD:'+FILE), 'old value')

    def test_rejected_selection_is_atomic(self):
        for path in ('../docs', '.hidden', '.agents/skills/../SKILL.md',
                     '.agents/skills/prices/tools/ignored.txt', 'docs/rules.md\nextra'):
            self.cli('discover', 'attach', path, code=2)
        for path in ('AGENTS.md', FILE, 'bin/tool', 'docs/link', 'large', 'data/nul', 'absent'):
            self.cli('discover', 'attach', SKILL, path, code=1)
            self.assertEqual(self.context.read_text(), 'AGENTS.md')
        self.cli('discover', 'show', 'docs/link', code=1)
        self.cli('discover', 'attach', *(['docs/rules.md']*16), code=1)
        self.cli('discover', 'attach', SKILL)
        self.cli('setup')
        self.context.write_text('docs/rules.md')
        self.cli('step', code=6)
        self.assertFalse((self.work/'mission/input-2').exists())

    def test_workspace_lock_and_local_symlinks(self):
        handle = os.open(self.work, os.O_RDONLY)
        try:
            fcntl.flock(handle, fcntl.LOCK_EX)
            self.cli('discover', 'clear', code=3)
            self.cli('discover', 'instructions', code=3)
        finally:
            os.close(handle)
        self.context.unlink()
        self.context.symlink_to(self.repo/'docs/rules.md')
        self.cli('discover', 'clear', code=1)
        self.cli('discover', 'attach', SKILL, code=1)
        self.cli('discover', 'instructions', code=1)
        self.assertTrue(self.context.is_symlink())
        self.cli('discover', cwd=self.repo, code=1)


if __name__ == '__main__':
    unittest.main()
