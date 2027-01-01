"""Run the real controller offline with curl replaced only inside a network namespace."""
import subprocess
import sys
import unittest

import integration

ORIGIN = 'https://team-west.openai.azure.com'
PIN = 'lead @azure model-test team-west.openai.azure.com release-42'
VARIABLE = 'GOSHCODER_LEAD_AZURE_TEAM_WEST_HEADERS'
TERMS = '''mission 200
lead 100 200
coder 0 0
@azure 200
provider.team-west.openai.azure.com 200
model.model-test 200
tokens 50 150
rate.lead 1000 2000
'''

CURL = r'''#!/usr/bin/python3
from pathlib import Path
import json, os, sys
args = sys.argv[1:]
assert args[0] == "-q" and args[-1] == "https://team-west.openai.azure.com/openai/v1/responses"
assert "--location" not in args and "-L" not in args and "--insecure" not in args
assert args[args.index("--proto")+1] == "=https" and args[args.index("--noproxy")+1] == "*"
assert args[args.index("@/case/key")-1] == "-H"
assert "private-sentinel" not in repr(args) + repr(os.environ)
arg = args[args.index("--data-binary")+1]
assert arg.startswith("@mission/request-")
body = json.loads(Path(arg[1:]).read_text())
assert body["model"] == "release-42" and body["store"] is False
assert body["max_output_tokens"] == 512 and body["input"]
mode = Path("/case/mode").read_text()
answer = "scope, test, risks" if body["instructions"].startswith("Plan") else "APPROVE"
if mode == "coder": answer = "42"
with open("/case/trace", "a") as f:
    print(answer, file=f)
message = dict(type="message", role="assistant", status="completed",
               content=[dict(type="output_text", text=answer)])
reply = dict(model="model-test", status="completed", output=[message],
             error=None, incomplete_details=None,
             usage=dict(input_tokens=7, output_tokens=3, total_tokens=10))
if mode == "swapped": reply["model"] = "release-42"
if mode == "partial": message["status"] = "incomplete"
if mode == "error": reply["error"] = dict(message="private-sentinel")
if mode == "oversize":
    reply["usage"].update(output_tokens=513, total_tokens=520)
if mode == "usage": reply["usage"]["total_tokens"] = 11
if mode == "missing": del reply["usage"]
if mode.isdigit():
    sys.stdout.write("private-sentinel\n" + mode)
else:
    sys.stdout.write(json.dumps(reply) + "\n200")
'''


