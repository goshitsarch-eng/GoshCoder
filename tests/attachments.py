"""Operator-supplied documents enter project prompts only by explicit consent."""
import base64
import fcntl
import hashlib
import os
import platform
import subprocess
import unittest

import discovery


@unittest.skipUnless(platform.system() == 'Linux', 'requires project workspaces')
class Attachments(unittest.TestCase):
    git = discovery.Discovery.git
    cli = discovery.Discovery.cli

    def setUp(self):
        discovery.Discovery.setUp(self)
        self.store = self.work/'policy/attachments'
        self.source = self.repo/'outside document.md'
        self.source.write_text('Use forty-two.\n"reference"\t日本語\n')
        self.source.chmod(0o644)

    def pipe(self, name, body, code=0):
        result = subprocess.run([discovery.APP, 'attach', name], cwd=self.work,
                                input=body, capture_output=True, timeout=15)
        self.assertEqual(result.returncode, code, (name, result.stdout, result.stderr))

    def test_closed_snapshot_and_plan(self):
        self.cli('discover', 'clear')
        signed = hashlib.sha256(self.source.read_bytes()).digest()
        digest = base64.urlsafe_b64encode(signed).decode().rstrip('=')
        self.assertIn(digest, self.cli('attach', 'rules.md', self.source))
        self.pipe('other.md', b'Additional notes')
        self.assertEqual(self.store.stat().st_mode & 0o777, 0o600)
        self.source.write_text('edited after attach')
        self.cli('setup')
        self.pipe('late', b'not allowed', code=1)
        self.cli('step')
        plan = self.cli('plan')
        for item in ['rules.md', 'other.md', digest]:
            self.assertIn(item, plan)
        self.assertNotIn('Use forty-two', plan)
        self.cli('authorize')
        self.cli('run')
        self.assertEqual(self.git('show', 'main:'+discovery.FILE, cwd=self.work), '42')
        for event in (2, 5, 9):
            prompt = (self.work/f'mission/input-{event}').read_text()
            for item in ['UNTRUSTED DOCUMENTS', 'Use forty-two', '日本語', 'Additional notes']:
                self.assertIn(item, prompt)
            for item in ['edited after attach', str(self.source), 'Keep the public API.']:
                self.assertNotIn(item, prompt)

    def test_rejected_data_and_limits(self):
        for name in ['../escape', 'two names', '.env', 'a'*65]:
            self.pipe(name, b'text', code=2)
        for body in [b'', b' \n', b'bad\x00', b'\xff', b'\x1b', b'a'*32769]:
            self.pipe('bad', body, code=1)
        self.assertFalse(self.store.exists())
        self.pipe('good', b'a'*32768)
        before = self.store.read_bytes()
        self.pipe('GOOD', b'another', code=1)
        self.pipe('big', b'a'*32768, code=1)
        self.assertEqual(self.store.read_bytes(), before)
        for i in range(7):
            self.pipe(str(i), b'small')
        self.pipe('ninth', b'last', code=1)

    def test_permissions_paths_and_lock(self):
        self.cli('attach', 'doc', 'relative', code=1)
        self.cli('attach', 'doc', self.context, code=1)
        link = self.repo/'link'
        link.symlink_to(self.source)
        self.cli('attach', 'doc', link, code=1)
        self.source.chmod(0o666)
        self.cli('attach', 'doc', self.source, code=1)
        self.source.chmod(0o600)
        os.link(self.source, self.repo/'alias')
        self.cli('attach', 'doc', self.source, code=1)
        handle = os.open(self.work, os.O_RDONLY)
        try:
            fcntl.flock(handle, fcntl.LOCK_EX)
            self.pipe('locked', b'doc', code=3)
        finally:
            os.close(handle)
        self.assertFalse(self.store.exists())
        self.store.symlink_to(self.source)
        self.pipe('doc', b'data', code=1)
        self.assertTrue(self.store.is_symlink())

    def test_tamper_and_policy_binding(self):
        self.pipe('a', b'one')
        self.store.chmod(0o644)
        self.pipe('b', b'two', code=1)
        self.store.chmod(0o600)
        original = self.store.read_bytes()
        self.store.write_bytes(original.replace(b'one', b'two'))
        self.pipe('c', b'three', code=1)
        self.store.write_bytes(original)
        self.cli('setup')
        self.store.write_bytes(b'b' + original[1:])
        self.cli('step', code=6)
        self.assertFalse((self.work/'mission/input-2').exists())


if __name__ == '__main__':
    unittest.main()
