"""Two logical clients, one loopback server, intermittent transport failures."""
import hashlib
import http.server
import json
import os
import threading
import unittest
import projects


class Recovery(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot

    def test_transport_failure_keeps_candidate_and_accounts_for_retries(self):
        seen = []
        files = self.files

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                payload = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                seen.append(payload)
                n = len(seen)
                if n in (1, 3, 5):
                    self.send_error(429 if n == 3 else 503)
                    return
                reply = {2: 'TASK repair and document', 4: json.dumps(files), 6: 'APPROVE'}[n]
                data = json.dumps(dict(model=payload['model'], choices=[
                    dict(message=dict(content=reply), finish_reason='stop')])).encode()
                self.send_response(200)
                self.send_header('Content-Length', str(len(data)))
                self.end_headers()
                self.wfile.write(data)

        with http.server.HTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                self.init(lead=f'@openai-local lead {server.server_port}',
                          coder=f'@openai-local worker {server.server_port}')
                (self.policy/'finance').write_text('mission 22\nlead 5 20\ncoder 1 2\n')
                (self.policy/'structured').touch()
                self.cli('setup')
                self.cli('run', code=7)
                self.cli('authorize')
                self.cli('resume')
            finally:
                server.shutdown()
                thread.join()
        self.assertEqual([p['model'] for p in seen], ['lead']*2 + ['worker']*2 + ['lead']*2)
        self.assertEqual(seen[-1], seen[-2])
        self.assertIn('response_format', seen[2])
        self.assertEqual(self.snapshot()['reservedMicrousd'], 22)
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertEqual(self.cli('history').count(' testing '), 1)

    def test_installed_agent_uses_stdin_and_pinned_executable(self):
        client = self.root/'codex'
        payload = json.dumps(dict(type='item.completed',
            item=dict(type='agent_message', text=json.dumps(self.files))))
        client.write_text("""#!/bin/sh
set -eu
test "$1" = exec
test -z "${GOSH_SECRET-}"
test ! -f policy/verify
echo "$@" | grep -q -- '--sandbox read-only' || exit 2
grep -q 'Current files'
printf '%%s\\n' '%s'
echo '{"type":"turn.completed"}'
""" % payload)
        client.chmod(0o700)
        self.init(coder='@codex worker')
        digest = hashlib.sha256(client.read_bytes()).hexdigest()
        (self.policy/'codex').write_text(str(client)+' '+digest)
        for cmd in ('setup', 'step', 'authorize', 'run'):
            self.cli(cmd)
        self.assertEqual(self.snapshot()['phase'], 'merged')

    def test_verifier_workspace_sees_exact_blobs(self):
        (self.repo/'.gitattributes').write_text('src/total.py text eol=crlf\n')
        self.git('add', '.gitattributes')
        self.commit('checkout normalization')
        self.init()
        self.cli('setup')
        self.cli('step', code=1)
        self.assertFalse((self.journal/'input-2').exists())


if __name__ == '__main__':
    os.environ['GOSH_SECRET'] = 'never-forward'
    unittest.main(verbosity=2)
