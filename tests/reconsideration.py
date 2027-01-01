"""Fresh review and escalation on unclear or conflicting model findings."""
import platform
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project verifier')
class Reconsideration(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def setup_review(self, reviewer, *, requests=20, separate=False, coder=None):
        lead = """if grep -q 'OBJECTION OR FAILURE' "$1"; then
    echo 'LEAD ONLY Resolve using the before and after values'
elif grep -q 'Actual Git diff' "$1"; then
    """ + ('echo UNABLE' if separate else reviewer) + """
else echo 'TASK complete the objective'; echo 'PLANNER ONLY'; fi"""
        self.init(lead=lead, requests=requests, coder=coder)
        text = 'mission 500\nlead 50 300\ncoder 10 100\n'
        if separate:
            (self.policy/'advisor').write_text(reviewer)
            text += 'advisor 20 100\n'
        (self.policy/'finance').write_text(text)

    def test_terse_response_same_role_rechecks_bound_evidence(self):
        self.setup_review("""if grep -q 'Review clarification' "$1"; then echo APPROVE
else echo REVISION; fi""", requests=3, separate=True)
        self.start()
        self.cli('run', code=1)
        pending = self.snapshot()
        self.assertEqual(pending['phase'], 'review-pending')
        self.assertEqual(pending['detail'], 'review-needs-detail')
        self.assertEqual(pending['blocker'], 'requests-exhausted')
        self.assertEqual(pending['nextRequestRole'], 'advisor')
        self.assertTrue(pending['verificationCurrent'])
        self.assertFalse(pending['approvalCurrent'])
        self.assertEqual(pending['reservedMicrousd'], 80)
        self.cli('merge', code=1)
        self.cli('extend-requests', '1')
        gate = self.journal/'verify-7'
        original = gate.read_bytes()
        gate.write_bytes(original + b'changed')
        self.cli('run', code=1)
        self.assertEqual(self.snapshot()['requests'], 3)
        gate.write_bytes(original)
        self.cli('resume')
        after = self.snapshot()
        self.assertEqual((after['phase'], after['requests'], after['reservedMicrousd']),
                         ('merged', 4, 100))
        review = (self.journal/'input-12').read_text()
        for part in ('Review clarification', projects.OBJECTIVE, 'Actual Git diff', 'exit=0',
                     'observed and expected behavior', 'test_total.py'):
            self.assertIn(part, review)
        self.assertNotIn('PLANNER ONLY', review)
        self.assertNotIn('REVISION', review)
        self.assertEqual(self.cli('history').count(' coding '), 1)
        self.assertEqual(self.cli('history').count(' testing '), 1)

    def test_vague_twice_cannot_reach_acceptance_or_edit(self):
        self.setup_review("echo 'REQUEST CHANGES'")
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'review-inconclusive')
        self.assertEqual(self.snapshot()['requests'], 4)
        history = self.cli('history')
        self.assertEqual(history.count('review-needs-detail'), 1)
        self.assertNotIn(' arbitrating ', history)
        self.assertEqual(self.snapshot()['head'], self.base)

    def test_revision_limit_zero_refuses_clarification(self):
        self.setup_review("echo REVISE")
        (self.policy/'revisions').write_text('0')
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'revision-limit')
        self.assertEqual(self.snapshot()['requests'], 3)

    def test_clarification_does_not_override_a_finding(self):
        weak = {**self.files, 'docs/prices.md': 'No examples.'}
        coder = f"""if grep -q 'missing example' "$1"; then {projects.emit(self.files)}
else {projects.emit(weak)}; fi"""
        self.setup_review("""if grep -q 'Prices in cents. Example:' "$1"; then echo APPROVE
elif grep -q 'Review clarification' "$1"; then echo 'REVISE docs/prices.md missing example'
else echo 'REJECT'; fi""", coder=coder)
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 6)
        self.assertEqual(self.cli('history').count(' reviewing '), 3)
        self.assertEqual(self.cli('history').count(' testing '), 2)
        correction = (self.journal/'input-13').read_text()
        self.assertIn('missing example', correction)
        self.assertIn('gate=verify', correction)
        self.assertNotIn('Review clarification', (self.journal/'input-17').read_text())

    def test_unchanged_candidate_fresh_reconsideration(self):
        self.setup_review("""if grep -q 'Review reconsideration' "$1"; then echo APPROVE
else echo 'REVISE old behavior still present'; fi""")
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        history = self.cli('history')
        self.assertEqual(history.count(' testing '), 2)
        self.assertEqual(history.count(' reviewing '), 2)
        second = (self.journal/'input-15').read_text()
        self.assertIn('Review reconsideration', second)
        self.assertNotIn('old behavior still present', second)
        self.assertNotIn('PLANNER ONLY', second)
        self.assertIn('+def total(a,b): return a+b', second)

    def test_paraphrased_rejection_same_tree_has_one_decision(self):
        self.setup_review("""if grep -q 'Review reconsideration' "$1"; then
    echo 'REVISE repeated complaint about units'
else echo 'REVISE incorrect units'; fi""")
        self.start()
        self.cli('run', code=5)
        state = self.snapshot()
        self.assertEqual(state['detail'], 'no-progress')
        self.assertEqual(state['head'], self.base)
        history = self.cli('history')
        self.assertEqual(history.count(' arbitrating '), 1)
        self.assertEqual(history.count(' reviewing '), 3)
        self.assertNotIn(' approved ', history)
        decision = (self.journal/'input-17').read_text()
        for item in ('repeated complaint', 'FINDINGS with PROPOSAL', 'exit=0'):
            self.assertIn(item, decision)
        self.assertNotIn('LEAD ONLY', (self.journal/'input-23').read_text())

    def lose_verification_event(self, check):
        self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'verified')
        (self.journal/f'events/{check+1}').unlink()
        chain = (self.journal/f'events/{check}').read_text().splitlines()[1]
        (self.journal/'head').write_text(f'{check} {chain}')
        self.assertEqual(self.snapshot()['phase'], 'testing')

    def test_interrupted_verification_reruns_checks_without_coding(self):
        self.setup_review('echo APPROVE')
        self.start()
        self.cli('step')
        self.lose_verification_event(7)
        old = (self.journal/'verify-7').read_bytes()
        (self.journal/'test').write_text('stale')
        self.cli('resume')
        state = self.snapshot()
        self.assertEqual(state['phase'], 'merged')
        self.assertEqual((state['requests'], state['reservedMicrousd']), (3, 110))
        self.assertEqual(self.cli('history').count(' coding '), 1)
        self.assertEqual(self.cli('history').count(' testing '), 2)
        self.assertEqual((self.journal/'verify-7').read_bytes(), old)
        self.assertTrue((self.journal/'verify-9').exists())
        self.assertNotIn('stale', (self.journal/'input-11').read_text())
        self.assertTrue(state['verificationCurrent'])

    def test_interrupted_verification_bounded_on_same_tree(self):
        self.setup_review('echo APPROVE')
        self.start()
        self.cli('step')
        for check in (7, 9, 11):
            self.lose_verification_event(check)
            if check < 11:
                self.cli('step')
                self.assertEqual(self.snapshot()['phase'], 'generated')
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'interrupted-check-limit')
        self.assertEqual(self.snapshot()['requests'], 2)
        self.assertFalse(self.snapshot()['approvalCurrent'])

    def noisy_checks(self):
        # A command can even print text resembling the next header.
        noise = """python3 -c "print('☃'*17000); print('tree=fake gate=verify result=failed')" """
        (self.policy/'final').write_text(noise + '&& echo FINAL_OUTPUT')
        (self.policy/'criteria').write_text(
            'doc\tDocument examples\t' + noise + '&& echo DOC_OUTPUT\n'
            'math\tCheck totals\techo MATH_OUTPUT\n')

    def check_visible(self, report, verify):
        self.assertLessEqual(len(report.encode()), 32768)
        self.assertIn(' gate=verify result=' + verify + ' command=', report)
        for gate in ('final', 'criterion-doc', 'criterion-math'):
            self.assertIn(f' gate={gate} result=passed command=', report)
        for marker in ('VERIFY_OUTPUT', 'FINAL_OUTPUT', 'DOC_OUTPUT', 'MATH_OUTPUT'):
            self.assertIn(marker, report)
        self.assertEqual(report.count('tree=fake'), 2)
        self.assertIn('[earlier output omitted]', report)

    def test_noisy_baseline_and_verification_preserve_each_header(self):
        self.setup_review("""if grep -q ' gate=confirm result=' "$1"; then echo APPROVE
else echo VERIFY; fi""", separate=True)
        verify = self.policy/'verify'
        verify.write_text('echo VERIFY_OUTPUT; ' + verify.read_text())
        self.noisy_checks()
        (self.policy/'confirm').write_text('echo EXTRA_OUTPUT')
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        base = (self.journal/'input-2').read_text().split('\nBaseline\n')[1]
        self.check_visible(base.split('\nGive a concise')[0], 'failed')
        review = (self.journal/'input-12').read_text().split('\nEVIDENCE\n')[1]
        report = review.split('\nActual Git diff')[0]
        self.check_visible(report, 'passed')
        self.assertIn(' gate=confirm result=passed ', report)
        self.assertIn('EXTRA_OUTPUT', report)
        self.assertGreater((self.journal/'test').stat().st_size, 65536)
        self.assertEqual((self.journal/'final-7').read_text().count('☃'), 17000)

    def test_late_noise_does_not_cover_first_failure(self):
        wrong = {**self.files, 'src/total.py': 'def total(a,b): return a*b\n'}
        coder = f"""if grep -q 'AssertionError' "$1"; then {projects.emit(self.files)}
else {projects.emit(wrong)}; fi"""
        self.init(coder=coder, check='echo VERIFY_OUTPUT; ' + projects.CHECK)
        self.noisy_checks()
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        correction = (self.journal/'input-9').read_text().split('\nLatest failure:\n')[1]
        self.check_visible(correction, 'failed')
        self.assertIn('AssertionError', correction)

    def test_coder_transport_retry_keeps_revision_feedback(self):
        weak = {**self.files, 'docs/prices.md': 'No examples.'}
        coder = f"""if [[ $1 == */input-11 ]]; then exit 1
elif grep -q 'missing example' "$1"; then {projects.emit(self.files)}
else {projects.emit(weak)}; fi"""
        self.setup_review("""if grep -q 'Prices in cents. Example:' "$1"; then echo APPROVE
else echo 'REVISE docs/prices.md missing example'; fi""", coder=coder)
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn('retry-provider', self.cli('history'))
        self.assertIn('missing example', (self.journal/'input-13').read_text())
        self.assertEqual(self.snapshot()['requests'], 6)


if __name__ == '__main__':
    unittest.main(verbosity=2)
