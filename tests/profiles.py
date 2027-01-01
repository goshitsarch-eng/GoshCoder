"""Project defaults, operator overrides and the pre-setup command boundary."""
import fcntl
import os
import platform
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project fixtures')
class Profiles(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot

    def policy_files(self):
        return {p.name: p.read_bytes() for p in self.policy.iterdir() if p.name != 'profile'}

    def test_preset_table_and_custom_round_trip(self):
        self.init(requests=4)
        # Preserve operator-managed spending and model settings even when
        # the project draft has settings that still need work before setup.
        for name, raw in [('finance', b'mission 1100\n'), ('tokens', b'10 100\n'),
                          ('caps', b'lead 1\n'), ('operator-note', b'unchanged')]:
            (self.policy/name).write_bytes(raw)
        original = self.policy_files()
        selector = self.policy/'profile'
        for preset, revisions, decisions, interval in [('economy', 2, 1, 0), ('balanced', 6, 6, 3),
                                                        ('quality', 8, 12, 1), ('sustained', 5, 24, 10)]:
            with self.subTest(profile=preset):
                result = self.cli('profile', preset)
                self.assertIn(f'revisions  {revisions}', result)
                self.assertIn(f'arbitrations  {decisions}', result)
                self.assertIn(f'review-every  {interval}', result)
                self.assertEqual(selector.read_text(), preset+'\n')
                self.assertEqual(selector.stat().st_mode & 0o077, 0)
                self.assertEqual(original, self.policy_files())
                self.assertFalse(self.journal.exists())
        self.cli('profile', 'custom')
        self.cli('profile', 'custom')
        self.assertFalse(selector.exists())
        self.assertEqual(original, self.policy_files())
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)

    def test_explicit_settings_win_and_profile_is_pinned(self):
        self.init(requests=6)
        for name, value in [('revisions', '0'), ('arbitrations', '8'), ('review-every', '2')]:
            (self.policy/name).write_text(value+'\n')
        original = self.policy_files()
        result = self.cli('profile', 'economy')
        for name in ('revisions', 'arbitrations', 'review-every'):
            self.assertIn('overridden by policy/'+name, result)
        self.cli('profile', 'custom')
        self.assertEqual(self.policy_files(), original)
        self.cli('profile', 'sustained')
        self.cli('setup')
        self.cli('step')
        plan = self.cli('plan')
        self.assertIn('Revisions per assignment 0', plan)
        self.assertIn('Arbitrations per mission 8', plan)
        self.assertIn('Review every 2 assignment', plan)
        self.assertEqual(self.snapshot()['limit'], 6)
        previous = (self.journal/'head').read_bytes()
        for change in ('custom', 'economy'):
            self.cli('profile', change, code=1)
        selector = self.policy/'profile'
        self.assertEqual(selector.read_text(), 'sustained\n')
        self.assertEqual(self.policy_files(), original)
        # Pin the selector itself even if every value has an explicit override.
        selector.write_text('balanced\n')
        self.assertFalse(self.snapshot()['policyMatches'])
        self.cli('authorize', code=6)
        self.assertEqual((self.journal/'head').read_bytes(), previous)

    def test_selected_defaults_reach_the_plan(self):
        self.init()
        self.cli('profile', 'balanced')
        self.cli('setup')
        self.cli('step')
        plan = self.cli('plan')
        self.assertIn('Revisions per assignment 6', plan)
        self.assertIn('Arbitrations per mission 6', plan)
        self.assertIn('Profile balanced', plan)
        self.assertIn('Review every 3 assignment', plan)
        self.assertEqual(self.snapshot()['requests'], 1)

    def test_quality_requests_intermediate_and_final_review(self):
        lead = """if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'TASK Implement total and test zero'; echo 'TASK Document cents'; fi"""
        first = {k:v for k,v in self.files.items() if k != 'docs/prices.md'}
        coder = f"""if grep -q 'Assignment 2:' "$1"; then
    {projects.emit({'docs/prices.md':self.files['docs/prices.md']})}
else
    {projects.emit(first)}
fi"""
        self.init(lead=lead, coder=coder, requests=5)
        self.cli('profile', 'quality')
        for stage in ('setup', 'step', 'authorize', 'run'):
            self.cli(stage)
        status = self.snapshot()
        self.assertEqual(status['phase'], 'merged')
        self.assertEqual(status['limit'], 5)
        self.assertEqual(status['requests'], 5)
        self.assertEqual(self.cli('history').count(' reviewing '), 2)

    def test_invalid_explicit_limit_cannot_fall_back_to_a_profile(self):
        self.init()
        self.cli('profile', 'quality')
        for name, value in [('revisions', '101'), ('arbitrations', '1001'),
                            ('review-every', '257'), ('revisions', '')]:
            with self.subTest(name=name, value=value):
                override = self.policy/name
                override.write_text(value)
                self.cli('setup', code=1)
                self.assertFalse(self.journal.exists())
                self.assertEqual(override.read_text(), value)
                override.unlink()

    def test_refuse_malformed_and_linked_records(self):
        self.init()
        selector = self.policy/'profile'
        for raw in ('', 'unknown', ' economy', 'quality\nextra', 'custom', 's'*100):
            with self.subTest(raw=raw):
                selector.write_text(raw)
                self.cli('profile', 'custom', code=1)
                self.cli('profile', 'quality', code=1)
                self.cli('setup', code=1)
                self.assertEqual(selector.read_text(), raw)
                self.assertFalse(self.journal.exists())
        selector.unlink()
        target = self.root/'external'
        selector.symlink_to(target)
        for linked in (False, True):
            if linked:
                target.write_text('economy')
            self.cli('profile', 'quality', code=1)
            self.cli('profile', 'custom', code=1)
            self.cli('setup', code=1)
            self.assertTrue(selector.is_symlink())
            self.assertFalse(self.journal.exists())
        self.assertEqual(target.read_text(), 'economy')

    def test_usage_workspace_and_lock(self):
        self.init()
        for arguments in [(), ('../bad',), ('economy', 'extra'), ('Economy',)]:
            self.cli('profile', *arguments, code=2)
        self.cli('profile', 'quality', cwd=self.repo, code=1)
        lock = os.open(self.work, os.O_RDONLY | os.O_DIRECTORY)
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.cli('profile', 'quality', code=3)
        finally:
            os.close(lock)
        self.assertFalse((self.policy/'profile').exists())
        self.policy.rename(self.work/'hidden')
        self.policy.symlink_to(self.work/'hidden', target_is_directory=True)
        self.cli('profile', 'quality', code=1)
        self.assertFalse((self.policy/'profile').exists())


if __name__ == '__main__':
    unittest.main()
