"""Offline two-model Vertex AI and Bedrock acceptance using a private curl stand-in."""
import subprocess
import sys
import unittest

import integration

HOST = {'vertex':'us-central1-aiplatform.googleapis.com',
        'bedrock':'bedrock-runtime.us-east-1.amazonaws.com'}
MODEL = {'vertex':'model-1', 'bedrock':'vendor.model-v1:0'}
ACCOUNT = {'vertex':'VERTEX_US_CENTRAL1_TEAM_WEST', 'bedrock':'BEDROCK_US_EAST_1'}
TERMS = '''mission 250
lead 100 200
coder 50 50
tokens 50 150
rate.lead 1000 2000
rate.coder 500 1000
'''

CURL = r'''#!/usr/bin/python3
import json, os, sys
from pathlib import Path

args = sys.argv[1:]
assert args[0] == "-q" and args[args.index("--noproxy")+1] == "*"
assert args[args.index("--proto")+1] == "=https"
assert not set(args) & {"--location", "-L", "--insecure", "-k"}
assert "private-sentinel" not in repr(args) + repr(os.environ)
arg = args[args.index("--data-binary")+1]
assert arg.startswith("@mission/request-")
body = json.loads(Path(arg[1:]).read_text())
mode = Path("/case/mode").read_text()
assert "model" not in body and "tools" not in body
if args[-1] == ("https://us-central1-aiplatform.googleapis.com/v1/projects/team-west/"
                "locations/us-central1/publishers/google/models/model-1:generateContent"):
    provider = "vertex"
    assert body["generationConfig"] == {"maxOutputTokens": 512}
    assert body["contents"][0]["parts"][0]["text"]
    guide = body["systemInstruction"]["parts"][0]["text"]
else:
    provider = "bedrock"
    assert args[-1] == "https://bedrock-runtime.us-east-1.amazonaws.com/model/vendor.model-v1:0/converse"
    assert body["inferenceConfig"] == {"maxTokens": 512}
    assert body["messages"][0]["content"][0]["text"]
    guide = body["system"][0]["text"]
assert args[args.index("@/case/"+provider)-1] == "-H"
step = "plan" if "Plan" in guide else ("review" if "APPROVE" in guide else "code")
answer = {"plan":"Scope π. Check acceptance and risks.", "review":"APPROVE", "code":"42"}[step]
with open("/case/trace", "a") as trace:
    print(provider, step, file=trace)
block = {"text":answer}
if provider == "vertex":
    usage = dict(promptTokenCount=7, candidatesTokenCount=3, thoughtsTokenCount=2,
                 totalTokenCount=12)
    msg = dict(role="model", parts=[block])
    item = dict(finishReason="STOP", content=msg)
    data = dict(modelVersion="model-1", usageMetadata=usage, candidates=[item])
    if mode == "swap": data["modelVersion"] = "other"
    if mode == "absent": del data["modelVersion"]
    if mode == "usage": usage["totalTokenCount"] = 9
    if mode == "partial": item["finishReason"] = "MAX_TOKENS"
    if mode == "excess": usage.update(thoughtsTokenCount=512,totalTokenCount=522)
    if mode == "thought": block["thought"] = True
    if mode == "tool": block["functionCall"] = {}
    if mode == "multiple": data["candidates"].append(item)
    if mode == "blocked": data["promptFeedback"] = {"blockReason":"SAFETY"}
else:
    usage = dict(inputTokens=11,outputTokens=4,totalTokens=15)
    msg = dict(role="assistant",content=[block])
    data = dict(output=dict(message=msg),usage=usage,stopReason="end_turn")
    if mode == "swap": data["modelId"] = "other"
    if mode == "usage": usage["totalTokens"] = 8
    if mode == "partial": data["stopReason"] = "max_tokens"
    if mode == "excess": usage.update(outputTokens=513,totalTokens=524)
    if mode == "tool": block["toolUse"] = {}
    if mode == "multiple": msg["content"].append(block)
    if mode == "blocked": data["stopReason"] = "guardrail_intervened"
    if mode == "cache": usage["cacheReadInputTokens"] = 2
if mode == "unknown": usage.clear()
if mode == "role": msg["role"] = "user"
if mode == "error": data["error"] = {"message":"private-sentinel"}
if mode == "truncated": sys.stdout.write(json.dumps(data)[:-3]+"\n200")
elif mode.isdigit(): sys.stdout.write("private-sentinel\n"+mode)
else: sys.stdout.write(json.dumps(data,ensure_ascii=False)+"\n200")
'''


