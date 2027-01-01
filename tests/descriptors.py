"""Exercise descriptor ownership with a pinned local command and actual PTY."""
import fcntl
import hashlib
import json
import os
import platform
import resource
import subprocess
import sys
import tempfile
import termios
import unittest
from pathlib import Path

import clients
import terminal


# Compare only the known test descriptors by inode. The OS may legitimately
# reuse the numbers for unrelated files after exec.
FIXTURE = r"""
import json, os, sys
visible = []
for fd, device, inode in descriptors:
    try:
        item = os.fstat(fd)
    except OSError:
        continue
    if (item.st_dev, item.st_ino) == (device, inode):
        visible.append(fd)

data = sys.stdin.read()
probe = sys.argv[-1] in ('--version', '--help')
with open(log, 'a') as out:
    print(json.dumps([visible, 'probe' if probe else 'dispatch',
                      not data if probe else 'Do not use tools.' in data]), file=out)
if sys.argv[1:] == ['--version']:
    print('codex-cli 1.2.3')
elif sys.argv[1:] == ['exec', '--help']:
    print(flags)
else:
    assert sys.argv[1] == 'exec' and sys.argv[-1] == '-'
    print(json.dumps(dict(type='item.completed', item=dict(type='agent_message', text='42'))))
    print(json.dumps(dict(type='turn.completed')))
"""


@unittest.skipUnless(sys.platform == 'linux', 'Linux bubblewrap probe')
class Diagnostics(unittest.TestCase):
    def test_doctor_reaps_namespace_helper_without_writer_lock(self):
        with tempfile.TemporaryDirectory() as folder:
            check = Path(__file__).with_name('clean_children.py').resolve()
            # Also cover read-only probes run against a busy directory.
            fd = os.open(folder, os.O_RDONLY | os.O_DIRECTORY)
            try:
                fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
                result = subprocess.run([sys.executable, check, terminal.APP, 'doctor'],
                                        cwd=folder, capture_output=True, timeout=12)
                self.assertEqual(result.returncode, 0, (result.stdout, result.stderr))
                self.assertIn(b'Exit 0 adopted 0', result.stdout)
            finally:
                os.close(fd)


class Descriptors(unittest.TestCase):
    resize = terminal.Terminal.resize
    cli = terminal.Terminal.cli
    stop = terminal.Terminal.stop
    see = terminal.Terminal.see
    quit = terminal.Terminal.quit

    def setUp(self):
        terminal.Terminal.setUp(self)
        self.log = self.root.parent/'received'
        self.client = self.root.parent/'fixture'
        self.file = tempfile.TemporaryFile()
        self.addCleanup(self.file.close)
        read_end, write_end = os.pipe()
        self.addCleanup(os.close, write_end)
        self.addCleanup(os.close, read_end)
        self.fds = [self.file.fileno(), write_end, read_end]
        if resource.getrlimit(resource.RLIMIT_NOFILE)[0] > 128:
            high = fcntl.fcntl(self.file.fileno(), fcntl.F_DUPFD, 128)
            self.addCleanup(os.close, high)
            self.fds.append(high)
        info = [(fd, os.fstat(fd).st_dev, os.fstat(fd).st_ino) for fd in self.fds]
        self.client.write_text(f'#!{sys.executable}\ndescriptors = {info!r}\n'
                               f'log = {str(self.log)!r}\nflags = {clients.FLAGS!r}\n' + FIXTURE)
        self.client.chmod(0o700)
        pin = hashlib.sha256(self.client.read_bytes()).hexdigest()
        (self.policy/'codex').write_text(str(self.client.resolve()) + ' ' + pin)
        (self.policy/'coder').write_text('@codex worker')

    def verify(self, mode):
        calls = [json.loads(line) for line in self.log.read_text().splitlines()]
        self.assertEqual(calls, [[[], mode, True]] * (2 if mode == 'probe' else 1))

    def test_probe_with_redirected_input(self):
        result = subprocess.run([terminal.APP, 'clients', 'probe', '--json'], cwd=self.root,
                                pass_fds=self.fds, input=b'unrelated operator input',
                                capture_output=True, timeout=10, check=True)
        self.assertEqual(result.stderr, b'')
        self.assertIn('clients', json.loads(result.stdout))
        self.verify('probe')

    def authorize(self):
        for step in ['setup', 'step', 'authorize']:
            self.cli(step)

    def test_redirected_client_gets_only_the_prompt(self):
        self.authorize()
        with tempfile.TemporaryFile() as output, tempfile.TemporaryFile() as errors:
            subprocess.run([terminal.APP, 'run'], cwd=self.root, pass_fds=self.fds,
                           input=b'other input', stdout=output, stderr=errors,
                           check=True, timeout=20)
            output.seek(0)
            errors.seek(0)
            self.assertIn(b'merged', output.read())
            self.assertEqual(errors.read(), b'')
        self.verify('dispatch')

    def test_tui_controller_and_restoration(self):
        self.authorize()
        previous = termios.tcgetattr(self.slave)
        self.proc = subprocess.Popen([terminal.APP, 'tui'], cwd=self.root,
                                     stdin=self.slave, stdout=self.slave, stderr=self.slave,
                                     pass_fds=self.fds)
        self.addCleanup(self.stop)
        self.see(b'q quit')
        self.see(b'Ctrl+Y confirm', b'/run\r')
        self.see(b'/run    Done', b'\x19')
        self.quit()
        self.assertEqual(termios.tcgetattr(self.slave), previous)
        self.assertIn(b'merged', self.cli('status'))
        self.verify('dispatch')

    def test_closed_standard_streams(self):
        self.authorize()
        subprocess.run(['/bin/sh', '-c', 'exec 0<&- 1>&- 2>&-; exec "$@"',
                        'launcher', terminal.APP, 'run'], cwd=self.root,
                       pass_fds=self.fds, timeout=20, check=True)
        self.assertIn(b'merged', self.cli('status'))
        self.verify('dispatch')

    @unittest.skipUnless(platform.system() == 'Linux', 'Linux project fixture')
    def test_mission_retains_operator_input(self):
        work = self.root.parent/'private'
        result = subprocess.run([terminal.APP, 'mission', work, 'main', '-', 'true',
                                 'echo TASK', 'echo 42', 'solution.txt'],
                                cwd=self.root.parent/'src', pass_fds=self.fds,
                                input=b'Explicit mission text\n', capture_output=True,
                                timeout=10, check=True)
        self.assertIn(b'Private workspace', result.stdout)
        self.assertEqual((work/'policy/objective').read_text(), 'Explicit mission text')


if __name__ == '__main__':
    unittest.main()
