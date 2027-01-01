"""Verify individual requirements against the exact final candidate."""
import json
import platform
import unittest
import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux sandbox')
class Criteria(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start
    checks = ("math\tHandles zero\tpython3 -B test_total.py && echo independent > marker\n"
              "manual\tExamples in cents\ttest ! -e marker && grep -F 'Prices in cents' docs/prices.md\n")

    def test_independent_checks_and_repair_with_green_primary_gate(self):
        weak = {**self.files, 'docs/prices.md':'Example: 4'}
        self.init(coder=f'''if grep -q "Latest failure" "$1"; then {projects.emit(self.files)}
else {projects.emit(weak)}; fi''')
        (self.policy/'criteria').write_text(self.checks)
        self.start()
        self.assertIn('Examples in cents',self.cli('plan'))
        self.cli('step')
        self.cli('step')
        self.assertEqual(self.snapshot()['phase'],'revision')
        result = json.loads(self.cli('criteria','--json'))
        self.assertFalse(result['verificationCurrent'])
        self.assertEqual([c['latest'] for c in result['criteria']], ['passed','failed'])
        self.assertEqual([c['assessment'] for c in result['criteria']], ['unconfirmed','failed'])
        self.assertIn('gate=criterion-manual', (self.journal/'test').read_text())
        self.assertNotIn(' reviewing ', self.cli('history'))
        self.cli('run')
        result = json.loads(self.cli('criteria','--json'))
        self.assertTrue(result['verificationCurrent'])
        self.assertEqual([c['baseline'] for c in result['criteria']], ['failed','failed'])
        self.assertEqual(self.cli('criteria').count('failed -> passed'), 2)
        self.assertEqual(self.snapshot()['phase'],'merged')
        record = self.cli('report','--jsonl')
        for seq in (2,7,11):
            self.assertIn(f'"file":"criterion-manual-{seq}"',record)
        mid = self.snapshot()['mission']
        self.cli('archive')
        self.assertEqual(record,self.cli('session',mid,'--jsonl'))

    def test_approval_invalidated_by_policy_or_report_change(self):
        self.init()
        criteria = self.policy/'criteria'
        criteria.write_text(self.checks)
        self.start()
        for _ in range(3):
            self.cli('step')
        self.assertTrue(self.snapshot()['approvalCurrent'])
        log = self.journal/'criterion-math-7'
        saved = log.read_bytes()
        log.write_bytes(b'invented\n')
        self.assertFalse(self.snapshot()['approvalCurrent'])
        self.cli('run',code=1)
        self.assertEqual(self.snapshot()['head'],self.base)
        log.write_bytes(saved)
        criteria.write_text(self.checks.replace('python3 -B test_total.py','true'))
        self.cli('criteria','--json',code=6)
        self.cli('run',code=6)
        criteria.write_text(self.checks)
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'],'merged')

    def test_baseline_is_bound_before_delegation_and_after_acceptance(self):
        self.init()
        (self.policy/'criteria').write_text(self.checks)
        self.start()
        for name in ('baseline','verify-2','criterion-math-2','criteria'):
            f = self.journal/name
            saved = f.read_bytes()
            f.write_bytes(saved+b'changed')
            self.cli('step',code=6)
            self.assertEqual(self.snapshot()['requests'],1)
            f.write_bytes(saved)
        self.cli('run')
        self.assertTrue(self.snapshot()['approvalCurrent'])
        (self.journal/'criterion-manual-2').unlink()
        self.assertFalse(self.snapshot()['approvalCurrent'])
        self.cli('export',code=6)

    def test_malformed_or_ambiguous_policy(self):
        self.init()
        for rows in ('', '../escape\tdesc\ttrue','x\t\ttrue','x\tcheck\t',
                     self.checks+'Math\tduplicate\ttrue',
                     ''.join(f'c{i}\titem\ttrue\n' for i in range(13))):
            (self.policy/'criteria').write_text(rows)
            self.cli('setup',code=1)
            self.assertFalse(self.journal.exists())

    def test_checks_are_not_acceptance_until_review_and_integration(self):
        self.init()
        (self.policy/'criteria').write_text(self.checks)
        self.start()

        def inspect(phase, status):
            before = self.snapshot()['requests']
            report = json.loads(self.cli('criteria', '--json'))
            self.assertEqual(report['phase'], phase)
            self.assertEqual([row['assessment'] for row in report['criteria']], [status]*2)
            self.assertTrue(report['nextAction'])
            self.assertEqual(before, self.snapshot()['requests'])
            return report

        inspect('authorized', 'pending')
        self.cli('step')
        self.cli('step')
        inspect('verified', 'awaiting-review')
        self.cli('step')
        inspect('approved', 'approved')
        review = self.journal/'review'
        accepted = review.read_bytes()
        review.write_bytes(b'changed')
        self.assertFalse(inspect('approved', 'stale')['verificationCurrent'])
        review.write_bytes(accepted)
        self.cli('run')
        self.assertTrue(inspect('merged', 'integrated')['verificationCurrent'])
        self.git('update-ref', 'refs/heads/main', self.base, cwd=self.work)
        self.assertFalse(inspect('merged', 'stale')['verificationCurrent'])

    def test_passing_checks_do_not_hide_a_blocked_review(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo UNABLE
else echo 'TASK resolve'; fi""")
        (self.policy/'criteria').write_text(self.checks)
        self.start()
        self.cli('run', code=5)
        result = json.loads(self.cli('criteria', '--json'))
        self.assertEqual([row['latest'] for row in result['criteria']], ['passed']*2)
        self.assertEqual([row['assessment'] for row in result['criteria']], ['blocked']*2)

    def test_interim_gate_is_not_whole_mission_acceptance(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'TASK fix'; echo 'TASK improve docs'; fi""")
        (self.policy/'criteria').write_text(self.checks)
        self.start()
        for _ in range(2):
            self.cli('step')
        self.assertEqual(self.snapshot()['phase'],'milestone')
        rows=json.loads(self.cli('criteria','--json'))
        self.assertFalse(rows['verificationCurrent'])
        self.assertEqual([c['latest'] for c in rows['criteria']], ['pending','pending'])


if __name__ == '__main__':
    unittest.main()
