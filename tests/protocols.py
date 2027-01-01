"""Wire-contract fixtures. No external hosts or credentials."""
import http.server
import json
import threading
import unittest
import integration

CASES={
    '@responses-local':('/v1/responses', {'output':[{'type':'message','content':[{'type':'output_text','text':'42'}]}],'status':'completed','usage':{'total_tokens':9}}),
    '@azure-local':('/openai/v1/responses', {'output':[{'type':'message','content':[{'type':'output_text','text':'42'}]}],'status':'completed','usage':{'total_tokens':9}}),
    '@anthropic-local':('/v1/messages', {'content':[{'type':'text','text':'42'}],'stop_reason':'end_turn','usage':{'input_tokens':6,'output_tokens':3}}),
    '@google-local':('/v1beta/models/worker:generateContent', {'candidates':[{'content':{'parts':[{'text':'42'}]},'finishReason':'STOP'}],'usageMetadata':{'totalTokenCount':9}}),
    '@vertex-local':('/v1/publishers/google/models/worker:generateContent', {'candidates':[{'content':{'parts':[{'text':'42'}]},'finishReason':'STOP'}],'usageMetadata':{'totalTokenCount':9}}),
    '@bedrock-local':('/model/worker/converse', {'output':{'message':{'content':[{'text':'42'}]}},'stopReason':'end_turn','usage':{'totalTokens':9}}),
    '@mistral-local':('/v1/conversations', {'outputs':[{'type':'message.output','content':'42'}],'usage':{'total_tokens':9}}),
}


class Wire(unittest.TestCase):
    setUp=integration.Mission.setUp
    call=integration.Mission.call
    start=integration.Mission.start
    git=integration.Mission.git
    unchanged=integration.Mission.unchanged

    def exercise(self,transport,model='worker',valid=True,provider='fixture',alter=None):
        path,payload=CASES[transport]
        if alter:
            payload = json.loads(json.dumps(payload))
            alter(payload)
        seen=[]
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self,*args): pass
            def do_POST(self):
                body=json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                seen.append((self.path,body,self.headers))
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(dict(payload,model=model,provider=provider)).encode())
        with http.server.HTTPServer(('127.0.0.1',0),Handler) as server:
            thread=threading.Thread(target=server.serve_forever,args=(0.02,),daemon=True)
            thread.start()
            try:
                self.start(coder=f'{transport} worker {server.server_port}',requests='3',
                           models=f'coder {transport} worker fixture',caps=transport+' 1',
                           finance='mission 9\nlead 0 0\ncoder 9 9\nadvisor 0 0\nprovider.fixture 9\n'+transport+' 9')
                self.call('run',valid)
            finally:
                server.shutdown()
                thread.join()
        self.assertEqual(len(seen),1)
        self.assertEqual(seen[0][0],path)
        self.assertEqual(seen[0][2]['X-GoshCoder-Provider'],'fixture')
        self.assertEqual(seen[0][2]['X-GoshCoder-Max-MicroUSD'],'9')
        body=seen[0][1]
        self.assertIn('assignment=solution.txt',json.dumps(body))
        self.assertIn('Return only',json.dumps(body))
        if valid:
            self.assertEqual(self.git('show','main:solution.txt'),'42')
            self.assertIn('Known tokens 9',self.call('usage'))
        else:
            self.unchanged()

    def test_wrong_gateway(self):
        self.exercise('@responses-local',provider='different',valid=False)

    def test_provider_cap(self):
        self.start(coder='@openai-local worker 11111',models='coder @openai-local worker fixture',
                   finance='mission 9\nlead 0 0\ncoder 9 9\nadvisor 0 0\nprovider.fixture 8')
        self.call('run',False)
        self.assertFalse((self.m/'input-5').exists())
        self.unchanged()

    def test_mismatch(self):
        self.exercise('@anthropic-local','expensive',False)

    def test_bad_path(self):
        (self.root/'policy/coder').write_text('@google-local ../escape 19200')
        self.call('setup',False)


