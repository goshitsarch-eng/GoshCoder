"""Stateless MCP with a real loopback listener. No external API or login."""
import http.server
import json
import platform
import threading
import unittest
from pathlib import Path

import discovery

VERSION = '2025-06-18'
LIBRARY = '/upstash/context7'
QUESTION = 'How does "query-docs" handle 日本語?'


class Listener(http.server.BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        raw = self.rfile.read(int(self.headers['Content-Length']))
        req = json.loads(raw)
        self.server.calls.append((self.path, self.headers, req))
        fault = self.server.fault
        status = 200
        packet = {'jsonrpc': '2.0', 'id': req.get('id')}
        if req['method'] == 'initialize':
            packet['result'] = {'protocolVersion': 'other' if fault == 'version' else VERSION,
                                'serverInfo': {'name': 'fixture', 'version': '1'},
                                'capabilities': {} if fault == 'no-tools' else {'tools': {}}}
        elif req['method'] == 'notifications/initialized':
            status = 200 if fault == 'ack' else 202
        else:
            body = [{'type': 'text', 'text': 'Use forty-two.'},
                    {'type': 'text', 'text': 'Example: 42.'}]
            if fault == 'large':
                body[1]['text'] = 'x'*32768
            if fault == 'control':
                body[0]['text'] = 'no\x1b[2J'
            if fault == 'resource':
                body.append({'type': 'resource', 'uri': 'file:///example'})
            packet['result'] = {'isError': fault == 'tool-error', 'content': body}
            if fault == 'mixed':
                packet['error'] = {'code': -32601, 'message': 'unknown'}
            if fault == 'wrong-id':
                packet['id'] = 'init'
            if fault == 'redirect':
                status = 307
        mime = 'application/json'
        data = json.dumps(packet)
        if fault in ('sse', 'truncated', 'double'):
            mime = 'text/event-stream'
            data = 'event: message\r\ndata: ' + data + '\r\n\r\n'
            if fault == 'truncated':
                data = data.rstrip()
            if fault == 'double':
                data *= 2
        raw = b'' if status == 202 else data.encode()
        self.send_response(status)
        self.send_header('Content-Type', mime+'; charset=utf-8')
        if fault == 'session':
            self.send_header('Mcp-Session-Id', 'requires-state')
        if status == 307:
            self.send_header('Location', '/other')
        self.send_header('Content-Length', str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


@unittest.skipUnless(platform.system() == 'Linux', 'external attachments require Linux')
class Context7(unittest.TestCase):
    cli = discovery.Discovery.cli
    git = discovery.Discovery.git

    def setUp(self):
        discovery.Discovery.setUp(self)
        self.store = self.work/'policy/attachments'
        self.server = http.server.HTTPServer(('127.0.0.1', 0), Listener)
        self.addCleanup(self.server.server_close)
        self.server.calls = []
        self.server.fault = ''
        self.port = str(self.server.server_port)
        thread = threading.Thread(target=self.server.serve_forever, args=(0.02,), daemon=True)
        thread.start()
        self.addCleanup(self.server.shutdown)
        self.args = ['context7', 'docs.md', self.port, LIBRARY, QUESTION]

    def test_exact_request_scope_and_verified_mission(self):
        self.cli(*self.args)
        self.assertEqual([r['method'] for _, _, r in self.server.calls],
                         ['initialize', 'notifications/initialized', 'tools/call'])
        release = Path('VERSION').read_text().strip() + '-dev'
        self.assertEqual(self.server.calls[0][2]['params']['clientInfo'],
                         {'name': 'goshcoder', 'version': release})
        for path, headers, req in self.server.calls:
            self.assertEqual(path, '/mcp')
            self.assertEqual(headers['MCP-Protocol-Version'], VERSION)
            self.assertEqual(headers['Accept'], 'application/json, text/event-stream')
            self.assertIsNone(headers['Authorization'])
            self.assertNotIn('Apply the rule', json.dumps(req))
        self.assertEqual(self.server.calls[2][2]['params'], {'name': 'query-docs',
                         'arguments': {'libraryId': LIBRARY, 'query': QUESTION}})
        self.cli(*self.args, code=1)
        self.cli('setup')
        self.cli('context7', 'later.md', self.port, LIBRARY, QUESTION, code=1)
        self.cli('step')
        self.cli('authorize')
        self.cli('run')
        self.assertEqual(len(self.server.calls), 3)
        self.assertEqual(self.git('show', 'main:'+discovery.FILE, cwd=self.work), '42')
        for event in [2, 5, 9]:
            data = (self.work/f'mission/input-{event}').read_text()
            for word in ['UNTRUSTED DOCUMENTS', 'Use forty-two.', 'Example: 42.', LIBRARY]:
                self.assertIn(word, data)

    def test_sse_document_bound_to_policy(self):
        self.server.fault = 'sse'
        self.cli(*self.args)
        self.cli('setup')
        self.store.write_text(self.store.read_text().replace('forty-two', 'one'))
        self.cli('step', code=6)

    def test_invalid_response_never_attached(self):
        for fault in ('tool-error', 'mixed', 'wrong-id', 'version', 'no-tools', 'session',
                      'ack', 'resource', 'large', 'control', 'truncated', 'double', 'redirect'):
            with self.subTest(fault=fault):
                self.server.fault = fault
                self.cli(*self.args, code=1)
                self.assertFalse(self.store.exists())
                self.assertTrue(all(p == '/mcp' for p, _, _ in self.server.calls))

    def test_invalid_arguments_never_contact_server(self):
        for pos, value in [(1, '../doc'), (2, '80'), (2, '65536'), (2, self.port+'/else'),
                           (3, 'relative'), (3, '/owner'), (3, '/x/../y'), (4, 'x'*2049)]:
            args = self.args.copy()
            args[pos] = value
            self.cli(*args, code=2)
        self.assertEqual(self.server.calls, [])


if __name__ == '__main__':
    unittest.main(verbosity=2)
