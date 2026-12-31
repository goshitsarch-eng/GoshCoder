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

    def exercise(self,transport,model='worker',valid=True,provider='fixture'):
        path,payload=CASES[transport]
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


for transport in CASES:
    setattr(Wire,'test_'+transport[1:-6],lambda self,t=transport:self.exercise(t))

if __name__=='__main__':
    unittest.main()
