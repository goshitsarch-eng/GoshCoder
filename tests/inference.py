"""Per-role HTTP bounds, private direct streaming and reservation warnings."""
import http.server
import json
import subprocess
import sys
import threading
import time
import unittest

import azure
import integration
import stream


TERMS = '''mission 10
lead 4 8
coder 2 2
tokens 512 1536
@ollama 2
provider.fixture 10
model.planner 8
warn 50
warn.tokens 75
warn.lead 75
warn.@ollama 100
warn.provider.fixture 50
warn.model.planner 100
'''


class Limits(unittest.TestCase):
    git = integration.Mission.git
    call = integration.Mission.call
    unchanged = integration.Mission.unchanged

    def setUp(self):
        integration.Mission.setUp(self)
        self.p = self.root/'policy'
        (self.p/'advisor').unlink()
        self.calls = []
        self.mode = 'ok'
        case = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                case.calls.append(request)
                if self.path == '/v1beta/models/planner:generateContent':
                    model = 'planner'
                else:
                    model = request['model']
                answer = ['plan', '42', 'APPROVE'][len(case.calls)-1]
                if case.mode == 'timeout':
                    time.sleep(1.6)
                if self.path == '/api/chat':
                    reply = dict(model=model,provider='fixture',done=True,done_reason='stop',
                                 prompt_eval_count=9,eval_count=1,message=dict(content=answer))
                else:
                    count = 129 if case.mode == 'excess' else 2
                    reply = dict(model=model,provider='fixture',
                                 choices=[dict(message=dict(content=answer), finish_reason='stop')],
                                 usage=dict(prompt_tokens=5,completion_tokens=count,total_tokens=5+count))
                    if case.mode == 'missing':
                        del reply['usage']
                if case.mode == 'missing-model':
                    del reply['model']
                if case.mode == 'unfinished':
                    del reply['choices'][0]['finish_reason']
                if case.mode == 'cache':
                    reply = dict(model=model,provider='fixture',content=[dict(type='text',text='plan')],
                                 stop_reason='end_turn', usage=dict(input_tokens=3,output_tokens=2,
                                 cache_read_input_tokens=4,cache_creation_input_tokens=5))
                if case.mode == 'thinking':
                    item = dict(content=dict(parts=[dict(text='plan')]),finishReason='STOP')
                    reply = dict(model=model,provider='fixture',candidates=[item],
                                 usageMetadata=dict(promptTokenCount=6,candidatesTokenCount=3,
                                 cachedContentTokenCount=2,thoughtsTokenCount=5,totalTokenCount=14))
                if request.get('stream'):
                    raw = stream.encode(stream.events(model, answer))
                else:
                    raw = json.dumps(reply).encode()
                try:
                    self.send_response(200)
                    self.end_headers()
                    self.wfile.write(raw)
                except ConnectionError:
                    pass

        server = http.server.HTTPServer(('127.0.0.1', 0), Handler)
        thread = threading.Thread(target=server.serve_forever, args=(.02,), daemon=True)
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        (self.p/'lead').write_text(f'@openai-local planner {server.server_port}')
        (self.p/'coder').write_text(f'@ollama worker {server.server_port}')
        (self.p/'models').write_text('lead @openai-local planner fixture\ncoder @ollama worker fixture')
        (self.p/'finance').write_text(TERMS)
        self.limits = self.p/'inference'
        self.limits.write_text('lead 20000 128 6\ncoder 20000 64 8\nadvisor 20000 16 4 stream')

    def accounting(self):
        raw = subprocess.check_output([integration.APP, 'usage', '--json'], cwd=self.root,
                                      text=True, timeout=15)
        self.assertNotIn('private-sentinel', raw)
        return json.loads(raw)

    def test_machine_ledger(self):
        terms = TERMS.replace('512 1536', '16 48') + 'rate.lead 100 200\nrate.coder 100 100\n'
        (self.p/'finance').write_text(terms)
        (self.p/'objective').write_text('Deliver private-sentinel')
        self.call('setup')
        initial = self.accounting()
        self.assertEqual(initial['events'], [])
        self.assertEqual(initial['remainingMicrousd'], 10)
        self.assertIsNone(initial['actualMicrousd'])
        self.assertIsNone(initial['estimatedMicrousd'])
        for action in ['step','authorize','run']:
            self.call(action)
        data = self.accounting()
        self.assertEqual(data['knownTokens'], 24)
        self.assertEqual(data['missingReports'], 0)
        self.assertEqual(data['requests'], 3)
        self.assertEqual(data['remainingRequests'], 3)
        self.assertEqual(data['reservedTokens'], 48)
        self.assertEqual(data['remainingTokens'], 0)
        self.assertEqual(data['reservedMicrousd'], 10)
        self.assertEqual(data['remainingMicrousd'], 0)
        self.assertEqual(data['estimatedMicrousd'], 3)
        self.assertIsNone(data['actualMicrousd'])
        self.assertIsNone(data['subscriptionQuota'])
        events = data['events']
        self.assertEqual([e['role'] for e in events], ['lead','coder','advisor'])
        self.assertEqual([e['inputTokens'] for e in events], [5,9,5])
        self.assertEqual([e['outputTokens'] for e in events], [2,1,2])
        self.assertEqual([e['reservedMicrousd'] for e in events], [4,2,4])
        self.assertEqual(events[0]['route'], events[2]['route'])
        self.assertEqual(events[2]['route']['connection'], 'lead')
        self.assertEqual(events[1]['route']['provider'], 'fixture')
        self.assertEqual(events[1]['route']['model'], 'worker')
        self.assertTrue(events[1]['route']['endpoint'].startswith('http://127.0.0.1:'))
        for event, cost in zip(events,[2,0,3]):
            subprocess.run([integration.APP, 'settle', str(event['event']), str(cost)],
                           cwd=self.root, capture_output=True, timeout=15, check=True)
        result = self.accounting()
        self.assertEqual(result['actualMicrousd'], 5)
        self.assertEqual([e['actualMicrousd'] for e in result['events']], [2,0,3])
        self.assertIn('Reconciled 5 micro-USD', self.call('usage'))
        self.assertNotIn('Cost unknown', self.call('usage'))
        (self.m/'breakdown-5').write_text('99 1')
        partial = self.accounting()
        self.assertIsNone(partial['estimatedMicrousd'])
        self.assertEqual(partial['estimatedSubtotalMicrousd'], 2)
        self.assertEqual(partial['estimatedEvents'], 2)
        self.assertIsNone(partial['events'][1]['inputTokens'])
        self.assertEqual(partial['events'][1]['reportedTokens'], 10)
        self.assertEqual(partial['actualMicrousd'], 5)

    def test_accounting_without_terms_and_changed_policy(self):
        (self.p/'finance').unlink()
        self.call('setup')
        self.call('step')
        first = self.accounting()
        self.assertIsNone(first['reservedMicrousd'])
        self.assertIsNone(first['events'][0]['reservedMicrousd'])
        self.assertEqual(first['knownTokens'], 7)
        (self.p/'lead').write_text('echo private-sentinel')
        stale = self.accounting()
        self.assertFalse(stale['policyMatches'])
        self.assertIsNone(stale['events'][0]['route'])
        self.assertEqual(stale['events'][0]['adapter'], '@openai-local')
        self.assertEqual(len(self.calls), 1)

    def test_limits_warnings_and_ledger(self):
        self.call('setup')
        self.call('step')
        self.assertIn('Inference limits', self.call('plan'))
        self.call('authorize')
        report = self.call('run')
        for key in ('mission', 'lead', 'tokens', '@ollama', 'provider.fixture', 'model.planner'):
            self.assertEqual(report.count(f'Warning threshold reached for {key} ('), 1, report)
        self.assertEqual(len(self.calls), 3)
        plan, code, review = self.calls
        self.assertEqual(plan['max_completion_tokens'], 128)
        self.assertFalse(plan['stream'])
        self.assertEqual(code['options'], {'num_predict':64})
        self.assertEqual(review['max_completion_tokens'], 16)
        self.assertTrue(review['stream'])
        self.assertEqual(review['stream_options'], {'include_usage':True})
        usage = self.call('usage')
        self.assertIn('Known tokens 24', usage)
        self.assertIn('Remaining mission  0 micro-USD', usage)
        self.assertIn('Remaining lead  0 micro-USD', usage)
        self.assertIn('Remaining provider.fixture  0 micro-USD', usage)
        self.assertNotIn('Warning threshold reached for', self.call('run'))

    def test_shared_settings(self):
        self.limits.write_text('lead 20000 80 6 stream')
        for action in ['setup','step','authorize','run']:
            self.call(action)
        self.assertEqual([body['stream'] for body in self.calls], [True, False, True])
        self.assertNotIn('options', self.calls[1])
        self.assertEqual(self.calls[-1]['max_completion_tokens'], 80)

    def test_reject_before_sending_large_request(self):
        self.limits.write_text('lead 3 64 10')
        self.call('setup')
        self.assertIn('byte limit for lead', self.call('step'))
        self.assertFalse(self.calls)
        self.assertIn('Reserved 4 / 10 micro-USD', self.call('usage'))
        self.unchanged()

    def test_overrun_metered_but_rejected(self):
        self.mode = 'excess'
        self.call('setup')
        self.assertIn('blocked', self.call('step'))
        self.assertIn('Known tokens 134', self.call('usage'))
        self.unchanged()

    def test_missing_usage(self):
        self.mode = 'missing'
        self.call('setup')
        self.assertIn('blocked', self.call('step'))
        self.assertIn('Missing reports 1', self.call('usage'))
        observed = self.accounting()
        self.assertEqual(observed['missingReports'], 1)
        self.assertIsNone(observed['events'][0]['reportedTokens'])
        self.assertEqual(observed['events'][0]['reservedMicrousd'], 4)
        self.unchanged()

    def test_missing_model(self):
        self.mode = 'missing-model'
        (self.p/'models').unlink()
        (self.p/'finance').unlink()
        self.call('setup')
        self.assertIn('blocked', self.call('step'))

    def test_unfinished_choice(self):
        self.mode = 'unfinished'
        self.call('setup')
        self.assertIn('blocked', self.call('step'))

    def cached_usage(self, mode, adapter, pair):
        self.mode = mode
        for name in ['lead', 'models']:
            p = self.p/name
            p.write_text(p.read_text().replace('@openai-local', adapter))
        self.limits.write_text('lead 20000 128 6')
        self.call('setup')
        self.assertIn('planned',self.call('step'))
        self.assertIn('Known tokens 14',self.call('usage'))
        self.assertEqual((self.m/'breakdown-2').read_text(),pair)

    def test_anthropic_cache(self):
        self.cached_usage('cache','@anthropic-local','12 2')
        self.assertEqual(self.calls[0]['max_tokens'],128)

    def test_google_thinking(self):
        self.cached_usage('thinking','@google-local','6 8')
        self.assertEqual(self.calls[0]['generationConfig']['maxOutputTokens'],128)

    def test_deadline(self):
        self.mode = 'timeout'
        self.limits.write_text('lead 20000 128 1')
        self.call('setup')
        self.assertIn('Provider deadline exceeded', self.call('step'))
        self.unchanged()

    def test_bad_settings(self):
        for bad in ('', 'lead 0 16 10', 'lead 100 15 10', 'lead 100 131073 10',
                    'lead 1048577 32 10', 'lead 12 16 601', 'lead 12 16 0',
                    'other 42 16 40', 'coder 4000 20 4 stream', 'lead 123 16 4 unsafe',
                    'lead 20000 128 5\nlead 20000 128 5'):
            with self.subTest(bad=bad):
                self.limits.write_text(bad)
                self.call('setup', False)
        self.limits.write_text('lead 20000 128 4')
        self.call('setup')
        self.limits.write_text('lead 20000 256 4')
        self.call('step',False)
        self.assertFalse(self.calls)

    def test_invalid_warnings(self):
        for bad in ('warn.coder 0', 'warn.coder 101', 'warn.coder 20 50',
                    'warn.tokens 45', 'warn.unknown 1', 'warn.advisor 25', 'warn.@chat 60'):
            with self.subTest(bad=bad):
                (self.p/'finance').write_text(TERMS+bad)
                self.call('setup',False)
        self.assertFalse(self.calls)


