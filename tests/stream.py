"""Loopback SSE contracts. Every case uses an isolated local mission."""
import http.server
import subprocess as sp
import json
import threading
import unittest

import integration


def events(model, answer):
    def event(delta, finish=None):
        return dict(id='chat-1', model=model, provider='fixture',
                    object='chat.completion.chunk', usage=None,
                    choices=[dict(index=0, delta=delta, finish_reason=finish)])

    totals = event({})
    totals.update(choices=[], usage=dict(prompt_tokens=5, completion_tokens=2, total_tokens=7))
    return [event(dict(role='assistant')), event(dict(content=answer[:1])),
            event(dict(content=answer[1:])), event({}, 'stop'), totals]


def encode(chunks):
    data = ''.join("data: " + json.dumps(c, ensure_ascii=False) + '\r\n\r\n' for c in chunks)
    return (': ping\n\n' + data + 'data: [DONE]\n\n').encode()


class Streaming(unittest.TestCase):
    setUp = integration.Mission.setUp
    call = integration.Mission.call
    start = integration.Mission.start
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged

    def exercise(self, mutate=None, transform=None, expect_abort=False, status=200, cut=False):
        seen = []
        closed = threading.Event()
        valid = mutate is None and transform is None and status == 200 and not cut

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                model = data['model']
                seen.append((model, data, self.headers))
                answer = ['π plan', '42', 'APPROVE'][len(seen)-1] if valid else 'APPROVE'
                chunks = events(model, answer)
                if mutate:
                    mutate(chunks)
                raw = encode(chunks)
                if transform:
                    raw = transform(raw)
                if status != 200:
                    self.send_error(status)
                    return
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                if cut:
                    self.send_header('Content-Length', str(len(raw) + 1))
                self.end_headers()
                try:
                    # Include a split inside UTF-8 and across line boundaries.
                    split = raw.find('π'.encode()) + 1
                    self.wfile.write(raw[:split])
                    for i in range(split, len(raw), 53 if valid else len(raw)):
                        self.wfile.write(raw[i:i+53] if valid else raw)
                    if expect_abort:
                        self.connection.settimeout(3)
                        if not self.connection.recv(1):
                            closed.set()
                except ConnectionError:
                    closed.set()
                except TimeoutError:
                    pass

        with http.server.HTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
            thread.start()
            try:
                port = server.server_port
                if valid:
                    (self.root/'policy/advisor').unlink()
                    self.start(lead=f'@openai-local planner {port}',
                               coder=f'@openai-local builder {port}', stream='',
                               models='lead @openai-local planner fixture\ncoder @openai-local builder fixture')
                else:
                    self.start(advisor=f'@openai-local judge {port}', requests='3', stream='',
                               models='advisor @openai-local judge fixture')
                output = self.call('run', valid)
                if status != 200:
                    self.assertIn(f'Provider HTTP {status}.', output)
            finally:
                server.shutdown()
                thread.join()

        self.assertEqual([m for m, _, _ in seen], ['planner', 'builder', 'planner'] if valid else ['judge'])
        for _, request, headers in seen:
            self.assertTrue(request['stream'])
            self.assertEqual(request['stream_options'], {'include_usage': True})
            self.assertEqual(headers['Accept'], 'text/event-stream')
            self.assertEqual(headers['X-GoshCoder-Provider'], 'fixture')
        if valid:
            self.assertEqual(self.git('show', 'main:solution.txt'), '42')
            self.assertIn('π plan', (self.m/'plan').read_text())
            self.assertIn('Known tokens 21', self.call('usage'))
            self.assertEqual([p.read_text() for p in self.m.glob('breakdown-*')], ['5 2']*3)
        else:
            self.unchanged()
            self.assertEqual((self.m/'review').read_text(), '')
            self.assertFalse(list(self.m.glob('breakdown-*')))
        if expect_abort:
            self.assertTrue(closed.is_set(), 'client waited for EOF on an already invalid event')

    def stalled(self, prefix):
        waiting = threading.Event()
        closed = threading.Event()

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers['Content-Length']))
                self.send_response(200)
                self.send_header('Content-Type', 'text/event-stream')
                self.end_headers()
                self.wfile.write(prefix)
                waiting.set()
                self.connection.settimeout(8)
                try:
                    if not self.connection.recv(1):
                        closed.set()
                except ConnectionError:
                    closed.set()
                except TimeoutError:
                    pass

        with http.server.HTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
            thread.start()
            try:
                self.start(advisor=f'@openai-local judge {server.server_port}', stream='',
                           models='advisor @openai-local judge fixture')
                with sp.Popen([integration.APP, 'run'], cwd=self.root, stdout=sp.PIPE,
                              stderr=sp.PIPE, text=True) as proc:
                    self.assertTrue(waiting.wait(10))
                    self.call('cancel')
                    self.assertTrue(closed.wait(3), 'curl remained blocked waiting for a line')
                    out, err = proc.communicate(timeout=4)
                    self.assertIn('Stopped during provider stream.', out, err)
                    self.assertNotEqual(proc.returncode, 0)
            finally:
                server.shutdown()
                thread.join()
        state = json.loads(sp.check_output([integration.APP, 'status', '--json'], cwd=self.root))
        self.assertEqual((state['phase'], state['requests']), ('cancelled', 3))
        self.assertFalse(state['approvalCurrent'])
        self.unchanged()

    def test_cancel_before_first_event(self):
        self.stalled(b'')

    def test_cancel_mid_line(self):
        self.stalled(b'data: {"id":"unfinished')

    def test_two_models(self):
        self.exercise()

    def test_service_unavailable(self):
        self.exercise(status=503)

    def test_stream_policy_bound(self):
        self.start(stream='')
        (self.root/'policy/stream').unlink()
        self.call('run', False)
        self.unchanged()

    def test_size(self):
        self.exercise(transform=lambda raw: (b':' + b'x'*32767 + b'\n')*32 + raw)

    def test_wrong_role(self):
        self.exercise(mutate=lambda c: c[0]['choices'][0]['delta'].update(role='user'))

    def test_injected_status(self):
        self.exercise(transform=lambda raw: raw + b'200\n')

    def test_error(self):
        self.exercise(mutate=lambda c: c[1].update(error={'message': 'invalid'}))

    def test_incomplete_http_body_even_after_done(self):
        self.exercise(cut=True)

    def test_interrupted(self):
        self.exercise(transform=lambda raw: raw.split(b'[DONE]')[0])

    def test_no_done(self):
        self.exercise(transform=lambda raw: raw.split(b'data: [DONE]')[0])

    def test_limit(self):
        self.exercise(transform=lambda raw: b':' + b'x'*65536 + b'\n\n' + raw)

    def test_missing_stop(self):
        self.exercise(mutate=lambda c: c.pop(3))

    def test_missing_usage(self):
        self.exercise(mutate=lambda c: c.pop())

    def test_invalid_usage(self):
        self.exercise(mutate=lambda c: c[-1]['usage'].update(total_tokens=4))

    def test_swapped_model_aborts_before_eof(self):
        self.exercise(mutate=lambda c: c[2].update(model='other'), expect_abort=True)

    def test_swapped_provider(self):
        self.exercise(mutate=lambda c: c[-1].update(provider='other'))

    def test_swapped_id(self):
        self.exercise(mutate=lambda c: c[3].update(id='other'))

    def test_tool(self):
        self.exercise(mutate=lambda c: c[1]['choices'][0]['delta'].update(tool_calls=[{}]))

    def test_truncated(self):
        self.exercise(mutate=lambda c: c[3]['choices'][0].update(finish_reason='length'))

    def test_trailing_event(self):
        self.exercise(transform=lambda raw: raw + b'data: [DONE]\n\n')

    def test_multiple_choices(self):
        self.exercise(mutate=lambda c: c[2]['choices'].append(c[2]['choices'][0]))

    def test_invalid_final_delimiter(self):
        self.exercise(transform=lambda raw: raw[:-1])


if __name__ == '__main__':
    unittest.main()