class TwoModels(unittest.TestCase):
    setUp = integration.Mission.setUp
    call = integration.Mission.call
    start = integration.Mission.start
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged

    def exercise(self, *, finance='', caps='', expected=3, reject=False):
        (self.root/'policy/advisor').unlink()
        seen = []
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                data = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                seen.append((data['model'], data['messages'], self.headers))
                system, prompt = data['messages']
                if data['model'] == 'builder':
                    reply = '42' if not reject or 'missing requirement' in prompt['content'] else '41'
                elif 'EVIDENCE' in prompt['content']:
                    reply = 'APPROVE' if '\n42\n' in prompt['content'] else 'missing requirement'
                else:
                    reply = 'Return the correct sum.'
                payload = dict(model=data['model'], provider='fixture', usage={'total_tokens': 7},
                               choices=[dict(message={'content': reply}, finish_reason='stop')])
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(payload).encode())

        with http.server.HTTPServer(('127.0.0.1', 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, args=(0.02,), daemon=True)
            thread.start()
            try:
                opts = {}
                if caps:
                    opts['caps'] = caps
                self.start(lead=f'@openai-local planner {server.server_port}',
                           coder=f'@openai-local builder {server.server_port}',
                           models='lead @openai-local planner fixture\ncoder @openai-local builder fixture',
                           verify='grep -Eq "^4[12]$" "$1"',
                           finance=finance or 'mission 10\nlead 2 6\ncoder 1 4\nprovider.fixture 10',
                           **opts)
                self.call('run', expected > 2)
            finally:
                server.shutdown()
                thread.join()

        self.assertEqual([x[0] for x in seen], ['planner', 'builder', 'planner', 'builder', 'planner'][:expected])
        for name, messages, headers in seen:
            self.assertEqual(headers['X-GoshCoder-Provider'], 'fixture')
            self.assertEqual(headers['X-GoshCoder-Max-MicroUSD'], '2' if name == 'planner' else '1')
            self.assertEqual(len(messages), 2)
        self.assertIn(f'Known tokens {7*expected}', self.call('usage'))
        if expected > 2:
            self.assertNotEqual(seen[0][1][0], seen[2][1][0])
            self.assertIn('exit=0', seen[2][1][1]['content'])
            self.assertIn('reviewing', self.call('history'))
            self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        else:
            self.unchanged()
            self.assertFalse((self.m/'input-9').exists())

    def test_lead_reviews_and_corrects(self):
        self.exercise(reject=True, expected=5)
        self.assertIn('Reserved 8 / 10', self.call('usage'))

    def test_overrun_stops_before_another_model_request(self):
        self.exercise(finance='mission 10\nlead 2 6\ncoder 1 4\ntokens 5 100', expected=1)
        self.assertFalse((self.m/'input-5').exists())
        self.assertIn('exceeded a token reservation', self.call('usage'))
        self.assertIn('Further calls stopped', self.call('run', False))

    def test_review_shares_lead_budget(self):
        self.exercise(finance='mission 10\nlead 2 2\ncoder 1 4', expected=2)

    def test_review_respects_shared_model_cost(self):
        self.exercise(finance='mission 10\nlead 2 6\ncoder 1 4\nmodel.planner 2', expected=2)

    def test_review_respects_shared_model_requests(self):
        self.exercise(caps='model.planner 1', expected=2)

    def test_coder_cannot_be_lead_even_with_separate_advisor(self):
        policy = self.root/'policy'
        (policy/'lead').write_bytes((policy/'coder').read_bytes())
        self.call('setup', False)
        self.assertFalse(self.m.exists())

    def test_missing_reviewer_is_not_an_empty_reviewer(self):
        policy = self.root/'policy'
        (policy/'advisor').write_text('')
        self.call('setup', False)
        self.assertFalse(self.m.exists())

    def test_direct_routes_require_matching_pins_and_positive_ceiling(self):
        policy = self.root/'policy'
        (policy/'advisor').unlink()
        config = {'lead': '@responses planner https://api.openai.com',
                  'models': 'lead @responses planner api.openai.com',
                  'finance': 'mission 100\nlead 2 4\ncoder 1 5', 'tokens': '8192 128'}
        for key, value in config.items():
            (policy/key).write_text(value)
        for field, value in [('lead', '@responses planner https://api.openai.com.invalid'),
                             ('lead', '@responses planner http://api.openai.com'),
                             ('models', 'lead @responses planner wrong'),
                             ('finance', 'mission 100\nlead 0 5\ncoder 1 5'),
                             ('tokens', '0 1'), ('tokens', '')]:
            with self.subTest(field=field):
                (policy/field).write_text(value)
                self.call('setup', False)
                self.assertFalse(self.m.exists())
                (policy/field).write_text(config[field])
        self.call('setup')  # Never issue a real provider request.
        (policy/'tokens').write_text('8192 256')
        self.assertIn('Policy changed', self.call('step', False))
        self.assertFalse((self.m/'input-2').exists())


def test_contradiction(transport, change):
    def run(self):
        self.exercise(transport, valid=False, alter=change)
    return run


def wrong_role(payload):
    # Provider-specific nesting of the generated message.
    if 'output' in payload:
        target = payload['output']
        message = target[0] if isinstance(target, list) else target['message']
    elif 'candidates' in payload:
        message = payload['candidates'][0]['content']
    elif 'outputs' in payload:
        message = payload['outputs'][0]
    else:
        message = payload
    message['role'] = 'user'


for transport in CASES:
    name = transport[1:-6]
    setattr(Wire, 'test_wrong_role_' + name, test_contradiction(transport, wrong_role))
    setattr(Wire, 'test_error_' + name, test_contradiction(
        transport, lambda p: p.update(error={'message':'contradictory completion'})))
    setattr(Wire,'test_'+transport[1:-6],lambda self,t=transport:self.exercise(t))

if __name__=='__main__':
    unittest.main()
