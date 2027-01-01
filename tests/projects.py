"""Integration tests against real Git repositories and the Linux project sandbox."""
import json
import os
import pathlib
import platform
import shlex
import subprocess
import tempfile
import unittest

APP = pathlib.Path('goshcoder').resolve()
OBJECTIVE = 'Preserve the original objective: fix currency addition, document it and test zero.'
CHECK = 'python3 -m compileall -q src && python3 check.py && python3 test_total.py'


def emit(files):
    return 'printf %s ' + shlex.quote(json.dumps(files))


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project verifier')
class Project(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = pathlib.Path(temp.name)
        self.repo = self.root / 'retail'
        self.work = self.root / 'isolated'
        self.policy = self.work / 'policy'
        self.journal = self.work / 'mission'
        self.repo.mkdir()
        self.git('init', '-q', '-b', 'develop')
        self.git('remote', 'add', 'upstream', 'https://example.invalid/no-contact')
        (self.repo / 'src').mkdir()
        (self.repo / 'src/total.py').write_text('def total(a,b): return a-b\n')
        (self.repo / 'check.py').write_text('from src.total import total\nassert total(4,3)==7\n')
        (self.repo / 'AGENTS.md').write_text('Use whole cents and document examples.\n')
        (self.repo / 'obsolete').write_text('prices in cents\n')
        self.git('add', '.')
        self.commit('baseline')
        self.base = self.git('rev-parse', 'HEAD')
        (self.repo / 'obsolete').write_text('unrelated staged work')
        self.git('add', 'obsolete')
        (self.repo / 'draft').write_text('private')
        (self.repo / 'check.py').write_text('user changes')
        self.dirty = self.git('status', '--porcelain')
        self.files = {'src/total.py': 'def total(a,b): return a+b\n',
                      'test_total.py': 'from src.total import total\nassert total(0,0)==0\n',
                      'docs/prices.md': 'Prices in cents. Example: 4 + 3 = 7.\n',
                      'obsolete': None}
        self.lead = """if grep -q 'Actual Git diff' "$1"; then
    grep -q 'Example: 4' "$1" && echo APPROVE || echo 'REVISE docs/prices.md needs Example: 4'
elif grep -q 'OBJECTION OR FAILURE' "$1"; then
    echo 'Keep whole cents. Use integer addition and document Example: 4.'
else
    echo 'TASK Implement and verify the entire objective'
fi"""

    def git(self, *args, cwd=None):
        return subprocess.check_output(['git', '-c', 'maintenance.auto=false', *args], cwd=cwd or self.repo, text=True).strip()

    def commit(self, message):
        self.git('-c', 'user.name=Tester', '-c', 'user.email=test@example.invalid',
                 'commit', '-qm', message)

    def cli(self, *args, cwd=None, code=0, stdin=None, timeout=40):
        result = subprocess.run([APP, *args], cwd=cwd or self.work, input=stdin,
                                text=True, capture_output=True, timeout=timeout)
        self.assertEqual(result.returncode, code, (args, result.stdout[-1000:], result.stderr))
        return result.stdout

    def init(self, coder=None, lead=None, check=CHECK, paths=None, requests=20):
        self.cli('mission', self.work, 'develop', '-', check, lead or self.lead,
                 coder or emit(self.files), *(paths or ['src/total.py', 'test_total.py',
                                                        'docs/prices.md', '-obsolete']),
                 cwd=self.repo / 'src', stdin=OBJECTIVE)
        (self.policy / 'requests').write_text(str(requests))
        self.assertFalse((self.policy / 'advisor').exists())
        self.assertFalse((self.policy / 'arbitrator').exists())

    def start(self):
        for step in ['setup', 'step', 'authorize']:
            self.cli(step)
        self.assertIn('Use whole cents', (self.journal / 'input-2').read_text())

    def test_manifest_distinguishes_absent_empty_and_exact_text(self):
        (self.repo / 'empty.txt').write_bytes(b'')
        (self.repo / 'exact.txt').write_bytes(b'  no final newline  ')
        self.git('add', 'empty.txt', 'exact.txt')
        self.commit('cover raw text and empty contents')
        self.init(paths=['exact.txt','empty.txt','missing.txt'])
        self.cli('setup')
        self.assertEqual(json.loads((self.journal / 'original').read_text()),
                         {'exact.txt':'  no final newline  ', 'empty.txt':'', 'missing.txt':None})

    def snapshot(self):
        return json.loads(self.cli('status', '--json'))

    def test_two_roles_compiler_repair_review_dispute_and_dirty_export(self):
        bad = {**self.files, 'src/total.py': 'def total(a,b) return a+b'}
        weak = {**self.files, 'docs/prices.md': 'Prices in cents.'}
        coder = f"""if grep -q 'SECOND OPINION' "$1"; then {emit(self.files)}
elif grep -q 'review rejected' "$1"; then echo 'OBJECT Integer units are required. Use cents.'
elif grep -q 'SyntaxError' "$1"; then {emit(weak)}
else {emit(bad)}
fi"""
        self.init(coder)
        (self.policy / 'finance').write_text('mission 500\nlead 50 300\ncoder 10 100\n')
        self.start()
        self.assertIn('AssertionError', (self.journal / 'baseline').read_text())
        self.cli('pause')
        self.cli('run', code=9)
        self.cli('resume')
        status = self.snapshot()
        self.assertEqual(status['phase'], 'merged')
        self.assertTrue(status['verificationCurrent'] and status['approvalCurrent'])
        self.assertEqual(status['reservedMicrousd'], 240)
        log = self.cli('history')
        for marker in ['verification-exit-1', 'review-rejected', 'coder-objection',
                       'opinion-recorded', 'all-tasks-passed']:
            self.assertIn(marker, log)
        self.assertEqual(log.count(' reviewing '), 2)
        self.assertEqual(log.count(' arbitrating '), 1)
        ref = self.cli('export').strip()
        self.assertEqual(self.cli('export').strip(), ref)
        self.assertEqual(self.git('rev-parse', ref), status['head'])
        self.assertEqual(self.git('rev-parse', 'HEAD'), self.base)
        self.assertIn('Example: 4', self.git('show', ref+':docs/prices.md'))
        self.assertNotIn('obsolete', self.git('ls-tree', '-r', '--name-only', ref))
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)
        self.assertEqual(self.git('show', ':obsolete'), 'unrelated staged work')
        self.assertEqual((self.repo / 'draft').read_text(), 'private')
        self.assertEqual((self.repo / 'check.py').read_text(), 'user changes')
        self.assertEqual(self.git('remote'), 'upstream')

    def test_budget_addition_preserves_evidence_and_financial_policy(self):
        self.init(coder="if grep -q invalid-marker \"$1\"; then exit 4; fi; "
                  "if grep -q 'Invalid, empty' \"$1\"; then "+emit(self.files)+"; else echo DONE; fi",
                  requests=3)
        (self.policy/'finance').write_text('mission 120\nlead 50 100\ncoder 10 20\n')
        self.start()
        self.cli('run', code=1)
        before = self.snapshot()
        self.assertEqual(before['phase'], 'verified')
        self.assertEqual(before['reservedMicrousd'], 70)
        self.cli('extend-requests', '1000', code=2)
        self.cli('extend-requests', '1')
        after = self.snapshot()
        self.assertTrue(after['verificationCurrent'])
        self.assertEqual(after['limit'], 4)
        self.cli('resume')
        self.assertEqual(self.snapshot()['reservedMicrousd'], 120)
        events = [json.loads(line) for line in self.cli('events', '--json').splitlines()]
        self.assertEqual(sum(e['type']=='allowance' for e in events), 1)
        self.assertEqual(events[-1]['type'], 'merged')
        self.cli('extend-requests', '1', code=1)

    def test_stale_source(self):
        self.init()
        self.start()
        self.cli('run')
        self.commit('external work')
        self.cli('export', code=6)
        self.assertEqual(self.git('branch', '--list', 'goshcoder/*'), '')

    def test_repeated_false_completion_and_forbidden_changes(self):
        self.init("echo 'I have finished' ")
        self.start()
        self.cli('run', code=5)
        self.assertIn('no-progress', self.cli('history'))
        self.assertEqual(self.snapshot()['head'], self.base)
        self.assertFalse(self.snapshot()['approvalCurrent'])

    def test_scope_rejection(self):
        self.init(emit({**self.files, 'check.py': 'print("bypassed")'}), requests=3)
        self.start()
        self.cli('run', code=1)
        self.assertIn('invalid-proposal', self.cli('history'))
        self.assertFalse((self.journal / 'source').exists())
        self.assertEqual(self.snapshot()['head'], self.base)

    def test_group_interdependent_tasks(self):
        self.init(lead="""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else printf 'TASK Fix calculation\\nTASK Update dependent test\\n'; fi""", requests=3)
        group = self.policy / 'single-task'
        group.touch()
        self.start()
        group.unlink()
        self.cli('run', code=6)
        group.touch()
        self.cli('run')
        self.assertEqual(self.snapshot()['completedAssignments'], 1)
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn('Update dependent test', (self.journal/'input-5').read_text())

    def test_milestone_recovery(self):
        self.init(lead="if grep -q 'Actual Git diff' \"$1\"; then echo APPROVE; "
                  "else printf 'TASK Add implementation and tests\\nTASK Document functionality\\n'; fi",
                  coder=f"""if grep -q 'Assignment 2:' "$1"; then {emit({'docs/prices.md':'Documented.'})}
else {emit({k:v for k,v in self.files.items() if k!='docs/prices.md'})}
fi""")
        self.start()
        self.cli('step')
        self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'milestone')
        self.assertEqual(self.snapshot()['head'], self.base)
        self.cli('resume')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn(OBJECTIVE, (self.journal / 'input-9').read_text())
        self.assertIn('return a+b', (self.journal / 'input-9').read_text())
        self.assertEqual(self.git('show', 'main:docs/prices.md', cwd=self.work), 'Documented.')

    def test_stale_report_after_checkpoint(self):
        self.init()
        self.start()
        for _ in range(4):
            self.cli('step')
        self.assertEqual(self.snapshot()['phase'], 'checkpoint')
        (self.journal/'test').write_text('exit=0')
        self.cli('merge', code=1)
        self.assertEqual(self.snapshot()['head'], self.base)

    def check_team(self, count):
        # The first two proposals fail the real check in exactly the same way.
        # A designated decision maker must see the failure and redirect the Coder.
        files = {**self.files, 'settings.json': '{"units":"cents"}'}
        weak = {**files, 'src/total.py': 'def total(a,b): return a-b'}
        verify = CHECK + """ && python3 -c 'import json
assert json.load(open("settings.json"))["units"]=="cents"'"""
        reviewer = 'grep -q "Actual Git diff" "$1" && grep -q "exit=0" "$1" && echo APPROVE'
        decision = 'grep -q AssertionError "$1" && echo "Switch to addition. Document whole cents."'
        lead = f"""if grep -q 'OBJECTION OR FAILURE' "$1"; then {decision}
elif grep -q 'Actual Git diff' "$1"; then {reviewer}
else echo 'TASK Repair and document addition including settings and tests.'; fi"""
        coder = f"""if grep -q 'Switch to addition' "$1"; then {emit(files)}
else {emit(weak)}; fi"""
        self.init(coder=coder, lead=lead, check=verify,
                  paths=['src/total.py', 'test_total.py', 'docs/prices.md',
                         'settings.json', '-obsolete'])
        if count >= 3:
            (self.policy/'advisor').write_text(reviewer)
        if count == 4:
            (self.policy/'arbitrator').write_text(decision)
        self.start()
        self.cli('run')
        result = self.snapshot()
        self.assertEqual(result['phase'], 'merged')
        self.assertTrue(result['approvalCurrent'] and result['verificationCurrent'])
        self.assertEqual(result['requests'], 6)
        self.assertEqual(self.cli('history').count(' arbitrating '), 1)
        settings = self.git('show', 'main:settings.json', cwd=self.work)
        self.assertEqual(json.loads(settings), {'units': 'cents'})
        for path in self.journal.glob('input-*'):
            self.assertIn(OBJECTIVE, path.read_text())

    def test_lead_rescues_repeated_failure(self):
        self.check_team(2)

    def test_distinct_reviewer(self):
        self.check_team(3)

    def test_distinct_reviewer_and_arbitrator(self):
        self.check_team(4)

    def test_sandbox(self):
        self.init(check=f'test ! -e {self.repo}/draft && test ! -e ../policy && '
                  'test ! -e .git && test -z "${GOSH_SECRET-}" && '+CHECK)
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')


if __name__ == '__main__':
    os.environ['GOSH_SECRET'] = 'not-in-child'
    unittest.main(verbosity=2)
