"""Guided setup checks shared by the source and installed terminal suites."""
import os
import sys
import unittest


class GuideCases:
    def start_guide(self, clients=(), dashboard=False, compact=False):
        self.root = self.root.parent/'src'
        self.home = self.root.parent
        self.dest = self.home/'src-goshcoder.git'
        self.saved = self.dest/'policy'
        self.pins = {name:self.client_pin('bin/'+name) for name in clients}
        if compact:
            self.resize(12,42)
        self.start('tui' if dashboard else 'wizard',
                   env=dict(os.environ, HOME=str(self.home), PATH=str(self.home/'bin')))
        if dashboard:
            self.see(b'Enter start setup')
        return self.see(b'F full setup', b'\r' if dashboard else b'')

    def guide_save(self):
        self.assertFalse((self.dest/'policy').exists())
        self.see(b'Policy saved.',b'\x13')
        self.assertEqual(self.proc.wait(timeout=4),0)
        self.assertTrue(self.saved.is_dir())
        self.assertFalse((self.dest/'mission').exists())
        self.assertFalse((self.home/'launched').exists())

    @unittest.skipUnless(sys.platform == 'linux','Linux installed client profiles')
    def test_guide_codex_and_opencode(self):
        profile = self.root.parent/'.local/share/opencode'
        profile.mkdir(parents=True)
        first = self.start_guide(('codex','opencode'), dashboard=True)
        self.assertIn(b'> Codex',first)
        self.assertNotIn(b'Claude Code',first)
        model = self.see(b'Executable',b'\r')
        self.assertIn(b'gpt-6-luna',model)
        self.assertNotIn(b'SHA-256',model)
        self.see(self.pins['codex'].split()[1],b'\t')
        self.see(b'> OpenCode',b'gpt-6-luna\r')
        self.see(b'openrouter/amazon/ergo-1.0',b'\r')
        self.see(os.fsencode(profile),b'\r')
        self.see(b'What should the team change?',b'\r')
        self.see(b'Which files may change?',b'Change zero to 42.\r')
        self.see(b'solution.txt_',b'solu\t')
        self.see(b'How should we check',b'\r')
        self.see(b'What text should',b'\t')
        summary = self.see(b'Ctrl+S save',b'42\r')
        self.assertIn(b'Codex   gpt-6-luna',summary)
        self.assertIn(b'OpenCode   openrouter/amazon/ergo-1.0',summary)
        self.assertNotIn(b'SHA-256',summary)
        self.see(b'Executable and SHA-256',b'\t')
        self.see(b'Ctrl+S save',b'\t')
        self.see(b'How many model calls',b'6')
        self.see(b'Use a number from 3',b'1\r')
        self.see(b'6 maximum',b'\x156\r')
        self.guide_save()
        self.assertEqual((self.saved/'lead').read_text(),'@codex gpt-6-luna')
        self.assertEqual((self.saved/'coder').read_text(),'@opencode openrouter/amazon/ergo-1.0')
        self.assertEqual((self.saved/'requests').read_text(),'6')
        self.assertEqual((self.saved/'verify').read_text(),'@text solution.txt "42"')
        self.assertEqual((self.saved/'opencode-home').read_text(),str(profile))
        for name,pin in self.pins.items():
            self.assertEqual((self.saved/name).read_bytes(),pin)

    def test_guide_json_check_edits_and_invalid_values(self):
        self.start_guide()
        self.see(b'What should',b'\rplanner\r\r\rworker\r\r')
        self.see(b'Tab JSON field',b'Set retries to three\rsettings.json\r')
        self.see(b'Which JSON field',b'\t')
        self.see(b'Use a simple key',b'bad key\r')
        self.see(b'What value',b'\x15retries\r')
        self.see(b'Try 3, true',b'[]\r')
        self.see(b'retries = 3',b'\x153\r')
        self.see(b'Which JSON field',b'5')
        self.see(b'Expected value of retries',b'\r')
        self.see(b'Which JSON field',b'\x1b')
        self.see(b'Expected value of retries',b'\r')
        self.see(b'retries = 4',b'4\r')
        self.see(b'Choose a check for the new files.',b'4\x15config.json\r')
        self.see(b'Files changed. Press 5',b'\x1b')
        self.see(b'Files changed. Press 5',b'\x13')
        self.see(b'Which JSON field',b'5\t')
        self.see(b'config.json   retries = 3',b'retries\r3\r')
        self.guide_save()
        self.assertEqual((self.saved/'verify').read_text(),'@json-field config.json retries 3')

    def test_guide_check_switch_and_exact_text(self):
        self.start_guide()
        self.see(b'What should',b'\rplanner\r\r\rworker\r\r')
        self.see(b'Tab JSON field',b'Add a JSON string\rfoo.json\r')
        self.see(b'Tab command',b'\t\t')
        self.see(b'Tab JSON field',b'\t')
        self.see(b'Tab command',b'\t\t')
        self.see(b'foo.json equals "  42 "',b'  42 \r')
        self.see(b'What text should',b'5')
        self.see(b'foo.json equals "  42 "',b'\r')
        self.guide_save()
        self.assertEqual((self.saved/'verify').read_text(),'@text foo.json "  42 "')

    def test_guide_select_back_and_full_setup(self):
        self.start_guide()
        self.see(b'> OpenAI-compatible server',b'j')
        self.see(b'Choose a model',b'\r')
        self.see(b'> OpenAI-compatible server',b'\x1b')
        self.see(b'TEAM SETUP',b'F')
        self.quit()

    def test_guide_local_models_and_unique_workspace(self):
        first = self.start_guide(compact=True)
        self.assertIn(b'Ollama',first)
        self.dest.mkdir()
        (self.dest/'keep').write_text('keep')
        self.see(b'Choose a model',b'\r')
        self.see(b'11434',b'planner\r')
        self.see(b'1024 to 65535',b'80\r')
        self.see(b'Who should write',b'\x15\r')
        self.see(b'Choose a different model',b'\rplanner\r')
        self.see(b'Which local port',b'\x15worker\r')
        self.see(b'What should',b'\r')
        self.see(b'Which files',b'Test a small change\r')
        self.see(b'Use project paths',b'../secret\r')
        self.see(b'How should',b'\x15solution.txt\r')
        self.see(b'Ctrl+S save',b'grep 42 solution.txt\r')
        self.see(b'Ctrl+S saves',b'\r')
        self.assertEqual((self.dest/'keep').read_text(),'keep')
        self.dest = self.home/'src-goshcoder-2.git'
        self.saved = self.dest/'policy'
        self.guide_save()
        self.assertEqual((self.saved/'lead').read_text(),'@ollama planner 11434')
        self.assertEqual((self.saved/'coder').read_text(),'@ollama worker 11434')

    def test_guide_cancel_and_back(self):
        self.start_guide()
        self.see(b'Choose a model',b'\r')
        self.see(b'Which local port',b'planner\r')
        self.see(b'planner',b'\x1b')
        self.see(b'Who should plan',b'\x1b')
        self.see(b'> /exit',b'/exit')
        self.see(b'Who should plan',b'\x1b')
        self.see(b'Enter start setup',b'\x1b')
        self.quit()
        self.assertFalse(self.dest.exists())

    def test_guide_reopen_and_multiline_task(self):
        self.start_guide(compact=True)
        self.see(b'Who should write',b'\rplanner\r\r')
        self.see(b'Who should plan',b'\x1b')
        self.see(b'Enter start setup',b'\x1b')
        self.see(b'Who should plan',b'\r')
        self.see(b'planner',b'\r')
        self.see(b'Step 3 of 6',b'\r\r\rworker\r\r')
        self.see(b'Describe the change',b'\r')
        self.see(b'Second line',b'First line\nSecond line')
        self.see(b'Which files',b'\r')
        self.see(b'Second line',b'\x1b')
        self.see(b'Ctrl+S save',b'\rsolution.txt\r\t42\r')
        self.guide_save()
        self.assertEqual((self.saved/'objective').read_text().strip(),'First line\nSecond line')

    def test_guide_matches_and_paste_safety(self):
        self.start_guide()
        self.see(b'What should',b'\rplanner\r\r\rworker\r\r')
        self.see(b'Which files',b'Update the answer\r')
        self.see(b'Matches ',b'\t')
        self.see(b'Paste one ASCII line',b'\x1b[200~solution.txt\necho 1\x1b[201~')
        self.see(b'Ctrl+U clears rejected input',b'\r')
        self.see(b'Which files',b'\x15')
        self.see(b'solution.txt_',b'\x1b[200~solution.txt\x1b[201~')
        self.see(b'Use a test command for multiple files',b' other.txt\r\t')
        self.see(b'Ctrl+S save',b'make test\r')
        self.quit()
        self.assertFalse(self.dest.exists())

    @unittest.skipUnless(sys.platform == 'linux','Linux project sandbox')
    def test_dashboard_enter_only_previews_next_action(self):
        self.import_project()
        self.start()
        for name in ('start', 'step', 'authorize', 'run', 'export'):
            self.see(b'Enter review /'+name.encode())
            before = (self.root/'mission/head')
            old = before.read_bytes() if before.exists() else None
            panel = self.see(b'Ctrl+Y confirm',b'\r')
            self.assertIn(b'Confirm /'+name.encode(),panel)
            if name == 'step':
                self.assertIn(b'Model charges may apply',panel)
            self.see(b'Enter review /'+name.encode(),b'\x1b')
            self.assertEqual(before.read_bytes() if before.exists() else None, old)
            if name == 'export':
                break
            self.see(b'Ctrl+Y confirm',b'\r')
            os.write(self.master,b'\x19')
        self.assertIn(b'merged',self.cli('status'))
        self.quit()

    @unittest.skipUnless(sys.platform == 'linux','Linux installed client profiles')
    def test_guide_refuses_changed_client_on_save(self):
        self.start_guide(('codex','opencode'))
        self.see(b'Which local port', b'\r\r\rlocal/builder\r')
        self.see(b'Review your project', b'18155\rFix it\rsolution.txt\rgit diff --check\r')
        (self.home/'bin/codex').write_bytes(b'#!/bin/sh\nexit 2\n')
        self.see(b'Lead app changed. Press 1 to reselect.', b'\x13')
        self.assertFalse(self.dest.exists())
        self.quit()
