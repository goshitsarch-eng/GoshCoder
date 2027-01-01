"""Explicit same-account replica routing, including shared review and exact receipts."""
import http.server
import json
import platform
import threading
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Standby(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot

    def configure(self, status):
        self.calls = []
        trace, files = self.calls, self.files

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                model = body['model']
                trace.append((self.server.label, model))
                if self.server.label == 'first':
                    self.send_error(status)
                    return
                answer = 'TASK implement' if len(trace) == 2 else (
                    json.dumps(files) if model == 'worker' else 'APPROVE')
                data = json.dumps(dict(model=model, choices=[
                    dict(message=dict(content=answer), finish_reason='stop')])).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        def server(label):
            svc = http.server.HTTPServer(('127.0.0.1', 0), Handler)
            svc.label = label
            self.addCleanup(svc.server_close)
            self.addCleanup(svc.shutdown)
            threading.Thread(target=svc.serve_forever, daemon=True).start()
            return svc.server_port

        a, b = server('first'), server('second')
        self.init(lead=f'@openai-local lead {a}', coder=f'@openai-local worker {a}')
        (self.policy/'models').write_text('lead @openai-local lead\ncoder @openai-local worker')
        (self.policy/'finance').write_text('mission 22\nlead 5 20\ncoder 1 2')
        (self.policy/'standby').write_text(f'lead {b}\ncoder {b}')

    def test_every_attempt_is_reserved(self):
        self.configure(503)
        self.cli('setup')
        self.cli('run', code=7)
        self.cli('authorize')
        self.cli('run')
        self.assertEqual(self.snapshot()['reservedMicrousd'], 22)
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.cli('usage').count('standby'), 3)
        self.assertEqual(self.calls, [(label, role) for role in ['lead','worker','lead']
                                      for label in ['first','second']])

    def test_access_denial_never_switches(self):
        self.configure(403)
        self.cli('setup')
        self.cli('run', code=5)
        self.assertEqual(self.snapshot()['phase'], 'blocked')
        self.assertEqual(self.calls, [('first','lead')])

    def test_changed_or_unpinned_standby_refused(self):
        self.configure(503)
        (self.policy/'standby').write_text('lead 80')
        self.cli('setup', code=1)
        (self.policy/'standby').write_text('advisor 8001')
        self.cli('setup', code=1)
        (self.policy/'standby').write_text('lead 8001')
        self.cli('setup')
        (self.policy/'standby').write_text('lead 8002')
        self.cli('run', code=6)
        self.assertFalse(self.calls)


if __name__ == '__main__':
    unittest.main(verbosity=2)