@unittest.skipUnless(sys.platform == 'linux', 'requires Linux network isolation')
class Azure(unittest.TestCase):
    git = integration.Mission.git
    unchanged = integration.Mission.unchanged

    def setUp(self):
        integration.Mission.setUp(self)
        self.p = self.root/'policy'
        self.tmp = self.root.parent
        (self.p/'advisor').unlink()
        (self.p/'lead').write_text('@azure model-test '+ORIGIN)
        (self.p/'models').write_text(PIN)
        (self.p/'tokens').write_text('262144 512')
        (self.p/'finance').write_text(TERMS)
        (self.tmp/'key').write_text('api-key: private-sentinel')
        (self.tmp/'key').chmod(0o600)
        (self.tmp/'mode').write_text('ok')
        (self.tmp/'fake').write_text(CURL)
        (self.tmp/'fake').chmod(0o700)
        self.variable = VARIABLE

    def call(self, action, ok=True):
        command = ['/usr/bin/bwrap', '--unshare-all', '--die-with-parent', '--ro-bind',
                   '/usr', '/usr', '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/lib',
                   '/lib', '--symlink', 'usr/lib64', '/lib64', '--proc', '/proc', '--dev',
                   '/dev', '--tmpfs', '/tmp', '--bind', self.tmp, '/case', '--ro-bind',
                   integration.APP, '/goshcoder', '--ro-bind', self.tmp/'fake', '/usr/bin/curl',
                   '--chdir', '/case/work', '--', '/goshcoder', action]
        r = subprocess.run(command, text=True, capture_output=True, timeout=15,
                           env={'PATH':'/usr/bin:/bin', self.variable:'/case/key'})
        self.assertNotIn('private-sentinel', r.stdout + r.stderr)
        self.assertGreaterEqual(r.returncode, 0)
        self.assertEqual(r.returncode == 0, ok, (action, r.stdout, r.stderr))
        return r.stdout

    def test_plan_and_shared_review(self):
        for action in ['setup', 'step', 'authorize', 'run']:
            self.call(action)
        self.assertEqual((self.tmp/'trace').read_text().splitlines(), ['scope, test, risks', 'APPROVE'])
        report = self.call('usage')
        self.assertIn('Known tokens 20', report)
        self.assertIn('@azure', report)
        self.assertIn('Reserved 200 / 200 micro-USD', report)
        self.assertIn('Estimated 26 micro-USD for 2/3 events', report)
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        self.no_secrets()

    def test_paid_coder(self):
        self.variable = VARIABLE.replace('LEAD', 'CODER')
        (self.tmp/'mode').write_text('coder')
        (self.p/'coder').write_text('@azure model-test '+ORIGIN)
        (self.p/'lead').write_text('echo APPROVE')
        (self.p/'models').write_text(PIN.replace('lead', 'coder'))
        (self.p/'finance').write_text(TERMS.replace('lead 100 200', 'coder 100 200')
                                    .replace('coder 0 0', 'lead 0 0').replace('rate.lead', 'rate.coder'))
        for action in ['setup', 'step', 'authorize', 'run']:
            self.call(action)
        self.assertEqual((self.tmp/'trace').read_text().splitlines(), ['42'])
        self.assertIn('Reserved 100 / 200 micro-USD', self.call('usage'))
        self.assertEqual(self.git('show', 'main:solution.txt'), '42')
        self.no_secrets()

    def no_secrets(self):
        for path in self.m.rglob('*'):
            if path.is_file():
                self.assertNotIn(b'private-sentinel', path.read_bytes(), path)

    def test_invalid_pins(self):
        for pin in [PIN.rsplit(' ', 1)[0], PIN+' extra', PIN+'\n'+PIN,
                    PIN.replace('team-west', 'other'), PIN.replace('release-42', '../bad')]:
            (self.p/'models').write_text(pin)
            self.call('setup', False)
        (self.p/'models').write_text(PIN)
        for bad in [ORIGIN+'/', ORIGIN+':443', ORIGIN+'@other.com', ORIGIN+'.other.com',
                    ORIGIN.replace('https:', 'http:'), ORIGIN.replace('team-west', 'other')]:
            (self.p/'lead').write_text('@azure model-test '+bad)
            self.call('setup', False)
        (self.p/'lead').write_text('@azure model-test '+ORIGIN)
        self.call('setup')
        (self.p/'models').write_text(PIN.replace('release-42', 'release-43'))
        self.call('step', False)
        self.assertFalse((self.tmp/'trace').exists())
        self.unchanged()

    def test_bound_key(self):
        self.variable = 'GOSHCODER_LEAD_AZURE_HEADERS'
        self.call('setup')
        self.assertIn(VARIABLE, self.call('step'))
        self.assertFalse((self.tmp/'trace').exists())
        self.unchanged()

    def test_reject_deployment_reuse(self):
        (self.p/'coder').write_text('@azure other-model '+ORIGIN)
        (self.p/'models').write_text(PIN+'\ncoder @azure other-model team-west.openai.azure.com RELEASE-42')
        (self.p/'finance').write_text(TERMS.replace('coder 0 0', 'coder 1 1'))
        self.call('setup', False)
        self.assertFalse((self.tmp/'trace').exists())

    def test_reject_public_header_file(self):
        (self.tmp/'key').chmod(0o644)
        self.call('setup')
        self.assertIn(VARIABLE, self.call('step'))
        self.assertFalse((self.tmp/'trace').exists())
        self.no_secrets()

    def test_require_limits(self):
        for name in ('tokens', 'finance', 'models'):
            path = self.p/name
            original = path.read_bytes()
            path.unlink()
            self.call('setup', False)
            path.write_bytes(original)
        (self.p/'finance').write_text('mission 100\nlead 0 0\ncoder 0 0')
        self.call('setup', False)
        self.assertFalse((self.tmp/'trace').exists())

    def test_request_ceiling(self):
        (self.p/'tokens').write_text('1 512')
        self.call('setup')
        self.assertIn('blocked', self.call('step'))
        self.assertFalse((self.tmp/'trace').exists())

    def test_budget(self):
        (self.p/'finance').write_text(TERMS.replace('com 200', 'com 99'))
        self.call('setup')
        self.call('step', False)
        self.assertFalse((self.tmp/'trace').exists())
        self.unchanged()


def rejected(mode):
    def check(self):
        (self.tmp/'mode').write_text(mode)
        self.call('setup')
        self.assertIn('blocked', self.call('step'))
        self.assertEqual(len((self.tmp/'trace').read_text().splitlines()), 1)
        self.no_secrets()
        self.unchanged()
        if mode == 'swapped':
            self.assertIn('Known tokens 10', self.call('usage'))
    return check


for reason in ('swapped', 'partial', 'error', 'usage', 'oversize', 'missing', '302', '401', '429'):
    setattr(Azure, 'test_reject_'+reason, rejected(reason))

if __name__ == '__main__':
    unittest.main()