CURL = r'''#!/usr/bin/python3
import json, sys
from pathlib import Path
args = sys.argv[1:]
assert args[-1] == 'https://api.openai.com/v1/chat/completions'
assert args[0] == '-q' and '--fail' in args and '--no-buffer' in args
assert args[args.index('--proto')+1] == '=https' and '--location' not in args
assert args[args.index('--max-time')+1] == '27'
assert args[args.index('@/case/key')-1] == '-H'
body = json.loads(Path(args[args.index('--data-binary')+1][1:]).read_text())
assert body['model'] == 'planner' and body['max_completion_tokens'] == 80
assert body['stream'] and body['stream_options'] == {'include_usage':True}
assert 'Accept: text/event-stream' in args
answer = 'scope and risks π' if 'Plan' in body['messages'][0]['content'] else 'APPROVE'
mode = Path('/case/mode').read_text()
with open('/case/trace','a') as f:
    print(answer, file=f)
def emit(chunk):
    print('data: '+json.dumps(chunk)+'\n')
base = dict(id='chatcmpl-fixture',model='planner',object='chat.completion.chunk')
choice = dict(index=0,delta=dict(role='assistant',content=answer),finish_reason=None)
emit(dict(base,choices=[choice],usage=None,obfuscation='random'))
if mode == 'changed': base['model']='other'
emit(dict(base,choices=[dict(index=0,delta={},finish_reason='stop')],usage=None))
count = 81 if mode == 'excess' else 2
if mode != 'missing':
    emit(dict(base,choices=[],usage=dict(prompt_tokens=5,completion_tokens=count,total_tokens=5+count)))
if mode != 'cut': print('data: [DONE]\n')
sys.stdout.write('200')
'''


