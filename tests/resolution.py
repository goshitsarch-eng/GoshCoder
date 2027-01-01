"""A pre-edit dispute must lead to a decision before any implementation."""
import hashlib
import json
import platform
import unittest
import projects
import autonomy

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
        self.assertIn('AssertionError', (self.journal/'input-9').read_text())
        self.assertIn((self.journal/'baseline').read_text(), (self.journal/'input-9').read_text())
        self.assertIn('Test the suggested action against the failing input',
                      (self.journal/'input-9').read_text())
        self.assertNotIn('suggested action', (self.journal/'input-13').read_text())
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

    def test_failed_suggestion_does_not_become_a_retry_instruction(self):
        self.suggestion_retry(False)

    def test_transient_outage_preserves_both_decision_and_failed_check_context(self):
        self.suggestion_retry(True)

    def suggestion_retry(self, outage):
        suggestion = {**ANSWER, 'action': 'Multiply the operands'}
        wrong = projects.emit(dict(find='a-b', replace='a*b'))
        right = projects.emit(dict(find='a-b', replace='a+b'))
        coder = f"""if grep -q 'Latest failure' "$1"; then {right}
elif grep -q 'SECOND OPINION' "$1"; then {wrong}
else echo '{OBJECT}'; fi"""
        if outage:
            coder = 'case "$1" in *input-9|*input-15) exit 75;; esac\n' + coder
        lead = f"""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
elif grep -q 'OBJECTION OR FAILURE' "$1"; then {projects.emit(suggestion)}
else echo TASK Fix; fi"""
        self.init(coder=coder, lead=lead, paths=['src/total.py'], check='python3 -B check.py')
        (self.policy/'splice').touch()
        (self.policy/'resolve-first').touch()
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn(suggestion['action'], (self.journal/'input-9').read_text())
        if outage:
            self.assertEqual(self.cli('history').count('retry-provider-'), 2)
            self.assertEqual((self.journal/'input-9').read_bytes(),
                             (self.journal/'input-11').read_bytes())
            self.assertEqual((self.journal/'input-15').read_bytes(),
                             (self.journal/'input-17').read_bytes())
        retry = (self.journal/('input-17' if outage else 'input-13')).read_text()
        self.assertIn(suggestion['acceptance'], retry)
        self.assertIn('AssertionError', retry)
        self.assertIn('a*b', retry)
        self.assertNotIn(suggestion['action'], retry)
        self.assertIn(suggestion['action'], (self.journal/'decision-7').read_text())

    def test_repaired_splice_does_not_carry_failure_into_next_task(self):
        wrong = projects.emit(dict(find='a-b', replace='a*b'))
        right = projects.emit(dict(find='a-b', replace='a+b'))
        note = projects.emit(dict(find='return a+b', replace='return a+b  # cents'))
        coder = f"""if grep -q 'Start your answer with OBJECT' "$1"; then echo '{OBJECT}'
elif grep -q 'Previous assignment passed' "$1"; then {note}
elif grep -q 'Latest failure' "$1"; then {right}
else {wrong}; fi"""
        lead = f"""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
elif grep -q 'OBJECTION OR FAILURE' "$1"; then {projects.emit(ANSWER)}
else echo 'TASK Repair addition'; echo 'TASK Document units'; fi"""
        self.init(coder=coder, lead=lead, paths=['src/total.py'], check='python3 -B check.py')
        (self.policy/'splice').touch()
        (self.policy/'resolve-first').touch()
        self.start()
        for _ in range(6):
            self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'milestone')
        self.cli('step')
        prompt = (self.journal/'input-17').read_text()
        self.assertNotIn('Latest failure', prompt)
        self.assertNotIn('a*b', prompt)
        self.assertIn('Current assignment\nTASK Document units', prompt)
        self.assertIn('return a+b', prompt)
        self.assertIn(ANSWER['acceptance'], prompt)
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn('a+b  # cents', self.git('show','main:src/total.py',cwd=self.work))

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

    def test_followup_investigation_is_bounded_even_with_new_objection(self):
        first = projects.emit({**ANSWER, 'decision':'investigate', 'action':'Check zero input'})
        self.prepare(coder=f"""if grep -q 'Check zero input' "$1"; then
    echo 'OBJECT A negative amount also gives an incorrect result.'
else echo '{OBJECT}'; fi""", decision=first)
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'repeated-investigation')
        self.assertEqual(self.snapshot()['requests'], 5)
        self.assertEqual(self.cli('history').count(' arbitrating '), 2)
        self.assertNotIn(' generated ', self.cli('history'))
        followup = (self.journal/'input-11').read_text()
        self.assertIn('Check zero input', followup)
        self.assertIn('negative amount', followup)

    def test_new_evidence_permits_a_decision_and_correction(self):
        first = projects.emit({**ANSWER, 'decision':'investigate', 'action':'Check zero input'})
        decision = f"""if grep -q 'PRIOR INVESTIGATION REQUEST' "$1"; then {projects.emit(ANSWER)}
else {first}; fi"""
        coder = f"""if grep -q 'Combine both integer inputs' "$1"; then {projects.emit(self.files)}
elif grep -q 'Check zero input' "$1"; then
    echo 'OBJECT With 0 and 1, subtraction returns -1 instead of 1.'
else echo '{OBJECT}'; fi"""
        self.prepare(coder=coder, decision=decision)
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 7)
        self.assertEqual(self.cli('history').count(' reviewing '), 1)
        self.assertEqual(self.cli('history').count(' arbitrating '), 2)
        self.assertNotIn('Check zero input', (self.journal/'input-17').read_text())

    def test_pinned_codex_arbitrator_gets_decision_schema_without_opt_in(self):
        client = self.root/'codex'
        payload = json.dumps(dict(type='item.completed',
            item=dict(type='agent_message', text=json.dumps(ANSWER))))
        client.write_text("""#!/bin/sh
set -eu
test "$1" = exec
while test "$1" != --output-schema; do shift; done
python3 - "$2" <<'PYTHON'
import json, sys
with open(sys.argv[1]) as stream:
    schema = json.load(stream)
assert not schema['additionalProperties']
assert set(schema['required']) == {'decision','action','acceptance','reasoning','uncertainty'}
assert 'investigate' in schema['properties']['decision']['enum']
PYTHON
grep -q 'OBJECTION OR FAILURE'
printf '%%s\\n' '%s'
echo '{"type":"turn.completed","usage":{"input_tokens":12,"cached_input_tokens":5,"output_tokens":4}}'
""" % payload)
        client.chmod(0o700)
        self.init(coder=f"""if grep -q 'Combine both integer inputs' "$1"; then
    {projects.emit(self.files)}
else echo '{OBJECT}'; fi""")
        (self.policy/'arbitrator').write_text('@codex judge')
        digest = hashlib.sha256(client.read_bytes()).hexdigest()
        (self.policy/'codex').write_text(str(client)+' '+digest)
        (self.policy/'finance').write_text('mission 500\nlead 50 300\ncoder 10 100\n'
                                           'arbitrator 100 100\n')
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['reservedMicrousd'], 220)
        self.assertIn('opinion-recorded', self.cli('history'))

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

    def fallback(self, arbitrator='exit 75', *, lead_budget=100):
        self.prepare()
        (self.policy/'lead-fallback').touch()
        (self.policy/'arbitrator').write_text(arbitrator)
        (self.policy/'advisor').write_text("""grep -q 'Actual Git diff' "$1" && echo APPROVE""")
        (self.policy/'finance').write_text(
            f'mission 500\nlead 50 {lead_budget}\ncoder 10 100\nadvisor 20 100\narbitrator 30 100\n')

    def test_optional_outage_keeps_separate_reviewer(self):
        self.fallback()
        self.start()
        self.assertIn('Arbitrator outage', self.cli('plan'))
        self.cli('run')
        state = self.snapshot()
        self.assertEqual(state['phase'], 'merged')
        self.assertEqual((state['requests'], state['reservedMicrousd']), (6, 170))
        self.assertIn('lead-fallback', self.cli('history'))
        self.assertIn('lead-deciding', self.cli('history'))
        self.assertEqual(self.cli('history').count(' reviewing '), 1)
        self.assertEqual((self.journal/'input-7').read_text(), (self.journal/'input-9').read_text())
        self.assertIn(ANSWER['action'], (self.journal/'input-11').read_text())
        self.assertNotIn(ANSWER['action'], (self.journal/'input-15').read_text())

    def test_optional_outage_does_not_bypass_lead_budget(self):
        self.fallback(lead_budget=50)
        self.start()
        self.cli('run', code=1)
        state = self.snapshot()
        self.assertEqual((state['phase'], state['nextRequestRole']), ('disputed', 'lead'))
        self.assertEqual((state['requests'], state['reservedMicrousd']), (3, 90))
        self.assertNotIn('lead-deciding', self.cli('history'))
        (self.policy/'lead-fallback').unlink()
        self.cli('run', code=6)
        self.assertEqual(self.snapshot()['requests'], 3)

    def test_optional_outage_respects_dispute_limit(self):
        self.fallback()
        (self.policy/'arbitrations').write_text('1')
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'arbitration-limit')
        self.assertEqual(self.snapshot()['requests'], 3)
        self.assertNotIn('lead-deciding', self.cli('history'))

    def test_unclassified_error_is_not_an_outage(self):
        self.fallback(arbitrator='exit 1')
        (self.policy/'arbitrations').write_text('2')
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'arbitration-limit')
        self.assertEqual(self.snapshot()['requests'], 4)
        self.assertEqual(self.cli('history').count(' arbitrating '), 2)
        self.assertNotIn('lead-deciding', self.cli('history'))

    def test_temporary_outage_requires_operator_opt_in(self):
        self.fallback()
        (self.policy/'lead-fallback').unlink()
        (self.policy/'arbitrations').write_text('2')
        self.start()
        self.cli('run', code=5)
        self.assertNotIn('Arbitrator outage', self.cli('plan'))
        self.assertEqual(self.snapshot()['detail'], 'arbitration-limit')
        self.assertEqual(self.snapshot()['requests'], 4)
        self.assertEqual(self.cli('history').count(' arbitrating '), 2)
        self.assertNotIn('lead-deciding', self.cli('history'))

    def test_invalid_opinion_is_not_an_outage(self):
        self.fallback(arbitrator='echo APPROVE')
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['detail'], 'invalid-decision')
        self.assertEqual(self.snapshot()['requests'], 3)
        self.assertNotIn('lead-deciding', self.cli('history'))

    def ordinary_decision(self):
        self.prepare()
        (self.policy/'resolve-first').unlink()
        (self.policy/'decisions').touch()
        self.start()
        self.cli('step')
        self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'revision')

    def test_interrupted_ordinary_decision_keeps_disputed_inputs(self):
        self.ordinary_decision()
        self.assertEqual((self.journal/'feedback').read_text().strip(), OBJECT)
        # Decision files survived. Publication did not.
        (self.journal/'events/8').unlink()
        chain = (self.journal/'events/7').read_text().splitlines()[1]
        (self.journal/'head').write_text('7 '+chain)
        self.cli('resume')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 6)
        self.assertEqual(self.cli('history').count(' opinion-recorded'), 1)
        self.assertIn(ANSWER['action'], (self.journal/'input-11').read_text())

    def test_ordinary_decision_artifacts_guard_dispatch(self):
        self.ordinary_decision()
        for name in ('decision-7', 'output-7'):
            path = self.journal/name
            data = path.read_bytes()
            path.write_bytes(b'changed')
            self.cli('step', code=6)
            self.assertEqual(self.snapshot()['requests'], 3)
            path.write_bytes(data)
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')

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
        self.cli('step')
        self.cli('step')
        latest = max(self.journal.glob('input-*'),key=lambda f:int(f.name.split('-')[1]))
        prompt = latest.read_text()
        self.assertIn((self.journal/'baseline').read_text(), prompt)
        self.assertNotIn('Previous verification', prompt)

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


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project verifier')
class OptionalArbitrator(unittest.TestCase):
    setUp = autonomy.Autonomy.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def test_opted_in_model_outage_routes_decision_to_lead(self):
        port = (self.policy/'lead').read_text().split()[-1]
        (self.policy/'arbitrator').write_text(f'@openai-local unavailable {port}')
        with (self.policy/'models').open('a') as models:
            models.write('arbitrator @openai-local unavailable\n')
        with (self.policy/'finance').open('a') as finance:
            finance.write('arbitrator 20 40\n')
        (self.policy/'lead-fallback').touch()
        (self.policy/'requests').write_text('3')

        def respond(key, prompt):
            self.calls.append(key)
            if key == 'unavailable':
                return None
            if key == 'director':
                if 'OBJECTION OR FAILURE' in prompt:
                    return json.dumps(dict(decision='modify', reasoning='Amounts are integers.',
                                           action='Keep whole cents.', acceptance='Test zero.',
                                           uncertainty='No rounding rule.'))
                if 'Actual Git diff' in prompt:
                    return 'APPROVE'
                return 'TASK Handle addition and document the rule.'
            if 'SECOND OPINION' not in prompt:
                return 'OBJECT Confirm the handling of rounded totals.'
            self.assertIn('Keep whole cents.', prompt)
            proposal = {**self.files, 'stage.txt':str(autonomy.COUNT)}
            del proposal['obsolete']
            return json.dumps(proposal)

        self.respond = respond
        self.start()
        self.cli('run', code=1)
        state = self.snapshot()
        self.assertEqual(state['nextRequestRole'], 'lead')
        self.assertEqual(state['blocker'], 'requests-exhausted')
        self.assertEqual(state['reservedMicrousd'], 80)
        self.cli('extend-requests', '3')
        self.cli('resume')
        self.assertEqual(self.errors, [])
        self.assertEqual(self.calls, ['director', 'implementer', 'unavailable',
                                     'director', 'implementer', 'director'])
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['reservedMicrousd'], 190)

if __name__ == '__main__':
    unittest.main()
