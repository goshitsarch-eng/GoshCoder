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
