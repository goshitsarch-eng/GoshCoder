"""Round-trip prior missions without granting fresh authority."""
import json
import pathlib
import shutil
import subprocess as sp
import unittest

APP = pathlib.Path('goshcoder').resolve()


class Archives(unittest.TestCase):
    def setUp(self):
        self.cwd = pathlib.Path(sp.check_output(['sh', 'tests/fixture.sh'], text=True).strip())
        self.addCleanup(shutil.rmtree, self.cwd.parent)

    def cmd(self, *args, code=0):
        proc = sp.run([APP, *args], cwd=self.cwd, capture_output=True, text=True, timeout=30)
        self.assertEqual(proc.returncode, code, (args, proc.stdout, proc.stderr))
        return proc.stdout.strip()

    def complete(self):
        for action in ['setup', 'step', 'authorize', 'run']:
            self.cmd(action)
        summary = json.loads(self.cmd('report'))
        self.assertEqual(summary['phase'], 'merged')
        self.assertTrue(summary['approval'])
        self.cmd('archive')
        return summary

    def test_restore_and_inspection(self):
        summary = self.complete()
        key = summary['mission']
        self.assertIn(key, self.cmd('sessions'))
        self.assertEqual(summary, json.loads(self.cmd('session', key)))
        self.assertIn('42', self.cmd('session', key, 'transcript', '5'))
        self.assertIn('exit=0', self.cmd('session', key, 'verify'))
        self.cmd('session', key, 'transcript', '../1', code=2)
        self.cmd('session', '../mission', code=4)
        self.cmd('restore', key)
        self.assertEqual(json.loads(self.cmd('report')), summary)
        self.cmd('run')
        self.assertEqual(json.loads(self.cmd('report')), summary)
        self.assertEqual(self.cmd('sessions'), '')

    def test_refuse_overwrite_or_changed_policy(self):
        summary = self.complete()
        key = summary['mission']
        (self.cwd/'policy'/'requests').write_text('5')
        self.cmd('restore', key, code=6)
        self.cmd('setup')
        self.cmd('restore', key, code=1)
        self.assertEqual(summary, json.loads(self.cmd('session', key)))

    def test_evidence_required_for_restoration(self):
        key = self.complete()['mission']
        archive = self.cwd/'archive'/key
        for name in ('objective', 'test', 'review', 'source'):
            record = archive/name
            saved = record.read_bytes()
            record.write_bytes(saved+b'altered')
            self.cmd('restore', key, code=4)
            self.assertFalse((self.cwd/'mission').exists())
            record.write_bytes(saved)
        self.cmd('restore', key)

    def test_portable_record(self):
        import base64
        import hashlib
        key = self.complete()['mission']
        archive = self.cmd('session', key, '--jsonl')
        rows = [json.loads(line) for line in archive.splitlines()]
        self.assertEqual(rows[0]['mission'], key)
        parts = {row['file']: row for row in rows[1:-1]}
        for row in parts.values():
            digest = hashlib.sha256(row['content'].encode()).digest()
            self.assertEqual(base64.urlsafe_b64encode(digest).decode().rstrip('='), row['digest'])
        self.assertIn('42', parts['output-5']['content'])
        self.assertIn('APPROVE', parts['review']['content'])
        self.assertEqual(rows[-1]['end'], parts['events/14']['content'].splitlines()[1])
        self.assertEqual(rows[-1]['events'], 14)
        self.assertTrue(all('policy/' not in key for key in parts))
        self.cmd('restore', key)
        self.assertEqual(archive, self.cmd('report', '--jsonl'))
        self.cmd('archive')
        self.cmd('setup')
        self.cmd('report', '--jsonl', code=1)

    def test_refuse_corrupt_journal(self):
        key = self.complete()['mission']
        (self.cwd/'archive'/key/'events'/'2').write_text('corrupt')
        self.cmd('session', key, code=4)
        self.cmd('restore', key, code=4)
        self.assertFalse((self.cwd/'mission').exists())


if __name__ == '__main__':
    unittest.main(verbosity=2)
