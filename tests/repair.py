"""Scoped retry for copied modules after an actual failed check."""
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

    def exercise(self, mode):
        first, second = 'src/total.py', 'test_total.py'
        initial = 'from src.total import total\nraise NotImplementedError\n'
        (self.repo/second).write_text(initial)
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
                if len(trace) == 1:
                    proposal = {first: duplicate, second: duplicate}
                elif len(trace) == 2 and mode == 'repair':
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
        self.init(lead=lead, coder=f'@openai-local worker {svc.server_port}',
                  paths=[second, first] if mode == 'reverse' else [first, second])
        (self.policy/'structured').touch()
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.snapshot()['requests'], 2 + len(trace))
        self.assertEqual(self.git('show', 'main:'+second, cwd=self.work), fixed[second].strip())
        self.assertEqual(self.git('show', 'main:'+first, cwd=self.work), fixed[first].strip())
        schemas = [x['response_format']['json_schema']['schema'] for x in trace]
        self.assertEqual(set(schemas[0]['required']), set(fixed))
        if mode == 'ambiguous':
            self.assertEqual(schemas[0], schemas[1])
        else:
            self.assertEqual(schemas[1]['required'], [first])
            self.assertEqual(list(schemas[1]['properties']), [first])
            self.assertIn('Repair ONLY', trace[1]['messages'][-1]['content'])
        if mode in ('escape', 'reverse'):
            self.assertEqual(schemas[0], schemas[2])
            self.assertIn('invalid-proposal', self.cli('history'))
        self.assertEqual(self.cli('history').count(' testing '), 2)
        self.assertTrue(self.snapshot()['approvalCurrent'])

    def test_combines_verified_candidate(self):
        self.exercise('repair')

    def test_rejects_an_extra_key_during_repair(self):
        self.exercise('escape')

    def test_reverse_order(self):
        self.exercise('reverse')

    def test_no_guess_when_source_is_ambiguous(self):
        self.exercise('ambiguous')


if __name__ == '__main__':
    unittest.main(verbosity=2)
