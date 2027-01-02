"""Interactive terminal checks against the real native binary."""
import fcntl
import hashlib
import http.server
import json
import threading
import os
import pty
import select
import signal
import sys
import shutil
import struct
import subprocess as sp
import termios
import time
import unittest
from pathlib import Path
from guide_cases import GuideCases

APP = Path('goshcoder').resolve()


class Terminal(GuideCases, unittest.TestCase):
    def setUp(self):
        self.root=Path(sp.check_output(['sh','tests/fixture.sh'],text=True).strip())
        self.addCleanup(shutil.rmtree,self.root.parent)
        self.policy=self.root/'policy'
        self.master,self.slave=pty.openpty()
        self.addCleanup(os.close,self.slave)
        self.addCleanup(os.close,self.master)
        self.resize(32,126)

    def resize(self,rows,columns):
        fcntl.ioctl(self.slave,termios.TIOCSWINSZ,struct.pack('HHHH',rows,columns,0,0))

    def cli(self,cmd):
        return sp.check_output([APP,cmd],cwd=self.root,timeout=8)

    def start(self,cmd='tui',env=None):
        self.proc=sp.Popen([APP,cmd],cwd=self.root,stdin=self.slave,stdout=self.slave,stderr=self.slave,env=env)
        self.addCleanup(self.stop)

    def stop(self):
        if self.proc.poll() is None:
            self.proc.kill()
        self.proc.wait(timeout=3)

    def see(self,token,keys=b'',chunk=65536):
        if keys:
            os.write(self.master,keys)
        data=b''
        end=time.monotonic()+4
        while time.monotonic()<end:
            if select.select([self.master],[],[],.1)[0]:
                data+=os.read(self.master,chunk)
                if token in data:
                    return data
            # A child can exit before its final PTY bytes have drained.
            elif self.proc.poll() is not None:
                break
        self.fail((token,data[-350:]))

    def quit(self):
        self.see(b'\x1b[?1049l',b'q')
        self.assertEqual(self.proc.wait(timeout=4),0)

    def test_single_key_mode_and_restore(self):
        self.cli('setup')
        self.cli('step')
        original = termios.tcgetattr(self.slave)
        flags = termios.ECHO | termios.ICANON | termios.ISIG
        self.assertEqual(original[3] & flags, flags)
        for cmd, initial, key, destination in (
            ('tui', b'OVERVIEW', b'2', b'PLAN'),
            ('wizard', b'Step 1/9', b'9', b'REVIEW AND SAVE'),
        ):
            with self.subTest(cmd=cmd):
                self.start(cmd)
                self.see(initial)
                self.assertEqual(termios.tcgetattr(self.slave)[3] & flags, 0)
                self.see(destination, key)
                self.quit()
                self.assertEqual(termios.tcgetattr(self.slave), original)

    def test_signal_restores_terminal(self):
        original = termios.tcgetattr(self.slave)
        for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGINT):
            with self.subTest(sig=sig):
                self.start('wizard')
                self.see(b'Step 1/9')
                self.assertNotEqual(termios.tcgetattr(self.slave), original)
                self.proc.send_signal(sig)
                restored = self.see(b'\x1b[?1049l')
                self.assertIn(b'\x1b[?2004l', restored)
                self.assertIn(b'\x1b[?25h', restored)
                self.assertEqual(self.proc.wait(timeout=3), 128 + sig)
                self.assertEqual(termios.tcgetattr(self.slave), original)

    def test_interrupt_pauses_running_mission(self):
        original = termios.tcgetattr(self.slave)
        (self.policy/'coder').write_text('sleep 2; echo 42')
        for cmd in ('setup', 'step', 'authorize'):
            self.cli(cmd)
        self.start()
        self.see(b'q quit')
        self.see(b'Ctrl+Y confirm', b'/run\r')
        self.see(b'  coding   |', b'\x19')
        self.proc.terminate()
        self.see(b'\x1b[?1049l')
        self.assertEqual(self.proc.wait(timeout=3), 128 + signal.SIGTERM)
        self.assertEqual(termios.tcgetattr(self.slave), original)
        self.assertIn(b'Paused', self.cli('status'))
        self.cli('resume')
        self.assertIn(b'merged', self.cli('status'))

    def test_compact_action_guidance(self):
        self.resize(12,42)
        self.cli('setup')
        self.cli('step')
        original = self.cli('status')
        self.start()
        self.see(b'q quit')
        self.see(b'Mission exists. See /overview.',b'/start\r')
        frame = self.see(b'Esc cancel',b'/authorize\r')
        self.assertIn(b'Ctrl+Y confirm',frame)
        self.assertEqual(frame.count(b'Esc'),1)
        self.see(b'q quit',b'\x1b')
        self.quit()
        self.assertEqual(self.cli('status'), original)

    def test_narrow_summary(self):
        self.resize(16,72)
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Step 9/9',b'9')
        self.see(b'Existing settings',b'j'*20)
        self.quit()

    def test_short_help(self):
        self.resize(12,42)
        self.start()
        self.see(b'GET STARTED')
        self.assertIn(b'3 Diff',self.see(b'Esc return',b'?'))
        self.see(b'return',b'j'*40)
        self.see(b'GET STARTED',b'\x1b')
        self.quit()

    def test_back_from_bottom(self):
        self.resize(12,42)
        self.start()
        self.see(b'q quit')
        bottom=self.see(b'q quit',b'j'*40)
        self.assertIn(b'WORKSPACE',bottom)
        self.assertNotIn(b'Journal unavailable',self.see(b'q quit',b'k'))
        self.quit()

    def test_short_wizard(self):
        self.resize(12,42)
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'unmetered',b'j'*40)
        self.see(b'Esc back',b'\r')
        self.see(b'Step 1/9',b'\x1b')
        self.see(b'No authorization',b'9\r')
        self.see(b'Step 9/9',b'\x1b')
        self.quit()

    def test_short_wizard_paging(self):
        self.resize(12, 42)
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'backup.', b'9\x1b[F')
        self.see(b'Team', b'\x1b[H')
        self.see(b'@vertex-local', b'1\r\x1b[6~')
        self.see(b'> Ollama', b'\x1b[5~')
        self.see(b'@anthropic-local', b'jjj')
        self.see(b'@azure-local', b'\x1b[F')
        self.see(b'Step 1/9', b'\x1b')
        self.quit()

    def test_short_sidebar(self):
        self.cli('setup')
        self.resize(24,103)
        self.start()
        frame=self.see(b'q quit')
        self.assertIn(b'ENGINEERING TEAM',frame)
        self.assertIn(b'of 6 reserved',frame)
        self.quit()

    def test_reject_lossy_edit(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'ASCII',b'7\r'+ 'café'.encode()+b'\r')
        self.see(b'Draft updated',b'\x1542\r')
        self.quit()

    def test_oversized_edit(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'ASCII',b'7\r'+b'a'*513+b'\r')
        self.see(b'Draft updated',b'\x1542\r')
        self.quit()

    def test_scope_scroll(self):
        self.resize(12,42)
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'> Objective',b'4j')
        self.see(b'Authorize the plan',b'j'*20)
        self.see(b'> File',b'\x1b[A')
        self.quit()

    def test_menu_merge(self):
        for cmd in ['setup','step','authorize','step','step','step','step']:
            self.cli(cmd)
        self.assertIn(b'checkpoint',self.cli('status'))
        self.start()
        self.see(b'q quit')
        self.see(b'Ctrl+Y confirm',b'/merge\r')
        self.see(b'q quit',b'\x1b')
        self.assertIn(b'checkpoint',self.cli('status'))
        self.command('merge')
        self.assertIn(b'merged',self.cli('status'))
        self.assertEqual(sp.check_output(['git','show','main:solution.txt'],cwd=self.root),b'42\n')
        self.quit()

    def test_menu(self):
        self.cli('setup')
        self.start()
        self.see(b'ENGINEERING TEAM')
        self.see(b'COMMANDS',b'/')
        self.see(b'USAGE',b'usage\r')
        self.see(b'TEAM SETUP',b'/setup\r')
        self.see(b'Read only',b'9')
        self.see(b'USAGE',b'\x1b')
        self.quit()

    def test_slash_exit_restores_terminal_and_keeps_mission(self):
        self.cli('setup')
        before = self.cli('status')
        original = termios.tcgetattr(self.slave)
        for cmd, key, rows, cols in [('tui', b'/quit', 32, 126),
                                      ('tui', b'/exit', 12, 42),
                                      ('wizard', b'/exit', 32, 126)]:
            with self.subTest(cmd=cmd, key=key):
                self.resize(rows, cols)
                self.start(cmd)
                self.see(b'Step 1/9' if cmd == 'wizard' else b'q quit')
                self.see(b'> ' + key, key)
                self.assertIsNone(self.proc.poll())
                self.see(b'\x1b[?1049l', b'\r')
                self.assertEqual(self.proc.wait(timeout=3), 0)
                self.assertEqual(termios.tcgetattr(self.slave), original)
                self.assertEqual(self.cli('status'), before)

    def test_slash_exit_can_be_cancelled_and_does_not_consume_text(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Step 7/9', b'7')
        self.see(b'> /quit', b'/quit')
        self.see(b'Step 7/9', b'\x1b')
        self.see(b'/exit', b'\r\x15/exit')
        self.see(b'Draft updated', b'\r')
        self.see(b'q quit', b'\x1b')
        self.see(b'No match', b'/quitter\r')
        self.see(b'q quit', b'\x1b')
        self.see(b'/quit', b'?')
        self.see(b'\x1b[?1049l', b'/EXIT\r')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        self.assertFalse((self.root/'mission').exists())

    def test_cancel(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Step 2/9',b'\x1b[C')
        self.see(b'Step 1/9',b'\x1b[D')
        self.see(b'MODEL PROVIDER',b'\r')
        self.see(b'TEAM SETUP',b'\x1b')
        self.quit()
        self.assertEqual((self.policy/'requests').read_text(),'6\n')
        self.assertFalse((self.root/'mission').exists())
    def test_edit_and_confirm(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Request cap',b'5\r')
        self.see(b'Draft updated',b'\x158\r')
        self.see(b'Ctrl+S',b'9\r')
        self.assertEqual((self.policy/'requests').read_text(),'6\n')
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=3),0)
        self.assertEqual((self.policy/'requests').read_text(),'8')
        self.assertFalse((self.root/'mission').exists())
        backups=list(self.root.glob('gosh-draft-*.previous'))
        self.assertEqual(len(backups),1)
        self.assertEqual((backups[0]/'requests').read_text(),'6\n')
        for cmd in ['setup','step','authorize','run']:self.cli(cmd)
        self.assertIn(b'merged',self.cli('status'))

    def test_new_team(self):
        self.policy.rename(self.root/'original-policy')
        self.start('wizard')
        self.see(b'Step 1/9')
        for k,model in [(b'2',b'quick'),(b'3',b'critic'),(b'1',b'planner')]:
            self.see(b'MODEL PROVIDER',k+b'\r')
            self.see(b'MODEL PORT',b'\r')
            self.see(b'Draft updated',model+b' 11434\r')
        self.see(b'Draft updated',b'4\rsolution.txt\r')
        self.see(b'Draft updated',b'\x1b[B\rReturn exactly 42\r')
        self.see(b'Draft updated',b'7\r42\r')
        self.see(b'Ctrl+S',b'9\r')
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=3),0)
        self.assertIn('coder @ollama quick',(self.policy/'models').read_text())
        self.assertEqual((self.policy/'objective').read_text(),'Return exactly 42')
        self.assertFalse((self.root/'mission').exists())
        self.cli('setup')

    def test_two_models(self):
        self.policy.rename(self.root/'fixture-policy')
        self.start('wizard')
        self.see(b'Engineering Lead')
        for k,model in [(b'1',b'planner'),(b'2',b'quick')]:
            self.see(b'MODEL PROVIDER',k+b'\r')
            self.see(b'MODEL PORT',b'\r')
            self.see(b'Draft updated',model+b' 11434\r')
        self.see(b'Use Engineering Lead',b'3')
        self.see(b'Draft updated',b'4\rsolution.txt\r')
        self.see(b'Draft updated',b'\x1b[B\rFix the answer\r')
        self.see(b'Draft updated',b'7\r42\r')
        self.see(b'Ctrl+S',b'9\r')
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=3),0)
        for name in ('advisor','arbitrator'):
            self.assertFalse((self.policy/name).exists())
        self.assertEqual((self.policy/'models').read_text().splitlines(),
                         ['lead @ollama planner','coder @ollama quick'])
        self.cli('setup')
        self.assertIn(b'Advisor  Engineering Lead',self.cli('config'))

    def project_wizard(self):
        self.root = self.root.parent/'src'
        self.destination = self.root.parent/'project.git'
        self.policy = self.destination/'policy'
        self.start('wizard')
        self.see(b'PROJECT DRAFT')
        for k, model in [(b'1', b'planner'), (b'2', b'quick')]:
            self.see(b'MODEL PROVIDER', k+b'\r')
            self.see(b'MODEL PORT', b'\r')
            self.see(b'Draft updated', model+b' 11434\r')
        self.see(b'Invalid value', b'4\r../escape\r')
        self.see(b'Invalid value', b'\x15x.txt -x.txt\r')
        self.see(b'Draft updated', b'\x15new.txt solution.txt -other.txt\r')
        self.see(b'Draft updated', b'j\r@literal objective\r')
        self.see(b'Invalid value', b'6\r'+os.fsencode(self.root/'inside')+b'\r')
        self.see(b'Draft updated', b'\x15'+os.fsencode(self.destination)+b'\r')
        self.see(b'Draft updated', b'7\rtest -s new.txt && grep -q 42 solution.txt\r')
        self.see(b'Ctrl+S', b'9\r')
        self.assertFalse(self.destination.exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_create_project_from_checkout(self):
        source = self.root.parent/'src'
        (source/'policy').mkdir()
        (source/'policy/lead').write_text('echo unexpected')
        (source/'solution.txt').write_text('local draft')
        self.project_wizard()
        self.see(b'Policy saved.', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        self.assertEqual((self.policy/'files').read_text(), 'new.txt\nsolution.txt\n-other.txt\n')
        self.assertEqual((self.policy/'objective').read_text(), '@literal objective')
        self.assertEqual((self.policy/'verify').read_text(), 'test -s new.txt && grep -q 42 solution.txt')
        self.assertEqual((self.policy/'lead').read_text(), '@ollama planner 11434')
        self.assertEqual((source/'policy/lead').read_text(), 'echo unexpected')
        self.assertEqual((source/'solution.txt').read_text(), 'local draft')
        self.assertFalse((source/'inside').exists())
        self.assertFalse((self.destination/'mission').exists())
        self.root = self.destination
        self.cli('setup')
        self.assertIn(b'Advisor  Engineering Lead', self.cli('config'))
        self.assertEqual(sp.check_output(['git','show','main:solution.txt'],cwd=self.root), b'0\n')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_refuse_moved_checkout(self):
        self.project_wizard()
        sp.check_call(['git','-c','maintenance.auto=false','-c','user.name=Test',
                       '-c','user.email=test@example.invalid','commit','--allow-empty',
                       '-qm','new base'], cwd=self.root)
        self.see(b'Checkout changed', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 1)
        self.assertFalse(self.destination.exists())

    def project_routes(self):
        self.root = self.root.parent/'src'
        self.destination = self.root.parent/'project.git'
        self.policy = self.destination/'policy'
        self.start('wizard')
        self.see(b'PROJECT DRAFT')

    def prepare_routes(self):
        self.see(b'Draft updated', b'4\rsolution.txt\r')
        self.see(b'Draft updated', b'j\rFix solution\r')
        self.see(b'Draft updated', b'6\r'+os.fsencode(self.destination)+b'\r')
        self.see(b'Draft updated', b'7\rgrep -qx 42 solution.txt\r')

    def save_routes(self, prepare=True, gemini_runtime=None):
        if prepare:
            self.prepare_routes()
        self.see(b'Ctrl+S', b'9\r')
        self.see(b'Policy saved.', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        self.assertFalse((self.destination/'mission').exists())
        self.root = self.destination
        if gemini_runtime is not None:
            # A staged wizard policy may require a separate Node pin. This
            # setup test must never launch a client or rely on host Node.
            if not Path('/usr/bin/node').exists():
                result = sp.run([APP, 'setup'], cwd=self.root, capture_output=True, timeout=8)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(b'policy/gemini-node', result.stdout)
                self.assertFalse((self.root/'mission'/'events'/'1').exists())
            (self.policy/'gemini-node').write_bytes(gemini_runtime)
        self.cli('setup')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_direct_provider_budget(self):
        self.project_routes()
        self.see(b'OpenAI Responses', b'1\rh')
        self.see(b'@responses / MODEL', b'\r')
        self.see(b'Invalid value', b'planner https://unexpected.invalid\r')
        self.see(b'Draft updated', b'\x15planner\r')
        self.see(b'Draft updated', b'2\r\rplanner 18151\r')
        self.see(b'Draft updated', b'2\r\r\x15worker 18151\r')
        self.see(b'MISSION LEAD CODER', b'5\x02')
        self.see(b'Invalid value', b'500 0 0\r')
        self.see(b'Invalid value', b'\x15500 50/30 0\r')
        self.see(b'Draft updated', b'\x15500 50/300 0\r')
        self.see(b'BYTES OUTPUT', b'\x0c')
        self.see(b'Invalid value', b'\x151048577 512\r')
        self.see(b'Draft updated', b'\x15262144 512\r')
        self.save_routes()
        self.assertEqual((self.policy/'lead').read_text(), '@responses planner https://api.openai.com')
        self.assertEqual((self.policy/'models').read_text().splitlines(),
                         ['lead @responses planner api.openai.com', 'coder @ollama worker'])
        self.assertEqual((self.policy/'finance').read_text().splitlines(),
                         ['mission 500', 'lead 50 300', 'coder 0 500'])
        self.assertEqual((self.policy/'tokens').read_text(), '262144 512')
        self.assertFalse((self.policy/'advisor').exists())
        self.assertFalse((self.policy/'arbitrator').exists())
        self.assertEqual(json.loads(self.cli_json('status'))['requests'], 0)
        self.start()
        overview = self.see(b'q quit')
        self.assertIn(b'HTTPS', overview)
        self.assertNotIn(b'LOCAL ONLY', overview)
        self.quit()

    def cli_json(self, action):
        return sp.check_output([APP, action, '--json'], cwd=self.root, timeout=8)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_multicloud_wizard(self):
        self.project_routes()
        self.see(b'MODEL RESOURCE DEPLOYMENT', b'1\rhjjjjjj\r')
        self.see(b'Invalid value', b'planner resource.azure.com prod\r')
        self.see(b'Draft updated', b'\x15planner resource prod\r')
        self.see(b'MODEL REGION PROJECT', b'2\rhjjjjjjj\r')
        self.see(b'Invalid value', b'worker global my-project\r')
        self.see(b'Draft updated', b'\x15worker us-central1 my-project\r')
        self.see(b'Draft updated', b'3\rhjjjjjjjj\rvendor.reviewer:0 us-west-2\r')
        self.see(b'Draft updated', b'8\rhjjjjj\rvendor/arb provider\r')
        self.see(b'MISSION LEAD CODER REVIEW JUDGE', b'5\x02')
        self.see(b'Invalid value', b'800 200 25 90 0\r')
        self.see(b'Draft updated', b'\x15800 200 25 90 100/250\r')
        self.save_routes()
        self.assertEqual((self.policy/'models').read_text().splitlines(), [
            'lead @azure planner resource.openai.azure.com prod',
            'coder @vertex worker us-central1-aiplatform.googleapis.com my-project',
            'advisor @bedrock vendor.reviewer:0 bedrock-runtime.us-west-2.amazonaws.com',
            'arbitrator @openrouter vendor/arb provider'])
        team = json.loads(self.cli_json('team'))
        self.assertEqual(team['capMicrousd'], 800)
        roles = team['roles']
        self.assertEqual(roles['lead']['route']['deployment'], 'prod')
        self.assertEqual(roles['coder']['route']['project'], 'my-project')
        self.assertEqual(roles['advisor']['headerVariable'],
                         'GOSHCODER_ADVISOR_BEDROCK_US_WEST_2_HEADERS')
        self.assertEqual(roles['arbitrator']['route']['provider'], 'provider')
        self.assertEqual(roles['arbitrator']['capMicrousd'], 250)
        self.assertEqual(json.loads(self.cli_json('models')), team)
        self.assertEqual(json.loads(self.cli_json('providers')), team)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_reprice_after_role_edit(self):
        self.project_routes()
        self.see(b'Draft updated', b'1\rhjj\rbrain\r')
        self.see(b'Draft updated', b'2\rhjjj\rworker\r')
        self.prepare_routes()
        self.see(b'Ctrl+B to set spending', b'9\r')
        self.see(b'Draft updated', b'5\x02400 30 10\r')
        self.see(b'Draft updated', b'2\rj\rworker\r')
        self.see(b'Ctrl+B to confirm new team', b'9\r')
        self.assertFalse(self.destination.exists())
        self.see(b'Draft updated', b'5\x02\x15400 30 20\r')
        self.save_routes(False)
        self.assertEqual((self.policy/'coder').read_text(), '@mistral worker https://api.mistral.ai')
        roles = json.loads(self.cli_json('team'))['roles']
        self.assertEqual(roles['coder']['perCallMicrousd'], 20)
        self.assertEqual(roles['advisor']['connection'], 'lead')
        self.assertEqual(roles['arbitrator']['allocation'], 'lead')
        self.assertEqual(roles['advisor']['headerVariable'], 'GOSHCODER_LEAD_ANTHROPIC_HEADERS')
        (self.policy/'coder').write_text('@mistral other https://api.mistral.ai')
        result = sp.run([APP, 'team', '--json'], cwd=self.root, capture_output=True, timeout=6)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, b'')

    def client_pin(self, relative):
        path = self.root.parent / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(f'#!/bin/sh\ntouch "{self.root.parent}/launched"\nexit 1\n')
        path.chmod(0o700)
        return os.fsencode(path)+b' '+hashlib.sha256(path.read_bytes()).hexdigest().encode()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_model_enter_reviews_detected_codex_before_applying(self):
        self.root = self.root.parent/'src'
        self.destination = self.root.parent/'project.git'
        self.policy = self.destination/'policy'
        codex = self.client_pin('client/codex')
        path, digest = codex.split()
        self.start('wizard', env=dict(os.environ, PATH=str(self.root.parent/'client')))
        self.see(b'PROJECT DRAFT')
        self.see(b'@codex  found', b'1\ri')
        self.see(b'Ctrl+F find client', b'\r')
        review = self.see(b'Enter to apply', b'gpt-6-luna\r')
        self.assertIn(path, review)
        self.assertIn(digest, review)
        self.assertNotIn(b'Draft updated', review)
        self.assertFalse(self.destination.exists())
        self.see(b'Choose a model', b'\x1b')
        self.see(b'Enter to apply', b'\ri\rgpt-6-luna\r')
        self.see(b'Draft updated', b'\r')
        self.see(b'Draft updated', b'2\rj\rworker 18155\r')
        self.save_routes()
        self.assertEqual((self.policy/'codex').read_bytes(), codex)
        self.assertEqual((self.policy/'lead').read_text(), '@codex gpt-6-luna')
        self.assertFalse((self.root.parent/'launched').exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_client_lookup_missing_or_partially_entered(self):
        self.root = self.root.parent/'src'
        home = self.root.parent
        self.start('wizard', env=dict(os.environ, HOME=str(home), PATH=str(home/'bin')))
        self.see(b'PROJECT DRAFT')
        self.see(b'Client not found', b'1\ri')
        self.see(b'No usable codex found', b'\rgpt-6-luna\r')
        self.client_pin('bin/codex')
        # A partial manual path must never be replaced by a lookup.
        manual = self.client_pin('explicit/codex')
        self.see(b'Invalid value', b' '+manual.split()[0]+b'\r')
        self.see(b'Draft updated', b' '+manual.split()[1]+b'\r')
        self.see(b'Enter to apply', b'\r\r\x15gpt-6-luna\r')
        previous = self.see(b'Esc back', b'\x1b')
        self.assertIn(manual.split()[0], previous)
        self.quit()
        self.assertFalse((home/'launched').exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_small_terminal_can_page_through_detected_client(self):
        self.resize(12, 42)
        self.root = self.root.parent/'src'
        folder = 'client/'+'a'*115
        self.client_pin(folder+'/codex')
        self.start('wizard', env=dict(os.environ, PATH=str(self.root.parent/folder)))
        self.see(b'PROJECT DRAFT')
        self.see(b'Enter to apply', b'1\ri\rgpt-6-luna\r')
        self.see(b'SHA-256', b'\x1b[6~')
        self.see(b'Executable', b'\x1b[5~')
        self.see(b'Draft updated', b'\r')
        self.quit()
        self.assertFalse((self.root.parent/'launched').exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_find_installed_clients_in_wizard(self):
        self.root = self.root.parent/'src'
        self.destination = self.root.parent/'project.git'
        self.policy = self.destination/'policy'
        codex = self.client_pin('client/codex')
        opencode = self.client_pin('client/opencode')
        home = self.root.parent/'.local/share/opencode'
        home.mkdir(parents=True)
        self.start('wizard', env=dict(os.environ, PATH=str(self.root.parent/'client')))
        self.see(b'PROJECT DRAFT')
        self.see(b'@codex  found', b'1\ri')
        self.see(b'Ctrl+F find client', b'\r')
        self.see(b'Enter only the model', b'\x06')
        self.see(b'Enter to apply', b'gpt-6-luna\x06')
        self.see(b'Draft updated', b'\r')
        self.see(b'Profile ending in /.local/share/opencode',
                 b'2\ri'+b'j'*6+b'\ropenrouter/amazon/ergo-1.0\r')
        self.see(b'Add the connection details', b'\r')
        self.see(b'Invalid value', b'18155\r')
        self.see(b'Profile ending in /.local/share/opencode', b'\x15openrouter/amazon/ergo-1.0\x06')
        self.see(b'Draft updated', os.fsencode(home)+b'\r')
        self.save_routes()
        self.assertFalse((self.root.parent/'launched').exists())
        self.assertEqual((self.policy/'codex').read_bytes(), codex)
        self.assertEqual((self.policy/'opencode').read_bytes(), opencode)
        self.assertEqual((self.policy/'opencode-home').read_text(), str(home))
        self.assertFalse((self.policy/'opencode-local').exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_installed_routes(self):
        self.project_routes()
        claude = self.client_pin('client/claude')
        codex = self.client_pin('client/codex')
        gemini = self.client_pin('package/bundle/gemini.js')
        copilot = self.client_pin('client/copilot')
        home = self.root.parent/'.gemini'
        home.mkdir()
        self.see(b'Invalid value', b'1\rij\rbrain /no/client invalid\r')
        self.see(b'Draft updated', b'\x15brain '+claude+b'\r')
        self.see(b'Draft updated', b'2\ri\rworker '+codex+b'\r')
        self.see(b'Strict JSON requested', b'\x07')
        self.see(b'Add the connection details', b'3\rijj\rreview '+gemini+b'\r')
        self.see(b'Draft updated', b' '+os.fsencode(home)+b'\r')
        self.see(b'Invalid value', b'8\rijjj\rjudge '+copilot+b' 80\r')
        self.see(b'Draft updated', b'\x15judge '+copilot+b' 18155\r')
        self.save_routes(gemini_runtime=self.client_pin('client/node'))
        self.assertFalse((self.root.parent/'launched').exists())
        for name, pin in [('claude', claude), ('codex', codex), ('gemini', gemini),
                          ('copilot', copilot)]:
            self.assertEqual((self.policy/name).read_bytes(), pin)
        self.assertEqual((self.policy/'gemini-home').read_bytes(), os.fsencode(home))
        self.assertEqual((self.policy/'copilot-local').read_text(), '18155')
        self.assertFalse((self.policy/'copilot-home').exists())
        self.assertFalse((self.policy/'models').exists())
        self.assertTrue((self.policy/'structured').exists())
        team = self.cli_json('team')
        self.assertNotIn(os.fsencode(self.root.parent), team)
        self.start()
        self.assertIn(b'CLIENT', self.see(b'q quit'))
        self.quit()
        self.assertEqual(json.loads(team)['roles']['arbitrator']['route']['endpoint'],
                         'http://127.0.0.1:18155/v1')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_headless_routes(self):
        self.project_routes()
        opencode = self.client_pin('client/opencode')
        grok = self.client_pin('client/grok')
        self.see(b'Invalid value', b'1\ri'+b'j'*6+b'\rlocal/AUTO '+opencode+b' 18156\r')
        self.see(b'Invalid value', b'\x15cloud/plan '+opencode+b' 18156\r')
        self.see(b'Draft updated', b'\x15local/plan '+opencode+b' 18156\r')
        self.see(b'Draft updated', b'2\ri'+b'j'*11+b'\rworker '+grok+b' 18157\r')
        self.see(b'Strict JSON requested', b'\x07')
        self.save_routes()
        self.assertFalse((self.root.parent/'launched').exists())
        for name, pin, port in [('opencode', opencode, '18156'), ('grok', grok, '18157')]:
            self.assertEqual((self.policy/name).read_bytes(), pin)
            self.assertEqual((self.policy/(name+'-local')).read_text(), port)
        self.assertTrue((self.policy/'structured').exists())
        roles = json.loads(self.cli_json('team'))['roles']
        self.assertEqual(roles['lead']['route']['endpoint'], 'http://127.0.0.1:18156/v1')
        self.assertEqual(roles['coder']['route']['endpoint'], 'http://127.0.0.1:18157/v1')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_opencode_identity(self):
        self.project_routes()
        pin = self.client_pin('client/opencode')
        self.see(b'Draft updated', b'1\ri'+b'j'*6+b'\rlocal/worker '+pin+b' 18156\r')
        self.see(b'Draft updated', b'2\r\rworker 18157\r')
        self.prepare_routes()
        self.see(b'Choose different Lead and Coder models', b'9\r')
        self.assertFalse(self.destination.exists())
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_rejects_stale_client_before_import(self):
        self.project_routes()
        pin = self.client_pin('client/agent')
        self.see(b'Draft updated', b'1\ri\rbrain '+pin+b'\r')
        self.see(b'Draft updated', b'2\r\rworker 18991\r')
        self.prepare_routes()
        self.see(b'Ctrl+S', b'9\r')
        (self.root.parent/'client/agent').write_text('#!/bin/false\n')
        self.see(b'Check executable path and SHA-256 for lead', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 1)
        self.assertFalse(self.destination.exists())

    def test_team_json_excludes_commands(self):
        (self.policy/'lead').write_text('echo SECRET_MARKER')
        route = self.cli_json('team')
        self.assertNotIn(b'SECRET_MARKER', route)
        draft = json.loads(route)
        self.assertIsNone(draft['mission'])
        self.assertIsNone(draft['capMicrousd'])
        self.assertIsNone(draft['roles']['lead']['route'])
        self.cli('setup')
        active = json.loads(self.cli_json('team'))
        self.assertEqual(active['mission'], json.loads(self.cli_json('status'))['mission'])
        self.assertEqual(active['roles'], draft['roles'])

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_readonly_paths_and_ranges(self):
        checkout = self.root.parent/'src'
        skill = '.agents/skills/physics/SKILL.md'
        for name, text in [('AGENTS.md', 'Follow checks.\n'),
                           (skill, 'First line\nSecond line\n')]:
            f = checkout/name
            f.parent.mkdir(parents=True, exist_ok=True)
            f.write_text(text)
        sp.check_call(['git', 'add', 'AGENTS.md', skill], cwd=checkout)
        sp.check_call(['git', '-c', 'maintenance.auto=false', '-c', 'user.name=Test',
                       '-c', 'user.email=test@example.invalid',
                       'commit', '-qm', 'Guidance'], cwd=checkout)
        (checkout/skill).write_text('Uncommitted note\n')
        (checkout/'policy').mkdir()
        (checkout/'policy/files').write_text('other.txt\n')
        self.project_routes()
        self.see(b'Draft updated', b'1\r\rplanner 18001\r')
        self.see(b'Draft updated', b'2\r\rworker 18002\r')
        self.prepare_routes()
        self.see(b'AGENTS.md_', b'4\x05')
        for bad in [b'solution.txt', b'solution.txt:1-1', b'../other.txt', b'docs/link',
                    b'other.txt:1-2', b'other.txt other.txt', b'absent.txt']:
            self.see(b'Invalid reference', b'\x15'+bad+b'\r')
        self.see(b'Draft updated', b'\x15AGENTS.md other.txt '+skill.encode()+b':2-2\r')
        self.see(b'Invalid value', b'\r\x15-other.txt\r')
        self.see(b'Ctrl+E', b'\x1b')
        self.save_routes(False)
        expected = ['AGENTS.md', 'other.txt', skill+':2-2']
        self.assertEqual((self.policy/'context').read_text().splitlines(), expected)
        self.assertEqual(json.loads(self.cli_json('discover'))['selected'], expected)
        self.assertEqual((self.policy/'files').read_text(), 'solution.txt\n')
        self.assertEqual((checkout/skill).read_text(), 'Uncommitted note\n')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_edit_and_clear_references(self):
        self.import_project()
        for value in [b'docs/Reference.txt:1-1', b'-']:
            self.start('wizard')
            self.see(b'Step 1/9')
            self.see(b'Read-only paths', b'4\x05')
            self.see(b'Draft updated', b'\x15'+value+b'\r')
            self.see(b'Ctrl+S', b'9\r')
            self.see(b'Policy saved.', b'\x13')
            self.assertEqual(self.proc.wait(timeout=3), 0)
            if value == b'-':
                self.assertFalse((self.policy/'context').exists())
            else:
                self.assertEqual((self.policy/'context').read_bytes().strip(), value)
        self.cli('setup')
        self.start('wizard')
        self.see(b'READ ONLY')
        self.see(b'Read only', b'4\x05')
        self.quit()
        self.assertFalse((self.policy/'context').exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_wizard_content_check_scope(self):
        self.project_routes()
        self.see(b'Draft updated', b'1\r\rplanner 18001\r')
        self.see(b'Draft updated', b'2\r\rworker 18002\r')
        self.prepare_routes()
        self.see(b'@json-field settings.json retries 3', b'7')
        self.see(b'Bash, @text or @json-field', b'\r')
        for bad in [b'@text solution.txt false', b'@text other.txt "outside"',
                    b'@json-field solution.txt enabled []', b'@unknown solution.txt 42']:
            self.see(b'Invalid value', b'\x15'+bad+b'\r')
        self.see(b'Draft updated', b'\x15@json-field solution.txt enabled true\r')
        self.see(b'Draft updated', b'4\r\x15other.txt\r')
        self.see(b'Step 7 / check the file', b'9\r')
        self.assertFalse(self.destination.exists())
        self.see(b'Draft updated', b'7\r\x15@text other.txt "42\\n"\r')
        self.save_routes(False)
        self.assertEqual((self.policy/'verify').read_text(), r'@text other.txt "42\n"')
        self.assertEqual(json.loads(self.cli_json('status'))['requests'], 0)

    def import_project(self):
        self.source = self.root.parent/'src'
        self.root = self.root.parent/'snapshot.git'
        self.policy = self.root/'policy'
        lead = """if grep -q 'Actual Git diff' "$1"; then echo APPROVE; else echo 'TASK Fix'; fi"""
        coder = """echo '{"solution.txt":"42"}'"""
        sp.check_output([APP, 'mission', self.root, 'HEAD', 'Fix result', 'grep -q 42 solution.txt',
                         lead, coder, 'solution.txt', 'new.txt', '-other.txt'],cwd=self.source)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_edit_project_team_before_setup(self):
        self.import_project()
        (self.policy/'context').write_text('docs/Reference.txt\n')
        (self.policy/'single-task').touch()
        (self.policy/'structured').touch()
        keep = {f.name:f.read_bytes() for f in self.policy.iterdir() if f.name not in ('lead','coder')}
        self.start('wizard')
        self.see(b'PROJECT DRAFT')
        self.see(b'Fixed at import', b'4\r')
        self.see(b'Fixed at import', b'7\r')
        for key, model in [(b'1', b'lead'), (b'2', b'coder'), (b'3', b'reviewer'), (b'8', b'judge')]:
            self.see(b'MODEL PROVIDER', key+b'\r')
            self.see(b'MODEL PORT', b'\x1b[B\r')
            self.see(b'Draft updated', model+b' 12345\r')
        self.see(b'Using the Engineering Lead', b'3\x15')
        self.see(b'Using the Engineering Lead', b'8\x15')
        self.see(b'Ctrl+S', b'9\r')
        self.see(b'Policy saved.', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        for name, value in keep.items():
            self.assertEqual((self.policy/name).read_bytes(), value)
        self.assertFalse((self.policy/'advisor').exists())
        self.assertFalse((self.policy/'arbitrator').exists())
        self.assertEqual((self.policy/'models').read_text().splitlines(),
                         ['lead @openai-local lead', 'coder @openai-local coder'])
        self.cli('setup')
        self.start('wizard')
        self.see(b'READ ONLY')
        self.see(b'Read only', b'1\r')
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_scoped_export_and_archive(self):
        self.import_project()
        for step in ('setup','step','authorize','run'):
            self.cli(step)
        self.start()
        self.see(b'q quit')
        self.see(b'Preserves the current checkout', b'/export\r')
        self.see(b'q quit', b'\x1b')
        def branches():
            return sp.check_output(['git','for-each-ref','--format=%(refname:short)',
                                    'refs/heads/goshcoder'],cwd=self.source).strip()
        self.assertFalse(branches())
        self.command('export')
        self.assertTrue(branches().startswith(b'goshcoder/'))
        self.assertEqual((self.source/'solution.txt').read_bytes(), b'0\n')
        self.command('archive')
        self.assertFalse((self.root/'mission').exists())
        self.assertEqual(len(list((self.root/'archive').iterdir())), 1)
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_two_model_project_via_ui(self):
        # Both endpoints are deterministic. The executable, repository,
        # verifier, authorization and export all use their normal code paths.
        calls = []
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                calls.append(body)
                if body['model'] == 'worker':
                    result = json.dumps({'solution.txt': '42', 'docs/result.md': 'Result is 42.'})
                elif len(calls) == 1:
                    result = 'TASK Repair the output\nTASK Document the result'
                else:
                    result = 'APPROVE'
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps({
                    'model': body['model'], 'choices': [{'message': {'content': result}}],
                    'usage': {'total_tokens': 10}
                }).encode())

        server = http.server.HTTPServer(('127.0.0.1',0), Handler)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever,args=(.02,),daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.root = self.root.parent/'src'
        dest = self.root.parent/'new project.git'
        self.start()
        self.see(b'SOURCE CHECKOUT')
        self.see(b'Create a workspace', b'/start\r')
        self.see(b'PROJECT DRAFT', b'/setup\r')
        for k, model in [(b'1', b'planner'), (b'2', b'worker')]:
            self.see(b'MODEL PROVIDER', k+b'\r')
            self.see(b'MODEL PORT', b'\x1b[B\r')
            self.see(b'Draft updated', model + f" {server.server_port}\r".encode())
        self.see(b'Strict JSON requested', b'\x07')
        self.see(b'One assignment for all paths', b'4\x14')
        self.see(b'Draft updated', b'\rsolution.txt docs/result.md\r')
        self.see(b'Draft updated', b'j\rFix the answer and document it.\r')
        self.see(b'New absolute path', b'6\r')
        self.see(b'new project.git', b'\x1b[200~'+os.fsencode(dest)+b'\x1b[201~')
        self.see(b'Draft updated', b'\r')
        self.see(b'Draft updated', b'7\rgrep -q 42 solution.txt && grep -q 42 docs/result.md\r')
        self.see(b'Ctrl+S', b'9\r')
        self.see(b'Policy saved.', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        self.assertEqual(calls, [])
        self.root = dest
        self.start()
        self.see(b'q quit')
        self.command('start')
        self.command('step')
        self.assertEqual(len(calls), 1)
        self.command('authorize')
        self.command('run')
        self.assertIn(b'merged', self.cli('status'))
        self.assertEqual([q['model'] for q in calls], ['planner','worker','planner'])
        self.assertEqual(calls[1]['response_format']['type'], 'json_schema')
        self.assertIn('docs/result.md', json.dumps(calls[2]['messages']))
        self.assertIn(b'Known tokens 30', self.cli('usage'))
        self.assertEqual(sp.check_output(['git','show','main:solution.txt'],cwd=self.root), b'42')
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_pre_edit_dispute_incompatible_policy(self):
        self.import_project()
        (self.policy/'resolve-first').touch()
        (self.policy/'library').touch()
        self.start()
        self.see(b'q quit')
        self.see(b'resolve-first conflicts with library', b'/start\r')
        (self.policy/'library').unlink()
        (self.policy/'transfer').write_text('carry previous')
        self.see(b'resolve-first conflicts with auto-carry.', b'/start\r')
        self.quit()
        self.assertFalse((self.root/'mission').exists())

    def test_request_extension_confirm_cancel_and_stale(self):
        self.cli('setup')
        self.cli('step')
        before = {f.name:f.read_bytes() for f in self.policy.iterdir()}
        self.start()
        self.see(b'q quit')
        self.see(b'Cannot extend at planned', b'/extend-requests\r')
        self.command('authorize')
        self.see(b'Additional requests', b'/extend-requests\r')
        self.see(b'Invalid count', b'999\r')
        self.see(b'Invalid count', b'\x153ab\r')
        frame = self.see(b'Esc cancel', b'\x153\r')
        self.assertIn(b'6 + 3 = 9', frame)
        self.assertIn(b'may incur charges', frame)
        self.see(b'q quit', b'\x1b')
        self.assertEqual(json.loads(self.cli('report'))['extraRequests'], 0)
        self.see(b'Ctrl+Y confirm', b'/extend-requests\r3\r')
        sp.check_output([APP,'extend-requests','1'], cwd=self.root)
        self.see(b'Workspace changed', b'\x19')
        self.assertEqual(json.loads(self.cli('report'))['extraRequests'], 1)
        self.see(b'Ctrl+Y confirm', b'/extend-requests\r2\r')
        self.see(b'/extend-requests    Done', b'\x19')
        report = json.loads(self.cli('report'))
        self.assertEqual(report['extraRequests'], 3)
        self.assertEqual(report['requests'], 1)
        self.assertEqual(report['phase'], 'authorized')
        self.assertEqual(before, {f.name:f.read_bytes() for f in self.policy.iterdir()})
        self.quit()

    def test_advanced_team_default_shortcuts_and_guard(self):
        self.policy.rename(self.root/'fixture-policy')
        self.resize(12,42)
        self.start('wizard')
        self.see(b'a Advanced team')
        self.see(b'Step 4/9', b'\t\t')
        self.see(b'Step 2/9', b'\x1b[Z')
        self.see(b'Step 9/9', b'7\t')
        self.see(b'Step 7/9', b'\x1b[Z')
        for k, model in [(b'1', b'lead'), (b'2', b'dev')]:
            self.see(b'Draft updated', k+b'\r\r'+model+b' 11434\r')
        self.see(b'2 models', b'a')
        self.see(b'3 models', b'\r\rreview 11434\r')
        self.see(b'Check role assignments', b'\t\r\rreview 12222\r')
        self.see(b'4 models', b'\r\r\x15arb 11434\r')
        self.see(b'3 models', b'\x15')
        self.see(b'2 models', b'\t\x15')
        self.see(b'Step 2/9', b'\x1b')
        self.quit()
        self.assertFalse(self.policy.exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_four_models_conflict_and_decision_inspection(self):
        self.four_models_conflict(sparse=False)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_four_models_reject_incomplete_post_decision_edit(self):
        self.four_models_conflict(sparse=True)

    def four_models_conflict(self, sparse):
        calls = []
        packets = []
        proposal = {'solution.txt':'42', 'new.txt':'Example: 42.'}
        if not sparse:
            # A complete response must include unchanged, removable paths too.
            proposal['other.txt'] = '0\n'

        judgment = dict(decision='modify', reasoning='Zero is the old output.',
                        action='Use 42 for the verified result.', acceptance='Verify exact 42.',
                        uncertainty='No additional input.')
        replies = ['TASK Set result to 42 and add example',
                   'OBJECT Zero fails. Use 42 instead.', json.dumps(judgment),
                   json.dumps(proposal), 'APPROVE']
        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                req = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
                calls.append(req['model'])
                packets.append(req)
                answer = replies[len(calls)-1] if len(calls) <= len(replies) else 'UNEXPECTED'
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps({
                    'model': req['model'], 'choices': [{'message': {'content': answer}}],
                    'usage': {'total_tokens': 10}
                }).encode())

        server = http.server.HTTPServer(('127.0.0.1',0), Handler)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever,args=(.02,),daemon=True)
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.project_wizard()
        self.see(b'Step 9/9', b'\x1b')
        for k, model in [(b'1', b'lead'), (b'2', b'dev'), (b'a', b'critic'), (b'\t', b'judge')]:
            self.see(b'MODEL PROVIDER', k+b'\r')
            self.see(b'MODEL PORT', b'\x1b[B\r')
            self.see(b'Draft updated', model+f' {server.server_port}\r'.encode())
        self.see(b'Objection before first edit', b'\x12')
        self.see(b'balanced', b'\x1b5\x10\x10')
        frame = self.see(b'Ctrl+S', b'9\r')
        self.assertIn(b'4 models', frame)
        self.see(b'Policy saved.', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        self.assertEqual(calls, [])
        self.root = self.destination
        self.assertEqual((self.policy/'resolve-first').read_bytes(), b'')
        self.assertEqual((self.policy/'profile').read_text().strip(), 'balanced')
        self.start('wizard')
        self.see(b'PROJECT DRAFT')
        self.see(b'Ctrl+S', b'9\r')
        self.see(b'Policy saved.', b'\x13')
        self.assertEqual(self.proc.wait(timeout=3), 0)
        self.resize(64, 150)
        self.start()
        self.see(b'q quit')
        self.command('start')
        self.see(b'No review or arbitration requests', b'/decisions\r')
        self.command('step')
        self.command('authorize')
        if sparse:
            for _ in range(3):
                self.command('step')
        else:
            self.command('run')
        spec = packets[3]['response_format']['json_schema']
        self.assertTrue(spec['strict'])
        self.assertEqual(set(spec['schema']['required']), {'new.txt','solution.txt','other.txt'})
        if sparse:
            self.assertEqual(calls, ['lead','dev','judge','dev'])
            self.assertIn(b'invalid-proposal', self.cli('history'))
            status = json.loads(sp.check_output([APP, 'status', '--json'], cwd=self.root, timeout=8))
            self.assertEqual(status['phase'], 'revision')
            self.assertEqual(status['head'], status['base'])
            self.assertFalse(status['approvalCurrent'])
            self.quit()
            return
        self.assertEqual(calls, ['lead','dev','judge','dev','critic'])
        self.assertEqual(sp.check_output(['git','show','main:other.txt'],cwd=self.root),b'0\n')
        report = json.loads(self.cli('report'))
        self.assertEqual(report['phase'], 'merged')
        self.assertEqual(len(report['decisions']), 2)
        self.see(b'Reviewer   /   event', b'1d')
        frame = self.see(b'Use 42 for the verified result.', b'[')
        self.assertIn(b'Arbitrator   /   event', frame)
        self.assertIn(b'opinion-recorded', frame)
        self.assertIn(b'Reply matches the recorded opinion.', frame)
        self.assertIn(b'REASONING', frame)
        self.assertIn(b'Use 42 for the verified result.', frame)
        judgment_event = report['decisions'][0]
        opinion = self.root/'mission'/f'decision-{judgment_event}'
        original = opinion.read_bytes()
        opinion.write_bytes(b'altered objection' + original)
        self.see(b'Decision evidence changed', b'r')
        opinion.write_bytes(original)
        self.see(b'OBJECT Zero fails.', b'e')
        self.see(b'Actual Git diff', b']')
        self.see(b'MODEL REPLY', b'l')
        self.command('archive')
        self.see(b'Reviewer   /   event', b'a\r7')
        self.see(b'ACCEPTANCE', b'[')
        archived = next((self.root/'archive').iterdir())
        output = archived/f'output-{judgment_event}'
        saved = output.read_bytes()
        output.write_bytes(b'Unapproved reply')
        self.see(b'Reply withheld', b'r')
        output.write_bytes(saved)
        (archived/f'decision-{judgment_event}').unlink()
        self.see(b'Unverified reply.', b'r')
        self.see(b'OBJECT Zero fails.', b'e')
        self.see(b'q quit', b'\x1b\x1b')
        self.quit()
        self.assertFalse((self.root/'mission').exists())

    def test_refuse_self_review(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        for k,route in [(b'1',b'shared 1234'),(b'2',b'shared 4567')]:
            self.see(b'MODEL PROVIDER',k+b'\r')
            self.see(b'Draft updated',b'\r'+route+b'\r')
        self.see(b'different Lead and Coder',b'9\r')
        self.quit()

    def test_prompt(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'MISSION OBJECTIVE',b'4j\r\x15')
        self.see(b'first',b'first\n')
        self.see('修复'.encode(),'修复'.encode()+b'!')
        self.see(b'Draft updated',b'\x1b[D42\r')
        self.see(b'MISSION OBJECTIVE',b'\r\x15')
        self.see(b'draft',b'new draft')
        self.see(b'Step 4/9',b'\x1b')
        self.see(b'new draft',b'\r')
        self.see('修复42!'.encode(),b'\x10')
        self.see(b'new draft',b'\x0e')
        self.see(b'Draft updated',b'\x10\r')
        self.see(b'Ctrl+S',b'9\r')
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=3),0)
        self.assertEqual((self.policy/'objective').read_text(),'first\n修复42!')

    def test_prompt_history_limit(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'MISSION OBJECTIVE', b'4j\r')
        for n in range(1, 18):
            self.see(b'Draft updated', b'\x15'+f'objective {n:02d}'.encode()+b'\r')
            self.see(b'MISSION OBJECTIVE', b'\r')
        self.see(b'Draft updated', b'\r')  # Adjacent duplicate does not evict an entry.
        frame = self.see(b'History 1 of 16', b'\r\x15'+b'\x10'*17)
        self.assertIn(b'objective 02', frame)
        self.see(b'Step 4/9', b'\x1b')
        self.quit()

    def test_prompt_saved_objective_history(self):
        saved = "Original objective\n保持不变".encode()
        (self.policy/'objective').write_bytes(saved)
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Fresh draft', b'4j\r\x15Fresh draft')
        frame = self.see(b'History 1 of 1', b'\x1b[A')
        self.assertIn('保持不变'.encode(), frame)
        frame = self.see(b'Current draft', b'\x1b[B')
        self.assertIn(b'Fresh draft', frame)
        self.see(b'Draft updated', b'\r')
        self.see(b'History 1 of 2', b'\r\x15\x10\x10')
        self.see(b'Step 4/9', b'\x1b')
        self.quit()
        self.assertEqual((self.policy/'objective').read_bytes(), saved)

    def test_paste_and_utf8_split(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'MISSION OBJECTIVE',b'4j\r\x15')
        value=('é界e\u0301\n'*320+'tail').encode()
        self.see(b'MISSION OBJECTIVE',b'\x1b[200~'+value[:1])
        self.see(b'MISSION OBJECTIVE',value[1:]+b'\x1b[20')
        self.see(b'tail',b'1~')
        self.see(b'Draft updated',b'\r')
        self.see(b'Ctrl+S',b'9\r')
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=3),0)
        self.assertEqual((self.policy/'objective').read_bytes(),value)

    def test_paste_cannot_save(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Step 1/9',b'\x1b[200~9\r')
        self.see(b'Step 1/9',b'\x13')
        self.see(b'Step 1/9',b'\x1b[201~')
        self.quit()
        self.assertFalse(list(self.root.glob('gosh-draft-*')))

    def test_no_color_and_paging(self):
        self.resize(12,42)
        self.start(env=dict(os.environ,NO_COLOR='1'))
        frame=self.see(b'q quit')
        self.assertNotIn(b'38;2;',frame)
        self.assertIn(b'WORKSPACE',self.see(b'q quit',b'\x1b[6~'))
        self.assertIn(b'GET STARTED',self.see(b'q quit',b'\x1b[5~'))
        self.assertIn(b'WORKSPACE',self.see(b'q quit',b'\x1b[F'))
        self.assertIn(b'GET STARTED',self.see(b'q quit',b'\x1b[H'))
        self.quit()

    def test_pause_and_transcript_history(self):
        for cmd in ('setup','step','authorize'):
            self.cli(cmd)
        self.start()
        self.see(b'q quit')
        self.command('pause')
        self.assertIn(b'Paused',self.cli('status'))
        self.command('resume')
        self.assertIn(b'merged',self.cli('status'))
        self.see(b'Event 9   Input',b'8')
        self.see(b'Event 7   Input',b'[')
        self.see(b'Event 9   Input',b']')
        self.quit()

    def test_stale(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Ctrl+S',b'9\r')
        (self.policy/'requests').write_text('7')
        self.see(b'Workspace changed',b'\x13',chunk=1)
        self.assertEqual(self.proc.wait(timeout=4),1)
        self.assertEqual((self.policy/'requests').read_text(),'7')

    def test_extra_policy(self):
        (self.policy/'finance').write_text('mission 1')
        self.start('wizard')
        self.see(b'Read only')
        self.see(b'Read only',b'9\r')
        self.quit()
        self.assertEqual((self.policy/'finance').read_text(),'mission 1')
    def command(self,cmd):
        self.see(b'Ctrl+Y confirm',b'/'+cmd.encode()+b'\r')
        return self.see(b'    Done',b'\x19')

    def archived_fixture(self):
        for stage in ('setup', 'step', 'authorize', 'run', 'archive'):
            self.cli(stage)
        return next((self.root/'archive').iterdir())

    def test_archive_inspect_and_restore(self):
        saved = self.archived_fixture()
        events = sorted(int(p.name.split('-')[1]) for p in saved.glob("input-*"))
        self.assertGreaterEqual(len(events), 3)
        before = sp.check_output(['git','rev-parse','main'],cwd=self.root)
        self.start()
        self.see(b'q quit')
        self.see(b'ARCHIVED MISSIONS', b'a')
        self.see(b'Return exactly 42', b'\r')
        self.see(b'PLAN', b'2')
        self.see(b'VERIFICATION', b'\t')
        self.see(b'APPROVE', b'4')
        for number in reversed(events):
            self.see(f'Exchange at event {number}'.encode(), b'5' if number == events[-1] else b'[')
        self.see(f'Exchange at event {events[1]}'.encode(), b']')
        self.see(b'No saved report', b'6')
        self.see(b'BASELINE', b'R\x19')  # bundled confirmation ignored
        self.see(b'CONFIRM RESTORE', b'R')
        self.see(b'BASELINE', b'\x1b')
        self.assertTrue(saved.exists())
        self.see(b'Ctrl+Y confirm', b'R')
        self.see(b'/restore    Done', b'\x19')
        self.assertFalse(saved.exists())
        self.assertIn(b'merged', self.cli('status'))
        self.assertEqual(before, sp.check_output(['git','rev-parse','main'],cwd=self.root))
        self.see(b'No archived missions', b'a')
        self.see(b'q quit',b'\x1b')
        self.quit()

    def test_archive_guard_changed_policy_and_active_mission(self):
        saved = self.archived_fixture()
        self.start()
        self.see(b'q quit')
        self.see(b'OBJECTIVE', b'a\r')
        self.see(b'Ctrl+Y confirm', b'R')
        prior = (self.policy/'objective').read_text()
        (self.policy/'objective').write_text('A new assignment')
        self.see(b'policy or target changed', b'\x19')
        frame = self.see(b'Return exactly 42', b'1')
        self.assertNotIn(b'A new assignment', frame)
        self.assertTrue(saved.exists())
        (self.policy/'objective').write_text(prior)
        self.cli('setup')
        self.see(b'Active workspace', b'R')
        self.assertTrue(saved.exists())
        self.see(b'q quit', b'\x1b\x1b')
        self.quit()

    def test_archive_snapshot_and_invalid_records(self):
        (self.policy/'objective').write_bytes(b'\x1b[31marchive-title\nsecond')
        saved = self.archived_fixture()
        self.resize(13, 48)
        self.start()
        self.see(b'q quit')
        self.see(b'ARCHIVED MISSIONS', b'a')
        # The selected ID stays pinned even if the directory is replaced.
        other = saved.rename(saved.with_name('a'*43))
        self.see(b'Invalid journal', b'\r')
        self.see(b'Invalid journal', b'r')
        self.see(b'Invalid journal', b'\r')
        other.rename(saved)
        original = (saved/'objective').read_bytes()
        (saved/'objective').write_bytes(b'tampered after archival')
        self.see(b'Invalid journal', b'r')
        (saved/'objective').write_bytes(original)
        frame = self.see(b'?[31marchive', b'r')
        self.assertNotIn(b'\x1b[31marchive',frame)
        self.see(b'OBJECTIVE', b'\r')
        (saved/'head').write_text('invalid')
        self.see(b'Invalid journal', b'R')
        self.assertFalse((self.root/'mission').exists())
        self.see(b'q quit',b'\x1b\x1b')
        self.quit()

    def test_archive_multiple_records(self):
        for label in ('First objective', 'Second objective'):
            (self.policy/'objective').write_text(label)
            self.cli('setup')
            self.cli('cancel')
            self.assertEqual(sp.run([APP,'run'],cwd=self.root,capture_output=True).returncode, 5)
            self.cli('archive')
        ids = [p.name.encode() for p in (self.root/'archive').iterdir()]
        self.assertEqual(len(ids), 2)
        self.start()
        self.see(b'q quit')
        self.see(b'ARCHIVED MISSIONS', b'a')
        first = self.see(b'Esc back', b'\r')
        self.see(b'ARCHIVED MISSIONS', b'\x1b')
        second = self.see(b'Esc back', b'\x1b[B\r')
        self.assertTrue(any(i in first and i not in second for i in ids))
        self.assertTrue(any(i in second and i not in first for i in ids))
        self.see(b'No saved exchanges', b'5')
        self.see(b'q quit', b'\x1b\x1b')
        self.quit()

    def test_archive_search(self):
        first = self.archived_fixture()
        (self.policy/'objective').write_text('Second goal\n' + 'x'*150 + 'Find 修复')
        self.cli('setup')
        self.cli('cancel')
        self.assertEqual(sp.run([APP,'run'], cwd=self.root, capture_output=True).returncode, 5)
        self.cli('archive')
        self.resize(15, 48)
        self.start()
        self.see(b'q quit')
        self.see(b'/ search', b'a')
        self.see(b'Ctrl+U clear', b'/')
        # Match an objective beyond the list preview. Remove an entire UTF-8 rune.
        frame = self.see(b'Esc back', 'find 修复啊'.encode()+b'\x7f\r')
        self.assertIn(b'1 found', frame)
        self.assertIn(b'Second goal', frame)
        self.see(b'Second goal', b'\r')
        self.see(b'1 found', b'\x1b')
        self.see(b'No matching missions.', b'/\x15unknown-query\r')
        self.see(b'No matching missions.', b'/\x15merged\x1b')
        self.see(b'1 found', b'/\x15merged\r')
        self.see(b'Ctrl+U clear', b'/\x15')
        self.see(b'Ctrl+U clear', b'\x1b[200~'+first.name.encode()+b'\x1b[201~')
        self.see(b'1 found', b'\r')
        self.see(b'Return exactly 42', b'\r')
        self.see(b'Second goal', b'\x1b/\x15\r')
        self.see(b'q quit', b'\x1b')
        self.quit()
        self.assertFalse((self.root/'mission').exists())

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_ask_send_history_and_approval_gate(self):
        self.amendment_fixture()
        self.see(b'ASK ENGINEERING LEAD', b'/ask\r')
        note = 'What about zero?\nExplain 计算.'
        self.see(b'Explain', b'\x1b[200~'+note.encode()+b'\x1b[201~')
        self.see(b'q quit', b'\x1b')
        self.see(b'What about zero?', b'/ask\r')
        self.see(b'Ctrl+Y send', b'\r')
        self.assertFalse((self.journal/'question-4').exists())
        self.see(b'Enter review', b'\x1b')
        self.see(b'Send one Lead request', b'\r')
        self.see(b'/ask    Done', b'\x19')
        state = json.loads(self.cli_json('status'))
        self.assertEqual((state['phase'], state['requests']), ('planned', 2))
        self.assertEqual(json.loads(self.cli_json('conversation'))['turns'][0]['question'], note)
        self.see(b'QUESTION   4', b'/conversation\r')
        self.see(b'Enter review', b'/ask\r')
        self.see(b'What about zero?', b'\x10')
        self.see(b'q quit', b'\x1b')
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_stale_ask_and_bundled_confirmation(self):
        self.amendment_fixture()
        self.see(b'Enter review', b'/ask\r')
        self.see(b'Ctrl+Y send', b'Any risk?\r')
        os.write(self.master, b'x\x19')
        self.assertEqual(json.loads(self.cli_json('status'))['requests'], 1)
        sp.check_output([APP, 'amend', 'Change the scope description.'], cwd=self.root)
        self.see(b'Mission changed', b'\x19')
        self.assertFalse((self.journal/'question-4').exists())
        self.assertEqual(json.loads(self.cli_json('status'))['phase'], 'amended')
        self.quit()

    def amendment_fixture(self):
        self.import_project()
        self.cli('setup')
        self.cli('step')
        self.journal = self.root/'mission'
        self.start()
        self.see(b'q quit')

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_overview_and_plan_progress(self):
        self.import_project()
        self.cli('setup')
        (self.root/'mission/plan').write_text('TASK Unpublished')
        self.assertEqual(self.cli('plan').strip(), b'No published plan.')
        self.start()
        self.see(b'q quit')
        frame = self.see(b'q quit', b'2')
        self.assertIn(b'No current plan.', frame)
        self.assertNotIn(b'Unpublished', frame)
        self.command('step')
        self.see(b'0/1 provisional', b'1')
        self.command('authorize')
        self.see(b'Assignment 1/1', b'1')
        self.command('pause')
        for key in (b'2', b'1'):
            frame = self.see(b'q quit', key)
            self.assertIn(b'Assignment 1/1', frame)
            self.assertIn(b'1 remaining', frame)
            self.assertIn(b'TASK Fix', frame)
            self.assertIn(b'Hold   paused', frame)
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_search_archived_amendment(self):
        self.amendment_fixture()
        self.quit()
        sp.check_output([APP, 'amend', 'Include a worked example.'], cwd=self.root)
        self.cli('cancel')
        self.assertEqual(sp.run([APP,'run'], cwd=self.root, capture_output=True).returncode, 5)
        self.cli('archive')
        self.start()
        self.see(b'q quit')
        self.see(b'1 found', b'a/worked example\r')
        self.see(b'1 found', b'r')
        self.see(b'Include a worked example.', b'\r')
        self.see(b'PREVIOUS PLAN', b'2')
        self.see(b'q quit', b'\x1b\x1b')
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_recall_and_return_to_draft(self):
        self.amendment_fixture()
        self.see(b'No earlier entries', b'm\x10')
        self.see(b'q quit', b'\x1b')
        self.quit()
        for note in ('First note\nOperator amendment at event 77\n嵌入', 'Second note'):
            sp.check_output([APP, 'amend', '-'], input=note.encode(), cwd=self.root)
            self.cli('step')
        before = (self.journal/'head').read_bytes()
        self.start()
        self.see(b'q quit')
        self.see(b'Unsaved draft', b'mUnsaved draft')
        frame = self.see(b'History 2 of 2', b'\x10')
        self.assertIn(b'Second note', frame)
        frame = self.see(b'History 1 of 2', b'\x1b[A')
        self.assertIn(b'First note', frame)
        self.assertIn('嵌入'.encode(), frame)
        self.assertNotIn(b'Second note', frame)
        self.see(b'History 2 of 2', b'\x0e')
        frame = self.see(b'Current draft', b'\x1b[B')
        self.assertIn(b'Unsaved draft', frame)
        self.see(b'Ctrl+Y confirm', b'\x10\r')
        self.see(b'q quit', b'\x1b\x1b')
        self.quit()
        self.assertEqual((self.journal/'head').read_bytes(), before)

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_and_reauthorize(self):
        self.amendment_fixture()
        old_plan = (self.journal/'plan').read_bytes()
        unchanged = {f.name:f.read_bytes() for f in self.policy.iterdir()}
        self.see(b'Enter review', b'/amend\r')
        self.see(b'Enter a change', b'\r')
        self.see(b'clarification', b'@clarification\n')
        self.see(b'q quit', b'\x1b')
        self.see(b'@clarification', b'm')
        self.see('修复'.encode(), '修复!'.encode())
        self.see(b'Ctrl+Y confirm', b'\x1b[D42\r')
        self.see(b'Enter review', b'\x1b')
        frame = self.see(b'Esc edit', b'\r')
        self.assertIn('修复42!'.encode(), frame)
        self.assertIn(b'Fix result', frame)
        self.assertIn(b'WRITABLE FILES', frame)
        self.assertIn(b'planned', self.cli('status'))
        self.see(b'/amend    Done', b'\x19')
        report = json.loads(self.cli('report'))
        self.assertEqual(report['phase'], 'amended')
        self.assertEqual(report['requests'], 1)
        self.assertIn('@clarification\n修复42!', report['amendments'])
        self.assertEqual(old_plan, (self.journal/'plan').read_bytes())
        previous = self.cli('plan')
        self.assertTrue(previous.startswith(b'Superseded plan.'))
        self.assertIn(b'TASK Fix', previous)
        self.see(b'REPLAN REQUIRED', b'2')
        self.assertEqual(unchanged, {f.name:f.read_bytes() for f in self.policy.iterdir()})
        self.command('step')
        self.assertIn('修复42!'.encode(), self.see(b'q quit', b'2'))
        self.assertIn(b'planned', self.cli('status'))
        self.command('authorize')
        self.command('run')
        self.assertIn(b'merged', self.cli('status'))
        self.see(b'Mission finished', b'm')
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_stale_confirmation(self):
        self.amendment_fixture()
        self.see(b'Ctrl+Y confirm', b'mAdd a worked example.\r')
        self.cli('authorize')
        self.see(b'Mission changed', b'\x19')
        self.assertFalse(list(self.journal.glob('terms-*')))
        self.see(b'Add a worked example.', b'/amend\r')
        self.see(b'Ctrl+Y confirm', b'\r')
        (self.policy/'lead').write_text('exit 1')
        self.see(b'Policy changed', b'\x19')
        self.assertFalse(list(self.journal.glob('terms-*')))
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_paste_and_confirmation(self):
        self.amendment_fixture()
        self.resize(12,42)
        self.see(b'AMEND OBJECTIVE', b'm')
        self.see(b'Ctrl+U to reset', b'\x1b[200~paste\x19\x1b[201~')
        self.see(b'Enter review', b'\x15')
        self.see(b'Enter review', b'\x1b[200~hello\r\nline 2\x1b[201~\x19')
        self.see(b'Enter review', b'\r\x19')
        self.assertFalse(list(self.journal.glob('terms-*')))
        self.see(b'Ctrl+Y confirm', b'\r')
        self.see(b'other.txt', b'j'*70)
        self.see(b'/amend    Done', b'\x19')
        self.assertIn('hello\nline 2', json.loads(self.cli('report'))['amendments'])
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_paused_mission(self):
        self.amendment_fixture()
        self.command('pause')
        self.see(b'Ctrl+Y confirm', b'mExplain the result.\r')
        frame = self.see(b'/amend    Done', b'\x19')
        # The first redraw can still show the plan while the child acquires the lock.
        current = frame.rsplit(b'\x1b[2J',1)[-1]
        self.assertIn(b'Replan with /resume',current)
        self.assertNotIn(b'TASK Fix',current)
        self.see(b'Replan with /resume',b'/authorize\r')
        self.see(b'Ctrl+Y confirm',b'/resume\r')
        self.see(b'See /plan, then /authorize',b'\x19')
        self.assertIn(b'Explain the result.', self.cli('plan'))
        self.assertIn(b'planned', self.cli('status'))
        self.quit()

    def test_amend_requires_project(self):
        self.cli('setup')
        self.cli('step')
        self.start()
        self.see(b'q quit')
        self.see(b'require a project mission', b'/amend\r')
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_oversized_paste_and_limits(self):
        self.amendment_fixture()
        self.see(b'Enter review', b'm')
        self.see(b'16 KiB limit', b'\x1b[200~'+b'x'*16385+b'\x1b[201~')
        self.see(b'Ctrl+U to reset', b'\r')
        self.assertFalse(list(self.journal.glob('terms-*')))
        self.see(b'Enter review',b'\x15')
        long = '測試'.encode()*1900+b' end'
        self.see(b' end', b'\x1b[200~'+long+b'\x1b[201~')
        self.see(b'Ctrl+Y confirm', b'\r')
        self.see(b'/amend    Done', b'\x19')
        self.assertTrue(json.loads(self.cli('report'))['amendments'].endswith(long.decode()))
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux', 'Linux project sandbox')
    def test_amend_boundaries_and_cancel(self):
        self.import_project()
        self.cli('setup')
        self.start()
        self.see(b'q quit')
        self.see(b'Use /step to obtain a plan first', b'm')
        self.command('step')
        self.see(b'Ctrl+Y confirm', b'mKeep output stable.\r')
        self.cli('cancel')
        self.see(b'Cancellation pending', b'\x19')
        self.assertFalse(list((self.root/'mission').glob('terms-*')))
        self.quit()

    def test_guided_mission(self):
        self.start()
        self.see(b'Journal unavailable')
        self.command('start')
        self.command('step')
        self.assertIn(b'planned',self.cli('status'))
        self.see(b'Ctrl+Y confirm',b'/authorize\r')
        self.see(b'q quit',b'\x1b')
        self.assertIn(b'planned',self.cli('status'))
        self.command('authorize')
        self.command('run')
        self.assertIn(b'merged',self.cli('status'))
        self.quit()

    def test_stale_confirmation(self):
        self.cli('setup')
        self.start()
        self.see(b'ENGINEERING TEAM')
        self.see(b'Ctrl+Y confirm',b'/step\r')
        self.cli('step')
        self.see(b'Workspace changed',b'\x19')
        self.assertIn(b'planned',self.cli('status'))
        self.quit()

    def test_menu_stays_live_during_run(self):
        (self.policy/'coder').write_text('sleep 2; echo 42')
        for cmd in ['setup','step','authorize']:
            self.cli(cmd)
        self.start()
        self.see(b'ENGINEERING TEAM')
        self.see(b'Ctrl+Y confirm',b'/run\r')
        self.see(b'  coding   |',b'\x19')
        for command in (b'/quit\r', b'/exit\r'):
            self.see(b'Busy. Use /cancel before quitting.', command)
            self.assertIsNone(self.proc.poll())
        self.see(b'USAGE',b'9')
        self.command('cancel')
        self.see(b'  cancelled   |')
        self.quit()


    def test_save_confirmation_requires_own_keypress(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Step 1/9',b'9\r\x13')
        self.quit()
        self.assertFalse(list(self.root.glob('gosh-draft-*')))

    def test_bounds_and_resize(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Invalid value',b'5\r\x151001\r')
        self.see(b'Draft updated',b'\x1510\r')
        self.resize(9,38)
        self.see(b'Enlarge terminal',b'r')
        self.resize(20,74)
        self.see(b'Step 4/9',b'4')
        self.quit()

    def test_literal_check(self):
        self.start('wizard')
        self.see(b'Step 1/9')
        self.see(b'Invalid value',b"7\rno'quote\r")
        self.see(b'Draft updated',b'\x1542\r')
        self.see(b'Ctrl+S',b'9\r')
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=3),0)
        for cmd in ['setup','step','authorize','run']:self.cli(cmd)
        self.assertIn(b'merged',self.cli('status'))

    def test_cli_tampered_head(self):
        self.cli('setup')
        result=sp.run([APP,'step','--at','stale'],cwd=self.root,timeout=4)
        self.assertEqual(result.returncode,6)
        self.assertIn(b'event 1',self.cli('status'))


if __name__=='__main__': unittest.main()
