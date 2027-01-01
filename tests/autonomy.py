"""Two loopback model identities, a killed request, real checks and a fresh verdict."""
import json
import platform
import re
import subprocess
import tempfile
import threading
import unittest

from clean_children import collect_after_crash
from http.server import BaseHTTPRequestHandler, HTTPServer

import projects


COUNT = 24


class Endpoint(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        case = self.server.case
        request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
        try:
            prompt = request['messages'][-1]['content']
            if 'OBJECTION OR FAILURE' in prompt:
                schema = request['response_format']['json_schema']
                case.assertTrue(schema['strict'])
                case.assertFalse(schema['schema']['additionalProperties'])
                case.assertEqual(set(schema['schema']['required']),
                                 {'decision', 'reasoning', 'action', 'acceptance', 'uncertainty'})
            result = case.respond(request['model'], prompt)
        except Exception as problem:
            case.errors.append(problem)
            self.send_error(500)
            return
        if result is None:
            return
        raw = json.dumps(dict(model=request['model'], choices=[
            dict(message=dict(content=result), finish_reason='stop')])).encode()
        self.send_response(200)
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Autonomy(unittest.TestCase):
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def setUp(self):
        projects.Project.setUp(self)
        self.waiting = threading.Event()
        self.release = threading.Event()
        self.calls = []
        self.errors = []
        service = HTTPServer(('127.0.0.1', 0), Endpoint)
        service.case = self
        self.addCleanup(service.server_close)
        self.addCleanup(service.shutdown)
        self.addCleanup(self.release.set)
        threading.Thread(target=service.serve_forever, daemon=True).start()
        port = service.server_port
        self.init(lead=f'@openai-local director {port}',
                  coder=f'@openai-local implementer {port}', requests=36,
                  paths=['src/total.py', 'test_total.py', 'docs/prices.md', 'stage.txt'])
        (self.policy/'finance').write_text('mission 600\nlead 50 300\ncoder 10 300\n')
        (self.policy/'models').write_text(
            'lead @openai-local director\ncoder @openai-local implementer\n')
        (self.policy/'final').write_text(f'grep -qx {COUNT} stage.txt')
        for role in ['arbitrator', 'advisor', 'specialist', 'standby']:
            self.assertFalse((self.policy/role).exists())

    def respond(self, key, prompt):
        self.assertIn(key, ['director', 'implementer'])
        self.assertIn(projects.OBJECTIVE, prompt)
        self.calls.append(key)
        if len(self.calls) == 1:
            self.assertEqual(key, 'director')
            self.assertIn('AssertionError', prompt)
            return '\n'.join(f'TASK Complete stage {i} and check arithmetic and zero.'
                             for i in range(1, COUNT + 1))
        if key == 'director':
            if 'OBJECTION OR FAILURE' in prompt:
                self.assertIn('OBJECT', prompt)
                self.assertIn('whole units', prompt)
                return json.dumps(dict(decision='modify', reasoning='Specify units.',
                                       action='Show 4 + 3 = 7 cents.',
                                       acceptance='Example: 4', uncertainty='None'))
            self.assertIn('Actual Git diff', prompt)
            self.assertIn('exit=0', prompt)
            self.assertNotIn('SECOND OPINION', prompt)
            return 'APPROVE' if '4 + 3 = 7 cents' in prompt else 'REVISE Add a worked example.'
        number = re.search(r'^Assignment (\d+):', prompt, re.M)
        self.assertIsNotNone(number)
        stage = int(number[1])
        if len(self.calls) == 2:
            self.waiting.set()
            self.assertTrue(self.release.wait(15))
            return None
        if 'SECOND OPINION' in prompt:
            self.assertIn('Show 4 + 3 = 7 cents', prompt)
            return json.dumps({'stage.txt': str(stage),
                               'docs/prices.md': 'Example: 4 + 3 = 7 cents.'})
        if 'review rejected' in prompt:
            return 'OBJECT Use whole units consistently. The guide does not specify sample units.'
        if stage == 1:
            colon = ':' if 'SyntaxError' in prompt else ''
            return json.dumps({'src/total.py': f'def total(a,b){colon} return a+b\n',
                               'test_total.py': self.files['test_total.py'],
                               'stage.txt': '1', 'docs/prices.md': 'All amounts in cents.'})
        self.assertIn(f'"{stage - 1}"', prompt)
        self.assertIn('return a+b', prompt)
        return json.dumps({'stage.txt': str(stage)})

    def interrupt(self):
        with subprocess.Popen([projects.APP, 'run'], cwd=self.work,
                              stdout=subprocess.DEVNULL) as child:
            try:
                self.assertTrue(self.waiting.wait(15), self.errors)
            finally:
                child.kill()
                child.wait(timeout=5)
                self.release.set()
        state = self.snapshot()
        self.assertEqual(state['phase'], 'coding')
        self.assertEqual(state['requests'], 2)
        self.assertEqual(state['reservedMicrousd'], 60)
        self.assertEqual(state['activeAssignment'], 1)
        self.assertEqual(state['totalAssignments'], COUNT)

    def test_shared_lead_rejects_incomplete_decision_by_default(self):
        replies = iter(['TASK fix totals', 'OBJECT Need a decision on rounding for negative amounts',
                        '{"decision":"modify","action":"round up"}'])

        def respond(key, prompt):
            self.calls.append(key)
            return next(replies)

        self.respond = respond
        self.start()
        self.cli('run', code=5)
        self.assertEqual(self.errors, [])
        self.assertEqual(self.calls, ['director', 'implementer', 'director'])
        self.assertEqual(self.snapshot()['detail'], 'invalid-decision')
        self.assertEqual(self.snapshot()['reservedMicrousd'], 110)
        self.assertFalse(self.snapshot()['approvalCurrent'])
        self.assertEqual(self.snapshot()['head'], self.base)

    @collect_after_crash()
    def test_interrupt_correct_escalate_review_and_export(self):
        self.start()
        with tempfile.TemporaryFile() as log:
            observer = subprocess.Popen([projects.APP, 'events', '--follow',
                                         '--mission', self.snapshot()['mission']],
                                        cwd=self.work, stdout=log)
            try:
                self.interrupt()
                self.cli('resume', timeout=240)
                self.assertEqual(observer.wait(timeout=8), 0)
            finally:
                observer.kill()
                observer.wait(timeout=5)
            log.seek(0)
            self.assertEqual(log.read().decode(), self.cli('events', '--json'))
        self.assertEqual(self.errors, [])
        state = self.snapshot()
        self.assertEqual(state['requests'], 32)
        self.assertEqual(self.calls.count('director'), 4)
        self.assertEqual(self.calls.count('implementer'), 28)
        self.assertEqual(state['reservedMicrousd'], 480)
        self.assertIsNone(state['actualMicrousd'])
        self.assertTrue(state['verificationCurrent'] and state['approvalCurrent'])
        self.assertEqual(state['phase'], 'merged')
        self.assertEqual(state['completedAssignments'], COUNT)
        history = self.cli('history')
        for reason in ['interrupted', 'verification-exit-1', 'review-rejected',
                       'coder-objection', 'opinion-recorded']:
            self.assertIn(reason, history)
        self.assertEqual(history.count(' milestone '), COUNT - 1)
        self.assertEqual(history.count(' reviewing '), 2)
        self.assertEqual(history.count(' approved '), 1)
        ref = self.cli('export').strip()
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)
        self.assertEqual(self.git('rev-parse', ref), state['head'])
        self.assertIn('4 + 3 = 7 cents', self.git('show', ref + ':docs/prices.md'))
        refs = self.git('for-each-ref', 'refs/gosh/tasks', cwd=self.work).splitlines()
        self.assertEqual(len(refs), COUNT - 1)
        print('Two-role acceptance', json.dumps(state))


if __name__ == '__main__':
    unittest.main(verbosity=2)