@unittest.skipUnless(sys.platform == 'linux', 'uses a network namespace')
class PaidStream(unittest.TestCase):
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged
    call = azure.Azure.call
    no_secrets = azure.Azure.no_secrets

    def setUp(self):
        azure.Azure.setUp(self)
        (self.p/'lead').write_text('@chat planner https://api.openai.com')
        (self.p/'models').write_text('lead @chat planner api.openai.com')
        (self.p/'finance').write_text('mission 200\nlead 100 200\ncoder 0 0')
        (self.p/'inference').write_text('lead 20000 80 27 stream')
        self.variable = 'GOSHCODER_LEAD_CHAT_HEADERS'
        (self.tmp/'key').write_text('Authorization: Bearer private-sentinel')
        (self.tmp/'fake').write_text(CURL)

    def test_direct_stream_and_shared_review(self):
        for action in ['setup','step','authorize','run']:
            self.call(action)
        self.assertEqual((self.tmp/'trace').read_text().splitlines(), ['scope and risks π','APPROVE'])
        self.assertIn('Known tokens 14', self.call('usage'))
        self.assertEqual(self.git('show','main:solution.txt'), '42')
        self.no_secrets()

    def test_no_widening(self):
        for bad in ('lead 262145 512 60','lead 20000 513 60'):
            (self.p/'inference').write_text(bad)
            self.call('setup', False)
        self.assertFalse((self.tmp/'trace').exists())

    def rejected(self, mode):
        (self.tmp/'mode').write_text(mode)
        self.call('setup')
        self.assertIn('blocked', self.call('step'))
        self.assertIn('Reserved 100 / 200 micro-USD', self.call('usage'))
        self.no_secrets()
        self.unchanged()

    def test_missing_usage(self):
        self.rejected('missing')

    def test_model_change(self):
        self.rejected('changed')

    def test_cut(self):
        self.rejected('cut')

    def test_excess(self):
        self.rejected('excess')
        self.assertIn('Known tokens 86', self.call('usage'))


if __name__ == '__main__':
    unittest.main()
