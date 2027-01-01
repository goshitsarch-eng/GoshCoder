"""Intermediate reviews never grant final approval, even across restarts."""
import platform
import unittest
import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Cadence(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def prepare(self, interval, interim='echo APPROVE', finance=False, confirm=False):
        first = {k:v for k,v in self.files.items() if k != 'docs/prices.md'}
        lead = f"""if grep -q 'Intermediate review' "$1"; then
    {interim}
elif grep -q 'Actual Git diff' "$1"; then
    grep -q 'gate=final' "$1" && echo APPROVE || echo 'UNABLE Missing final gate'
else
    echo 'TASK Implement arithmetic and test zero'
    echo 'TASK Document units'
    echo 'TASK Add a worked example'
fi"""
        coder = f"""if grep -q 'Assignment 3:' "$1"; then
    {projects.emit({'docs/prices.md':self.files['docs/prices.md']})}
elif grep -q 'Assignment 2:' "$1"; then
    if grep -q 'Use explicit addition' "$1"; then
        {projects.emit({'src/total.py':'def total(a,b): return a + b','docs/prices.md':'Amounts in whole cents.'})}
    else {projects.emit({'docs/prices.md':'Amounts in whole cents.'})}
    fi
else
    {projects.emit(first)}
fi"""
        self.init(lead=lead, coder=coder)
        (self.policy/'review-every').write_text(str(interval))
        (self.policy/'final').write_text('grep -q "Example: 4" docs/prices.md')
        if confirm:
            (self.policy/'confirm').write_text('python3 check.py')
        if finance:
            (self.policy/'finance').write_text('mission 500\nlead 50 300\ncoder 10 100\n')
        self.start()

    def test_all_assignments_separate_acceptance(self):
        self.prepare(1, finance=True)
        for _ in range(2):
            self.cli('step')
        status = self.snapshot()
        self.assertTrue(status['verificationCurrent'])
        self.assertFalse(status['approvalCurrent'])
        self.assertEqual(status['phase'], 'verified')
        self.cli('step')
        status = self.snapshot()
        self.assertEqual(status['phase'], 'milestone')
        self.assertFalse(status['approvalCurrent'])
        self.assertFalse(status['verificationCurrent'])
        self.assertEqual(status['completedAssignments'], 1)
        self.cli('merge', code=1)
        self.assertEqual(status['head'], self.base)
        self.cli('resume')
        status = self.snapshot()
        self.assertEqual(status['phase'], 'merged')
        self.assertEqual(status['requests'], 7)
        self.assertTrue(status['approvalCurrent'])
        self.assertEqual(status['reservedMicrousd'], 230)
        self.assertEqual(self.cli('history').count(' reviewing '), 3)
        self.assertEqual(self.cli('history').count(' approved '), 1)
        self.assertEqual(len(list(self.journal.glob('final-*'))), 2)

    def test_rejection_and_repair_before_checkpoint(self):
        self.prepare(2, '''if grep -q 'a + b' "$1"; then echo APPROVE
    else echo 'REVISE Use explicit addition'; fi''')
        self.cli('run')
        status = self.snapshot()
        self.assertEqual(status['requests'], 8)
        self.assertEqual(status['phase'], 'merged')
        self.assertEqual(self.cli('history').count(' reviewing '), 3)
        self.assertEqual(self.cli('history').count(' milestone '), 2)
        self.assertIn('review-rejected', self.cli('history'))
        self.assertIn('a + b', self.git('show', 'main:src/total.py', cwd=self.work))

    def test_zero_is_final_only(self):
        self.prepare(0)
        self.cli('run')
        self.assertEqual(self.snapshot()['requests'], 5)
        self.assertEqual(self.cli('history').count(' reviewing '), 1)

    def test_confirmation_then_fresh_final_review(self):
        self.prepare(2, """if grep -q 'gate=confirm' "$1"; then echo APPROVE
    else echo VERIFY; fi""", confirm=True)
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.cli('history').count(' confirming '), 1)
        self.assertEqual(self.cli('history').count(' reviewing '), 3)

    def test_interval_change_invalidates_authorization(self):
        self.prepare(2)
        (self.policy/'review-every').write_text('0')
        self.cli('run', code=6)

    def test_report_change_blocks_intermediate_call(self):
        self.prepare(1)
        self.cli('step')
        self.cli('step')
        (self.journal/'verify-7').write_text('wrong')
        self.cli('run', code=1)
        self.assertEqual(self.snapshot()['requests'], 2)
        self.assertEqual(self.snapshot()['head'], self.base)

    def test_invalid_interval(self):
        self.init()
        for value in ['', '-1', '257', 'one', '1 2']:
            (self.policy/'review-every').write_text(value)
            self.cli('setup', code=1)
            self.assertFalse(self.journal.exists())


if __name__ == '__main__':
    unittest.main(verbosity=2)
