"""Revision and arbitration limits are distinct from the request budget."""
import platform
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Limits(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    start = projects.Project.start
    snapshot = projects.Project.snapshot

    def configure(self, **settings):
        for key, value in settings.items():
            (self.policy/key).write_text(str(value))

    def blocked(self, detail, requests):
        self.cli('run', code=5)
        state = self.snapshot()
        self.assertEqual(state['phase'], 'blocked')
        self.assertEqual(state['requests'], requests)
        self.assertFalse(state['approvalCurrent'])
        self.assertEqual(state['head'], self.base)
        self.assertIn(detail, self.cli('history'))

    def test_closed_ranges_and_changed_files(self):
        self.init()
        for key, maximum in [('revisions', 100), ('arbitrations', 1000)]:
            for value in ('', ' ', -1, '1.5', '2 3', maximum + 1, '9'*24):
                with self.subTest(key=key, value=value):
                    self.configure(**{key: value})
                    self.cli('setup', code=1)
                    self.assertFalse(self.journal.exists())
            self.configure(**{key: maximum})
        self.start()
        for key in ('revisions', 'arbitrations'):
            path = self.policy/key
            value = path.read_text()
            path.write_text(value + '\n')
            self.cli('step', code=6)
            path.unlink()
            self.cli('step', code=6)
            path.write_text(value)
        self.assertEqual(self.snapshot()['requests'], 1)

    def test_zero_revisions_stops_on_initial_failed_check(self):
        self.init(check='exit 1')
        self.configure(revisions=0)
        self.start()
        self.assertIn('Revisions per assignment 0', self.cli('plan'))
        self.blocked('revision-limit', 2)
        self.assertIn('Assignment revisions 0 / 0', self.cli('usage'))

    def test_revision_limit_precedes_repeat_escalation(self):
        self.init(check='exit 1')
        self.configure(revisions=1, arbitrations=2)
        self.start()
        self.blocked('revision-limit', 3)
        usage = self.cli('usage')
        self.assertIn('Assignment revisions 1 / 1', usage)
        self.assertIn('Mission arbitrations 0 / 2', usage)

    def test_arbitration_disabled_for_reviewer_escalation(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo ESCALATE conflicting units
else echo TASK implement; fi""")
        self.configure(arbitrations=0)
        self.start()
        self.assertIn('Arbitrations per mission 0', self.cli('plan'))
        self.blocked('arbitration-limit', 3)
        history = self.cli('history')
        self.assertNotIn(' disputed ', history)
        self.assertNotIn(' arbitrating ', history)

    def test_arbitrations_survive_amendment_and_request_extension(self):
        self.init(coder='echo OBJECT cannot satisfy all requirements')
        self.configure(revisions=2, arbitrations=1)
        self.start()
        self.cli('step')
        self.cli('step')
        self.assertIn('Mission arbitrations 1 / 1', self.cli('usage'))
        self.cli('extend-requests', '2')
        self.cli('amend', 'Keep the behavior backwards compatible.')
        self.cli('step')
        self.cli('authorize')
        self.blocked('arbitration-limit', 5)
        self.assertEqual(self.cli('history').count(' arbitrating '), 1)
        self.assertIn('Assignment revisions 0 / 2', self.cli('usage'))

    def test_unavailable_arbitrator_still_consumes_reservation(self):
        self.init(lead="""if grep -q 'OBJECTION OR FAILURE' "$1"; then exit 1
else echo TASK implement; fi""",
                  coder="""if grep -q 'OBJECT first' "$1"; then echo OBJECT second
else echo OBJECT first; fi""")
        self.configure(arbitrations=1, revisions=1)
        self.start()
        self.blocked('arbitration-limit', 4)
        self.assertIn('arbitrator-unavailable', self.cli('history'))
        self.assertIn('Mission arbitrations 1 / 1', self.cli('usage'))
        self.assertIn('Assignment revisions 0 / 1', self.cli('usage'))

    def test_revision_counter_restarts_after_milestone(self):
        broken = {**self.files, 'src/total.py': 'def total(a,b): return a-b\n'}
        final = {**self.files, 'docs/prices.md': 'Examples of whole cents.\n'}
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo TASK implement; echo TASK document; fi""",
                  coder=f"""if ! grep -q 'Latest failure' "$1"; then {projects.emit(broken)}
elif grep -q 'Assignment 2:' "$1"; then {projects.emit(final)}
else {projects.emit(self.files)}; fi""")
        self.configure(revisions=1, arbitrations=0)
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.cli('history').count(' revision '), 2)
        self.assertIn('Assignment revisions 1 / 1', self.cli('usage'))

    def test_profile_defaults_and_explicit_override(self):
        self.init(coder='echo OBJECT inputs conflict')
        self.configure(profile='economy', arbitrations=0)
        self.start()
        plan = self.cli('plan')
        self.assertIn('Revisions per assignment 2', plan)
        self.assertIn('Arbitrations per mission 0', plan)
        self.blocked('arbitration-limit', 2)

    def test_absent_limits_retain_default_reporting(self):
        self.init()
        self.start()
        self.assertNotIn('Revisions per assignment', self.cli('plan'))
        self.assertNotIn('Mission arbitrations', self.cli('usage'))
        self.cli('run')
        self.assertEqual(self.snapshot()['requests'], 3)


if __name__ == '__main__':
    unittest.main()
