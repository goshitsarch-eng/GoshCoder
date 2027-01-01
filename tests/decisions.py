"""Policy-bound checks and technical decisions using only Lead and Coder."""
import json
import platform
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Decisions(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def test_stale_amendment_guard(self):
        self.init()
        self.start()
        def head():
            return (self.journal/'head').read_text().split()[1]
        previous = head()
        self.cli('step')
        self.cli('step')
        now = head()
        self.cli('amend', '--at', previous, stdin='Rejected change', code=6)
        self.cli('amend', '--at', '', stdin='Invalid change', code=2)
        self.assertEqual(head(), now)
        self.cli('amend', '--at', now, stdin='Bound change')
        self.assertIn('Bound change', json.loads(self.cli('report'))['amendments'])
        self.assertNotIn('Rejected change', json.loads(self.cli('report'))['amendments'])

    def test_amend_is_additive_and_requires_fresh_authorization(self):
        self.init()
        self.start()
        self.cli('step')
        self.cli('step')
        old = self.snapshot()
        self.assertTrue(old['verificationCurrent'])
        first = (self.journal/'plan').read_bytes()
        self.cli('amend', '-', stdin="Include a worked example for four cents.")
        amended = self.snapshot()
        self.assertEqual(amended['phase'], 'amended')
        self.assertFalse(amended['verificationCurrent'])
        self.assertEqual(amended['requests'], old['requests'])
        self.cli('run', code=7)
        brief = self.cli('plan')
        self.assertIn(projects.OBJECTIVE, brief)
        self.assertIn("worked example", brief)
        self.assertEqual((self.journal/'plan').read_bytes(), first)
        self.cli('authorize')
        self.cli('run')
        current = self.snapshot()
        self.assertEqual(current['requests'], 5)
        self.assertEqual(current['phase'], 'merged')
        report = json.loads(self.cli('report'))
        self.assertIn('worked example', report['amendments'])
        self.assertIn('worked example', (self.journal / f"input-{report['decisions'][-1]}").read_text())
        self.cli('amend', 'Too late', code=1)
        self.cli('archive')
        self.assertEqual(report, json.loads(self.cli('session', current['mission'])))
        self.cli('restore', current['mission'])
        (self.journal/f"terms-{amended['event']}").write_text('not the approved change')
        self.cli('status', '--json', code=4)

    def test_replan_preserves_milestone(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
elif grep -q 'Provisional work retained' "$1"; then echo 'TASK document the retained example'
else echo 'TASK implement addition'; echo 'TASK write docs'; fi""")
        self.start()
        self.cli('step')
        self.cli('step')
        first = json.loads(self.cli('report'))
        self.assertEqual(first['tasks'][0]['state'], 'provisional')
        self.cli('amend', 'Change the explanation.')
        self.cli('step')
        plan = json.loads(self.cli('report'))
        self.assertEqual(plan['tasks'][0], first['tasks'][0])
        self.assertIn('retained example', plan['tasks'][1]['assignment'])
        self.assertEqual(first['checkpointTree'], plan['checkpointTree'])
        self.cli('authorize')
        self.cli('run')
        self.assertEqual(self.snapshot()['completedAssignments'], 2)

    def test_fresh_review_and_create_prompt(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'Working note: deliberately hidden'; echo 'TASK Fix and test the calculation'; fi""")
        (self.policy/'local-timeout').write_text('601')
        self.cli('setup', code=1)
        (self.policy/'local-timeout').write_text('120')
        self.start()
        (self.policy/'local-timeout').write_text('119')
        self.cli('run', code=6)
        (self.policy/'local-timeout').write_text('120')
        self.cli('run')
        coder = (self.journal/'input-5').read_text()
        reviewer = (self.journal/'input-9').read_text()
        self.assertIn('CREATE "test_total.py" from scratch', coder)
        self.assertNotIn('"test_total.py":null', coder)
        self.assertIn('deliberately hidden', coder)
        self.assertNotIn('deliberately hidden', reviewer)
        self.assertIn('Fix and test', reviewer)
        for part in ('Actual Git diff', 'exit=0', 'Use whole cents', projects.OBJECTIVE):
            self.assertIn(part, reviewer)

    def test_failure_sets_and_regression(self):
        self.init(check="""echo 'GOSH_FAIL current'
test ! -f test_total.py || echo 'FAIL: regression'
exit 1""")
        (self.policy/'final').write_text('test ! -f test_total.py')
        self.start()
        self.cli('step')
        self.cli('step')
        summary = (self.journal/'test').read_text()
        self.assertIn('comparison=changed-failure priorIds=1 newIds=1', summary)
        self.assertIn('comparison=new-failure', summary)
        self.assertEqual(self.snapshot()['phase'], 'revision')

    def test_repeated_failure_is_still_blocking(self):
        self.init(check="echo 'ERROR: unable to price'; exit 1")
        self.start()
        self.cli('step')
        self.cli('step')
        self.assertIn('comparison=same-failure priorIds=1 newIds=0',
                      (self.journal/'test').read_text())
        self.assertFalse(self.snapshot()['verificationCurrent'])

    def test_weakened_assertion_flagged_for_review(self):
        (self.repo/'test_total.py').write_text('assert 1 == 1\n')
        self.git('add', 'test_total.py')
        self.commit('baseline assertion')
        self.init()
        self.start()
        self.cli('run')
        self.assertIn('Possible removal of checks', (self.journal/'input-9').read_text())
        self.assertIn('comparison=passed-after-failure', (self.journal/'test').read_text())

    def test_separate_final_check_needs_correction(self):
        weak = {**self.files, 'docs/prices.md': 'Incomplete'}
        self.init(coder=f"""if grep -q 'Latest failure' "$1"; then {projects.emit(self.files)}
else {projects.emit(weak)}; fi""", check=projects.CHECK+' && touch flag')
        (self.policy/'final').write_text('test ! -e flag && grep -q Example docs/prices.md')
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 4)
        self.assertIn('gate=final', (self.journal/'report-7').read_text())
        self.assertIn('gate=final', (self.journal/'input-13').read_text())
        self.assertIn('exit=0', (self.journal/'test').read_text())

    def test_review_can_request_only_authorized_additional_check(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then
  grep -q 'gate=confirm' "$1" && echo APPROVE || echo VERIFY
else echo 'TASK fix'; fi""")
        (self.policy/'confirm').write_text('echo independent-evidence')
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 4)
        self.assertEqual(self.cli('history').count(' confirming '), 1)
        self.assertIn('independent-evidence', (self.journal/'test').read_text())
        self.assertIn('gate=verify', (self.journal/'test').read_text())

    def test_confirm_reentry_and_complete_logs(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then
  grep -q 'gate=confirm' "$1" && echo APPROVE || echo VERIFY
else echo 'TASK fix'; fi""")
        (self.policy/'confirm').write_text('echo final-proof')
        (self.policy/'final').write_text('echo final-required')
        self.start()
        for _ in range(3):
            self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'confirming')
        # Crash after replacing the combined summary but before the event.
        (self.journal/'test').write_text('partially published evidence')
        self.cli('step')
        self.assertTrue(self.snapshot()['verificationCurrent'])
        self.cli('step')
        self.assertTrue(self.snapshot()['approvalCurrent'])
        for name in ['verify-7', 'final-7', 'confirm-10']:
            file = self.journal/name
            original = file.read_bytes()
            file.write_bytes(original + b'changed')
            self.assertFalse(self.snapshot()['approvalCurrent'])
            self.cli('step', code=1)
            file.write_bytes(original)
        self.cli('run')
        (self.journal/'verify-7').unlink()
        self.cli('export', code=6)

    def test_inconclusive_review(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo 'UNABLE check units'
else echo 'TASK fix'; fi""")
        self.start()
        self.cli('run', code=5)
        self.assertIn('review-inconclusive', self.cli('history'))
        self.assertEqual(self.git('rev-parse', 'main', cwd=self.work), self.base)

    def test_timeout_is_not_a_pass(self):
        self.init(check='sleep 4')
        (self.policy/'check-timeout').write_text('0')
        self.cli('setup', code=1)
        (self.policy/'check-timeout').write_text('1')
        self.start()
        self.cli('step')
        self.cli('step')
        self.assertFalse(self.snapshot()['verificationCurrent'])
        self.assertIn('result=timeout', (self.journal/'test').read_text())

    def test_no_unapproved_verifier(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo VERIFY
else echo 'TASK fix'; fi""")
        self.start()
        self.cli('run', code=5)
        self.assertIn('unconfigured-check', self.cli('history'))
        self.assertFalse(self.snapshot()['approvalCurrent'])

    def test_structured_escalation_and_resolution(self):
        judgment = json.dumps(dict(decision='modify', reasoning='Example missing', action='Add sample',
                                   acceptance='Example: 4', uncertainty='None'))
        self.init(lead=f"""if grep -q 'OBJECTION OR FAILURE' "$1"; then echo '{judgment}'
elif grep -q 'Actual Git diff' "$1"; then
    grep -q 'Example: 4' "$1" && echo APPROVE || echo 'ESCALATE Units not clear'
else echo 'TASK implement'; fi""",
                  coder=f"""if grep -q 'Add sample' "$1"; then {projects.emit(self.files)}
else {projects.emit({**self.files,'docs/prices.md':'Incomplete'})}; fi""")
        (self.policy/'decisions').touch()
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn('opinion-recorded', self.cli('history'))
        self.assertEqual(self.cli('history').count(' testing '), 2)

    def test_bad_decision_is_not_authority(self):
        self.init(lead="""if grep -q 'OBJECTION OR FAILURE' "$1"; then echo APPROVE
elif grep -q 'Actual Git diff' "$1"; then echo 'ESCALATE unclear'
else echo 'TASK implement'; fi""")
        (self.policy/'decisions').touch()
        self.start()
        self.cli('run', code=5)
        self.assertFalse(self.snapshot()['approvalCurrent'])
        self.assertIn('invalid-decision', self.cli('history'))
        self.assertEqual(self.git('rev-parse', 'main', cwd=self.work), self.base)


if __name__ == '__main__':
    unittest.main(verbosity=2)
