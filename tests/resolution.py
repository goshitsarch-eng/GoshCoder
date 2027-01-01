"""A pre-edit dispute must lead to a decision before any implementation."""
import json
import platform
import unittest
import projects

ANSWER = dict(decision='alternative', reasoning='The contract requires addition',
              action='Combine both integer inputs', acceptance='Four and three make seven',
              uncertainty='The caller supplies cents')
OBJECT = 'OBJECT Subtraction produces 1 for 4 and 3. Risk underpayment. Use addition.'


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project verifier')
class Resolution(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def prepare(self, coder=None, decision=None):
        lead = f'''if grep -q 'Actual Git diff' "$1"; then echo APPROVE
elif grep -q 'OBJECTION OR FAILURE' "$1"; then {decision or projects.emit(ANSWER)}
else echo 'TASK fix prices'; echo 'Superseded suggestion: multiply.'; fi'''
        default = f'''if grep -q 'SECOND OPINION' "$1"; then {projects.emit(self.files)}
else echo '{OBJECT}'; fi'''
        self.init(coder=coder or default, lead=lead)
        (self.policy/'resolve-first').touch()
        (self.policy/'structured').touch()
        (self.policy/'finance').write_text('mission 500\nlead 50 300\ncoder 10 100\n')

    def test_mandatory_order_fresh_review_reconcile(self):
        self.prepare()
        self.start()
        self.assertIn('Before edits', self.cli('plan'))
        self.cli('run')
        s = self.snapshot()
        self.assertEqual((s['phase'], s['requests'], s['reservedMicrousd']), ('merged',5,170))
        self.assertTrue(s['approvalCurrent'] and s['verificationCurrent'])
        self.assertEqual((self.journal/'output-5').read_text().strip(), OBJECT)
        self.assertIn('AssertionError', (self.journal/'input-7').read_text())
        self.assertIn(OBJECT, (self.journal/'input-7').read_text())
        self.assertIn(ANSWER['action'], (self.journal/'input-9').read_text())
        for n in (5,7,9,13):
            prompt = (self.journal/f'input-{n}').read_text()
            self.assertIn(projects.OBJECTIVE, prompt)
            self.assertNotIn('Superseded suggestion', prompt)
        self.assertNotIn(ANSWER['reasoning'], (self.journal/'input-13').read_text())
        self.assertIn('"file":"decision-7"', self.cli('report','--jsonl'))
        self.git('-c','user.email=a@example.invalid','-c','user.name=test',
                 'commit','--allow-empty','-qm','upstream')
        fresh = self.root/'fresh'
        self.cli('reconcile',fresh)
        self.assertTrue((fresh/'policy/transfer').read_text().startswith('resolve '))
        self.cli('setup',cwd=fresh)
        self.cli('run',cwd=fresh,code=7)
        self.cli('authorize',cwd=fresh)
        self.cli('step',cwd=fresh)
        self.assertEqual(json.loads(self.cli('status','--json',cwd=fresh))['phase'],'disputed')

    def test_early_proposal_cannot_satisfy_objection(self):
        self.prepare(coder=projects.emit(self.files))
        self.start()
        self.cli('run',code=5)
        history = self.cli('history')
        self.assertNotIn(' generated ', history)
        self.assertNotIn(' disputed ', history)
        self.assertIn('missing-objection', history)
        self.assertEqual(self.snapshot()['head'],self.base)

    def test_evidence_persists_after_rejection_and_restart(self):
        bad = projects.emit({**self.files,'src/total.py':'bad syntax'})
        self.prepare(coder=f'''if grep -q 'Latest failure' "$1"; then {projects.emit(self.files)}
elif grep -q 'SECOND OPINION' "$1"; then {bad}
else echo '{OBJECT}'; fi''')
        self.start()
        for _ in range(4):
            self.cli('step')
        self.assertEqual(self.snapshot()['phase'],'revision')
        for name in ('decision-7','output-7'):
            item = self.journal/name
            original = item.read_bytes()
            item.write_bytes(b'changed')
            self.cli('step',code=6)
            item.write_bytes(original)
        self.cli('run')
        self.assertIn(ANSWER['action'],(self.journal/'input-13').read_text())
        self.assertEqual(self.snapshot()['phase'],'merged')

    def test_extra_investigation_must_produce_new_evidence(self):
        self.prepare(coder=f"echo '{OBJECT}'", decision=projects.emit({**ANSWER,'decision':'investigate'}))
        self.start()
        self.cli('run',code=5)
        log = self.cli('history')
        self.assertIn('research-requested',log)
        self.assertIn('no-progress',log)
        self.assertNotIn(' generated ',log)
        self.assertEqual(log.count(' arbitrating '),1)

    def test_unavailable_decision_retries_without_authorizing_edits(self):
        self.prepare(decision='exit 1')
        (self.policy/'arbitrations').write_text('2')
        self.start()
        self.cli('run',code=5)
        log = self.cli('history')
        self.assertEqual(log.count(' arbitrating '),2)
        self.assertIn('arbitration-limit',log)
        self.assertNotIn(' generated ',log)
        self.assertEqual(self.snapshot()['reservedMicrousd'],160)

    def test_resumed_after_interrupted_arbitration(self):
        self.prepare()
        self.start()
        self.cli('step')
        self.cli('step')
        # Simulate loss of the uncommitted reply, retaining its reservation.
        (self.journal/'events/8').unlink()
        chain = (self.journal/'events/7').read_text().splitlines()[1]
        (self.journal/'head').write_text('7 '+chain)
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'],'merged')
        self.assertEqual(self.snapshot()['requests'],6)
        self.assertEqual(self.cli('history').count(' opinion-recorded'),1)

    def test_amendment_after_checkpoint_requires_fresh_decision(self):
        lead = f"""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
elif grep -q 'OBJECTION OR FAILURE' "$1"; then {projects.emit(ANSWER)}
else echo 'TASK repair addition'; echo 'TASK add examples'; fi"""
        coder = f"""if grep -q 'Start your answer with OBJECT' "$1"; then echo '{OBJECT}'
else {projects.emit(self.files)}; fi"""
        self.init(coder=coder,lead=lead)
        (self.policy/'resolve-first').touch()
        self.start()
        for _ in range(4):
            self.cli('step')
        self.assertEqual(self.snapshot()['phase'],'milestone')
        self.cli('amend','Include an example with a zero input.')
        for cmd in ('step','authorize','step'):
            self.cli(cmd)
        self.assertEqual(self.snapshot()['phase'],'disputed')
        self.assertEqual(self.cli('history').count('coder-objection'),2)

    def test_policy_and_allowance_guards(self):
        self.prepare()
        marker = self.policy/'resolve-first'
        marker.write_text('false')
        self.cli('setup',code=1)
        marker.write_text('')
        self.start()
        chain = (self.journal/'head').read_text().split()[1]
        marker.unlink()
        self.cli('step',code=6)
        marker.touch()
        self.cli('extend-requests','3','--at','',code=2)
        self.cli('extend-requests','3','--at',chain)
        self.cli('extend-requests','3','--at',chain,code=6)
        self.assertEqual(self.snapshot()['limit'],23)


if __name__ == '__main__':
    unittest.main()
