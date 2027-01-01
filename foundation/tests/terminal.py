"""Interactive terminal checks against the real native binary."""
import fcntl
import os
import pty
import select
import signal
import shutil
import struct
import subprocess as sp
import termios
import time
import unittest
from pathlib import Path

APP = Path('goshcoder').resolve()


class Terminal(unittest.TestCase):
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
