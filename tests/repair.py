"""Scoped retries, durable evidence and bounded correction after real checks."""
import http.server
import json
import platform
import threading
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux verifier')
class Repair(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def test_sparse_strict_response_cannot_pass_a_green_check(self):
        self.sparse_strict(False)

    def test_sparse_after_local_decision_requires_full_response(self):
        self.sparse_strict(True)

    def sparse_strict(self, resolve):
        from resolution import ANSWER, OBJECT
        requests = []
        fixed = self.files['src/total.py']

        class Provider(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                if resolve and not requests:
                    requests.append(request.get('response_format'))
                    answer = OBJECT
                else:
                    requests.append(request['response_format']['json_schema']['schema']['required'])
                    answer = json.dumps({'src/total.py': fixed})
                data = json.dumps(dict(model='worker',choices=[dict(
                    message=dict(content=answer),finish_reason='stop')])).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        server = http.server.HTTPServer(('127.0.0.1', 0), Provider)
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        threading.Thread(target=server.serve_forever,args=(.02,),daemon=True).start()
        lead = f"""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
elif grep -q 'OBJECTION OR FAILURE' "$1"; then {projects.emit(ANSWER)}
else echo TASK Fix; fi"""
        self.init(lead=lead, coder=f'@openai-local worker {server.server_port}',
                  check='python3 check.py', paths=['src/total.py','-obsolete'],requests=6)
        (self.policy/('resolve-first' if resolve else 'structured')).touch()
        self.start()
        if resolve:
            self.cli('step')
            self.assertEqual(self.snapshot()['phase'],'disputed')
            self.cli('step')
        self.cli('step')
        self.assertEqual(requests, ([None] if resolve else []) + [['src/total.py','obsolete']])
        self.assertEqual(self.snapshot()['phase'],'revision')
        self.assertEqual(self.git('rev-parse','main',cwd=self.work), self.base)

    def exercise(self, mode):
        first, second = 'src/total.py', 'test_total.py'
        initial = 'from src.total import total\nraise NotImplementedError\n'
        (self.repo/second).write_text(initial)
        trace_mode = mode.startswith('trace')
        if trace_mode:
            (self.repo/first).write_text('def total(a,b): raise NotImplementedError("old")\n')
            self.git('add', first)
        self.git('add', second)
        self.commit('existing tests')
        fixed = {first: self.files[first], second: self.files[second]}
        duplicate = fixed[second] if mode != 'ambiguous' else 'raise NotImplementedError\n'
        trace = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                trace.append(body)
                if trace_mode and len(trace) == 1:
                    bad = 'def total(a,b): return a*b\n'
                    if mode in ('trace-current', 'trace-both'):
                        bad = 'def total(a,b): raise TypeError("new")\n'
                    proposal = {first: bad, second: fixed[second]}
                    if mode == 'trace-next':
                        proposal[second] = 'from src.total import total\nassert ('
                elif mode == 'trace-next' and len(trace) == 2:
                    proposal = {first: fixed[first]}
                elif mode == 'trace-next' and len(trace) == 3:
                    proposal = {second: fixed[second]}
                elif len(trace) == 1:
                    proposal = {first: duplicate, second: duplicate}
                elif len(trace) == 2 and mode in ('repair', 'trace-base', 'trace-current'):
                    proposal = {first: fixed[first]}
                elif len(trace) == 2 and mode == 'escape':
                    proposal = {first: fixed[first], second: 'raise RuntimeError'}
                else:
                    proposal = fixed
                data = json.dumps(dict(model='worker', choices=[
                    dict(message=dict(content=json.dumps(proposal)), finish_reason='stop')])).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        svc = http.server.HTTPServer(('127.0.0.1', 0), Handler)
        self.addCleanup(svc.server_close)
        self.addCleanup(svc.shutdown)
        threading.Thread(target=svc.serve_forever, args=(.02,), daemon=True).start()
        lead = """if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'TASK Fix arithmetic and test zero.'; fi"""
        if trace_mode and mode != 'trace-no-task':
            lead = lead.replace('Fix arithmetic', 'Fix src/total.py')
        if mode == 'trace-next':
            lead = lead.replace('and test zero', 'and test_total.py')
        if mode == 'trace-partial':
            lead = lead.replace('src/total.py', 'subdir/src/total.py')
        check = projects.CHECK
        if mode == 'trace-both':
            check = 'python3 test_total.py'
        self.init(lead=lead, check=check, coder=f'@openai-local worker {svc.server_port}',
                  paths=[second, first] if mode == 'reverse' else [first, second])
        (self.policy/'structured').touch()
        if trace_mode:
            (self.policy/'single-task').touch()
        self.start()
        if mode == 'trace-base':
            self.cli('step')
            self.cli('step')
            self.cli('extend-requests', '1')
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 2 + len(trace))
        self.assertEqual(self.git('show', 'main:'+second, cwd=self.work), fixed[second].strip())
        self.assertEqual(self.git('show', 'main:'+first, cwd=self.work), fixed[first].strip())
        schemas = [x['response_format']['json_schema']['schema'] for x in trace]
        self.assertEqual(set(schemas[0]['required']), set(fixed))
        if mode in ('ambiguous', 'trace-both', 'trace-no-task', 'trace-partial'):
            self.assertEqual(schemas[0], schemas[1])
        else:
            self.assertEqual(schemas[1]['required'], [first])
            self.assertEqual(list(schemas[1]['properties']), [first])
            prompt = trace[1]['messages'][-1]['content']
            if trace_mode:
                self.assertIn('Only replace '+first, prompt)
                self.assertIn('TASK Fix src/total.py', prompt)
                self.assertIn('NotImplementedError', prompt)
                self.assertNotIn('NotImplementedError: old', prompt)
                self.assertIn('TypeError: new' if mode == 'trace-current' else 'AssertionError', prompt)
                self.assertNotIn('return a*b', prompt)
            else:
                self.assertIn('Repair ONLY', prompt)
        if mode in ('escape', 'reverse'):
            self.assertEqual(schemas[0], schemas[2])
            self.assertIn('invalid-proposal', self.cli('history'))
        if mode == 'trace-next':
            self.assertEqual(schemas[2]['required'], [second])
            self.assertIn('SyntaxError:', trace[2]['messages'][-1]['content'])
        self.assertEqual(self.cli('history').count(' testing '), 3 if mode == 'trace-next' else 2)
        self.assertTrue(self.snapshot()['approvalCurrent'])

    def test_anchor_trace_after_allowance_change(self):
        self.exercise('trace-base')

    def test_trace_path_is_not_a_substring(self):
        self.exercise('trace-partial')

    def test_separate_diagnostics_repair_both_files(self):
        self.exercise('trace-next')

    def test_current_trace(self):
        self.exercise('trace-current')

    def test_ambiguous_trace_requires_both_files(self):
        self.exercise('trace-both')

    def test_trace_outside_lead_assignment(self):
        self.exercise('trace-no-task')

    def test_combines_verified_candidate(self):
        self.exercise('repair')

    def test_rejects_an_extra_key_during_repair(self):
        self.exercise('escape')

    def test_reverse_order(self):
        self.exercise('reverse')

    def test_no_guess_when_source_is_ambiguous(self):
        self.exercise('ambiguous')

    def assert_bound(self):
        self.assertEqual(self.snapshot()['phase'], 'revision')
        before = self.snapshot()['requests']
        for name in ['feedback', 'source', 'test', 'baseline', 'review']:
            with self.subTest(name=name):
                path = self.journal/name
                prior = path.read_bytes() if path.exists() else None
                path.write_text('different')
                self.assertIn('Revision evidence changed', self.cli('run', code=6))
                self.assertEqual(self.snapshot()['requests'], before)
                if prior is None:
                    path.unlink()
                else:
                    path.write_bytes(prior)

    def test_retry_evidence_after_check_and_opinion(self):
        bad = {**self.files, 'src/total.py': 'def total(a,b): return 9'}
        self.init('if grep -q "SECOND OPINION" "$1"; then '+projects.emit(self.files)+
                  '; else '+projects.emit(bad)+'; fi')
        self.start()
        for _ in range(2):
            self.cli('step')
        self.cli('extend-requests', '1')
        self.assert_bound()
        for _ in range(3):
            self.cli('step')
        self.assertIn('opinion-recorded', self.cli('history'))
        self.assert_bound()
        self.cli('resume')
        self.assertEqual(self.snapshot()['phase'], 'merged')

    def test_repeated_third_proposal_stops_after_opinion(self):
        def proposal(n):
            return projects.emit({**self.files, 'src/total.py': f'def total(a,b): return {n}'})
        self.init('if grep -q "return 11" "$1" || grep -q "return 12" "$1"; then '+
                  proposal(12)+'; elif grep -q "return 10" "$1"; then '+proposal(11)+
                  '; else '+proposal(10)+'; fi')
        self.start()
        self.cli('run', code=5)
        history = self.cli('history')
        self.assertIn('no-progress', history)
        self.assertEqual(history.count(' coding '), 4)
        self.assertEqual(history.count(' arbitrating '), 1)
        self.assertEqual(self.snapshot()['head'], self.base)

    def test_last_call_warns_about_review(self):
        self.init('if grep -q "Invalid, empty" "$1"; then '+projects.emit(self.files)+
                  '; else echo DONE; fi', requests=3)
        self.start()
        self.assertIn('separate review request', self.cli('run', code=1))
        self.assertEqual(self.snapshot()['phase'], 'verified')
        self.cli('extend-requests', '1')
        self.cli('resume')
        self.assertEqual(self.snapshot()['phase'], 'merged')


if __name__ == '__main__':
    unittest.main(verbosity=2)
