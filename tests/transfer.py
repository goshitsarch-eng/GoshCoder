"""Reconcile against a moved source without mutating either previous branch."""
import json
import platform
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project verifier')
class Reconciliation(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def finish(self, **kwargs):
        self.init(**kwargs)
        self.start()
        self.cli('run')
        self.old = self.snapshot()
        self.assertTrue(self.old['approvalCurrent'])
        self.next = self.root/'fresh workspace'

    def move(self, name='upstream', text='independent'):
        (self.repo/name).write_text(text)
        self.git('add', name)
        self.git('-c', 'user.name=Upstream', '-c', 'user.email=up@example.invalid',
                 'commit', '-qm', 'target advanced', '--', name)
        self.latest = self.git('rev-parse', 'HEAD')
        self.cli('export', code=6)

    def transfer(self):
        before = self.git('status', '--porcelain')
        self.cli('reconcile', self.next)
        self.assertEqual(before, self.git('status', '--porcelain'))
        self.assertEqual(self.old, self.snapshot())
        self.assertFalse((self.next/'mission').exists())
        self.assertEqual(self.git('rev-parse','main',cwd=self.next), self.latest)
        self.previous = self.work
        self.work = self.next
        self.policy, self.journal = self.work/'policy', self.work/'mission'

    def test_nonoverlap_rechecks_and_rereviews(self):
        self.finish()
        self.move()
        self.transfer()
        self.cli('setup')
        self.cli('run',code=7)
        self.assertIn('Reapply this exact change', self.cli('plan'))
        self.assertNotEqual(self.old['mission'],self.snapshot()['mission'])
        self.assertFalse(self.snapshot()['approvalCurrent'])
        self.cli('authorize')
        self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'generated')
        self.cli('run')
        history = self.cli('history')
        self.assertNotIn(' coding ', history)
        self.assertIn(' testing ', history)
        self.assertIn(' reviewing ', history)
        self.assertEqual(self.snapshot()['requests'], 2)
        self.assertEqual(self.snapshot()['phase'], 'merged')
        ref = self.cli('export').strip()
        self.assertEqual(self.git('rev-parse',ref+'^'), self.latest)
        self.assertEqual(self.git('show',ref+':upstream'),'independent')
        self.assertNotIn('obsolete',self.git('ls-tree','--name-only',ref))
        self.assertEqual(self.git('status','--porcelain'),self.dirty)

    def test_overlap_goes_back_to_coder(self):
        update = {**self.files,'src/total.py':'# upstream rule\ndef total(a,b): return a+b\n'}
        self.finish(coder=f"""if grep -q 'Old diff' "$1"; then {projects.emit(update)}
else {projects.emit(self.files)}; fi""")
        self.move('src/total.py','# upstream rule\ndef total(a,b): return b-a\n')
        self.transfer()
        self.start()
        self.assertIn('src/total.py',(self.policy/'transfer').read_text().splitlines()[1:])
        self.cli('run')
        self.assertIn(' coding ', self.cli('history'))
        self.assertIn('upstream rule',(self.journal/'input-5').read_text())
        self.assertIn('Old diff',(self.journal/'input-9').read_text())
        self.assertEqual(self.git('show','main:src/total.py',cwd=self.work),
                         update['src/total.py'].strip())

    def test_failed_replay_repaired_in_new_checkout(self):
        fixed = {**self.files,'docs/prices.md':'Example: 4 + 3 = 7. Changed units.\n'}
        self.finish(coder=f"""if grep -q 'Latest failure' "$1"; then {projects.emit(fixed)}
else {projects.emit(self.files)}; fi""")
        self.move('check.py','assert "Changed units" in open("docs/prices.md").read()\n')
        self.transfer()
        self.start()
        self.cli('run')
        history=self.cli('history')
        self.assertEqual(history.count(' testing '),2)
        self.assertIn(' verification-exit-1',history)
        self.assertEqual(self.snapshot()['phase'],'merged')

    def test_stale_transfer_or_second_source_move(self):
        self.finish()
        self.move()
        self.transfer()
        self.start()
        old = (self.policy/'changes').read_text()
        (self.policy/'changes').write_text('{}')
        self.cli('run', code=6)
        (self.policy/'changes').write_text(old)
        self.cli('run')
        self.move('further')
        self.assertEqual(self.git('branch','--list','goshcoder/*'),'')

    def test_stale_draft_cannot_start(self):
        self.finish()
        self.move()
        self.transfer()
        self.git('-c', 'user.name=Upstream', '-c', 'user.email=up@example.invalid',
                 'commit', '--allow-empty', '-qm', 'second move')
        self.cli('setup', code=1)
        self.assertFalse((self.journal/'events/1').exists())

    def test_updated_objective_requires_new_implementation(self):
        self.finish()
        self.move()
        self.transfer()
        self.start()
        self.cli('amend', 'Document the acceptance example.')
        self.cli('run', code=7)
        self.cli('authorize')
        self.cli('run')
        self.assertIn(' coding ', self.cli('history'))
        self.assertEqual(self.snapshot()['phase'], 'merged')

    def test_refuses_bad_destinations_and_invalid_evidence(self):
        self.finish()
        self.cli('reconcile',self.next,code=6)
        self.move()
        for path in ('relative', self.root, self.repo/'nested', self.work/'nested'):
            self.cli('reconcile',path,code=1)
        self.assertFalse((self.repo/'nested').exists())
        (self.journal/'review').write_text('APPROVE altered')
        self.cli('reconcile',self.next,code=6)
        self.assertFalse(self.next.exists())

    def test_unchanged_scoped_file_preserves_incoming_edit(self):
        self.finish(paths=['src/total.py','test_total.py','docs/prices.md','-obsolete','AGENTS.md'])
        self.move('AGENTS.md','Other rules still apply. Use whole cents.\n')
        self.transfer()
        self.assertNotIn('AGENTS.md',json.loads((self.policy/'changes').read_text()))
        self.start()
        self.cli('run')
        self.assertEqual(self.git('show','main:AGENTS.md',cwd=self.work),
                         'Other rules still apply. Use whole cents.')


if __name__ == '__main__':
    unittest.main(verbosity=2)