@unittest.skipUnless(sys.platform == 'linux', 'requires Linux network isolation')
class Regional(unittest.TestCase):
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged

    def setUp(self):
        integration.Mission.setUp(self)
        self.p = self.root/'policy'
        self.tmp = self.root.parent
        (self.p/'advisor').unlink()
        (self.p/'tokens').write_text('262144 512')
        for provider in HOST:
            path = self.tmp/provider
            path.write_text('Authorization: Bearer private-sentinel')
            path.chmod(0o600)
        (self.tmp/'mode').write_text('ok')
        (self.tmp/'fake').write_text(CURL)
        (self.tmp/'fake').chmod(0o700)
        self.configure('vertex')

    def configure(self, lead):
        coder = 'bedrock' if lead == 'vertex' else 'vertex'
        self.env = {'PATH':'/usr/bin:/bin'}
        pins = []
        finance = TERMS
        for role, service, cap in [('lead', lead, 200), ('coder', coder, 50)]:
            host, model = HOST[service], MODEL[service]
            (self.p/role).write_text(f'@{service} {model} https://{host}')
            project = ' team-west' if service == 'vertex' else ''
            pins.append(f'{role} @{service} {model} {host}{project}')
            finance += f'@{service} {cap}\nprovider.{host} {cap}\nmodel.{model} {cap}\n'
            self.env[f'GOSHCODER_{role.upper()}_{ACCOUNT[service]}_HEADERS'] = '/case/'+service
        (self.p/'models').write_text('\n'.join(pins))
        (self.p/'finance').write_text(finance)

    def call(self, action, ok=True):
        args = ['/usr/bin/bwrap', '--unshare-all', '--die-with-parent', '--ro-bind',
                '/usr', '/usr', '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/lib',
                '/lib', '--symlink', 'usr/lib64', '/lib64', '--proc', '/proc', '--dev',
                '/dev', '--tmpfs', '/tmp', '--bind', self.tmp, '/case', '--ro-bind',
                integration.APP, '/goshcoder', '--ro-bind', self.tmp/'fake', '/usr/bin/curl',
                '--chdir', '/case/work', '--', '/goshcoder', action]
        r = subprocess.run(args, text=True, capture_output=True, timeout=15, env=self.env)
        self.assertNotIn('private-sentinel', r.stdout + r.stderr)
        self.assertGreaterEqual(r.returncode, 0)
        self.assertEqual(r.returncode == 0, ok, (action, r.stdout, r.stderr))
        return r.stdout

    def private(self):
        for path in self.m.rglob('*'):
            if path.is_file():
                self.assertNotIn(b'private-sentinel', path.read_bytes(), path)

    def mission(self, lead, coder, tokens, estimated):
        self.configure(lead)
        for action in ['setup', 'step', 'authorize', 'run']:
            self.call(action)
        self.assertEqual((self.tmp/'trace').read_text().splitlines(),
                         [lead+' plan', coder+' code', lead+' review'])
        report = self.call('usage')
        self.assertIn(f'Known tokens {tokens}   Missing reports 0', report)
        self.assertIn('Reserved 250 / 250 micro-USD', report)
        self.assertIn(f'Estimated {estimated} micro-USD for 3/3 events', report)
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        self.private()

    def test_vertex_leads(self):
        self.mission('vertex', 'bedrock', 39, 44)

    def test_bedrock_leads(self):
        self.mission('bedrock', 'vertex', 42, 47)

    def test_invalid_pins(self):
        for name, before, after in [
            ('lead', HOST['vertex'], HOST['vertex']+'.example.com'),
            ('lead', HOST['vertex'], 'us-east1-aiplatform.googleapis.com'),
            ('coder', HOST['bedrock'], 'bedrock-runtime.s3-us-west-2.amazonaws.com'),
            ('coder', HOST['bedrock'], 'bedrock-runtime.us-east-2.amazonaws.com'),
            ('models', 'team-west', 'org/../../test'),
            ('models', 'team-west', ''),
            ('models', HOST['bedrock'], HOST['bedrock']+' other'),
            ('models', HOST['vertex'], 'us-east1-aiplatform.googleapis.com')]:
            with self.subTest(name=name, value=after):
                path = self.p/name
                original = path.read_text()
                path.write_text(original.replace(before, after))
                self.call('setup', False)
                path.write_text(original)
        self.call('setup')
        pins = self.p/'models'
        pins.write_text(pins.read_text().replace('team-west','team-east'))
        self.call('step', False)
        self.assertFalse((self.tmp/'trace').exists())

    def test_resource_scope(self):
        self.env = {'PATH':'/usr/bin:/bin', 'GOSHCODER_LEAD_VERTEX_HEADERS':'/case/vertex'}
        self.call('setup')
        self.assertIn('GOSHCODER_LEAD_VERTEX_US_CENTRAL1_TEAM_WEST_HEADERS', self.call('step'))
        self.assertFalse((self.tmp/'trace').exists())

    def test_provider_cap(self):
        finance = self.p/'finance'
        finance.write_text(finance.read_text().replace('googleapis.com 200', 'googleapis.com 99'))
        self.call('setup')
        self.call('step', False)
        self.assertFalse((self.tmp/'trace').exists())


def rejected(service, mode):
    def check(self):
        self.configure(service)
        (self.tmp/'mode').write_text(mode)
        self.call('setup')
        result = self.call('step')
        self.assertIn('blocked', result)
        self.assertEqual((self.tmp/'trace').read_text().splitlines(), [service+' plan'])
        self.assertIn('Reserved 100 / 250 micro-USD', self.call('usage'))
        if mode == 'swap':
            count = 12 if service == 'vertex' else 15
            self.assertIn(f'Known tokens {count}', self.call('usage'))
        if mode == 'unknown':
            self.assertIn('Missing reports 1', self.call('usage'))
        self.unchanged()
        self.private()
    return check


for service in HOST:
    modes = ['swap','usage','partial','excess','tool','multiple','blocked',
             'unknown','role','error','truncated','302','401','429']
    modes += ['absent','thought'] if service == 'vertex' else ['cache']
    for mode in modes:
        setattr(Regional, f'test_reject_{service}_{mode}', rejected(service, mode))

if __name__ == '__main__':
    unittest.main()
