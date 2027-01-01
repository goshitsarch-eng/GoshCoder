"""Exercise generated Seatbelt policy and Git listing validation on any SDK host.
The native integration test runs only on macOS. No sandbox emulation.
"""
import os
from pathlib import Path
import platform
import re
import shlex
import subprocess
import tempfile
import unittest

APP = Path('goshcoder').resolve()


class ApplePolicy(unittest.TestCase):
    def test_generated_profile_and_tree(self):
        # Compile the production pure functions with a fixture supplying Git output.
        source = Path('src/apple.fn').read_text()
        functions = source[source.index('fn appleProfile('):source.index('fn appleProject(')]
        code = r'''
import std.map
import std.split
import std.text

struct outcome {
    code i32
    body String
}

fn execute(program String, args [String], deadline u64) outcome {
    if program != "/usr/bin/git" || deadline == 0 || len(args) != 6 {
        return outcome { code = 1 body = "" }
    }
    outcome { code = 0 body = text.Copy(args[5]) }
}
''' + functions + r'''
fn main() i32 {
    print(appleProfile())
    const ok = "040000 tree id\td\n100644 blob id\td/a\n100755 blob id\td/tool\n"
    if !appleTree(ok) return 1
    for extra in ["100644 blob id\td/A", "040000 tree id\tD", "120000 blob id\tlink",
        "160000 commit id\tsub", "100644 blob id\t\"quoted\"", "bad"] {
        if appleTree(ok + extra + "\n") return 2
    }
    0
}
'''
        with tempfile.TemporaryDirectory() as work:
            fixture = Path(work)/'profile.fn'
            fixture.write_text(code)
            result = subprocess.run(['foundationc', 'run', fixture], cwd=work,
                                    capture_output=True, text=True, timeout=120)
        self.assertEqual(result.returncode, 0, result.stderr)
        profile = result.stdout.strip()
        self.assertTrue(profile.startswith('(version 1) (deny default)'))
        self.assertEqual(profile.count('('), profile.count(')'))
        self.assertEqual(profile.count('(param "SNAPSHOT")'), 1)
        self.assertEqual(re.findall(r'\(allow ([^ )]+)', profile), [
            'process-fork', 'process-exec', 'file-read*', 'file-write-data',
            'file-read-metadata'])
        self.assertIn('(allow file-write-data (literal "/dev/null"))', profile)
        execute = profile.split('(allow process-exec', 1)[1].split('(allow file-read*', 1)[0]
        self.assertNotIn('subpath', execute)
        self.assertEqual(set(re.findall(r'\(literal "([^"]+)"\)', execute)), {
            '/bin/bash', '/bin/cat', '/bin/sleep', '/usr/bin/grep', '/usr/bin/diff',
            '/usr/bin/wc', '/usr/bin/sort', '/usr/bin/tr', '/usr/bin/sed', '/usr/bin/awk',
            '/usr/bin/head', '/usr/bin/tail'})
        self.assertEqual(set(re.findall(r'\(subpath "([^"]+)"\)', profile)), {
            '/usr/lib', '/System/Library', '/System/Volumes/Preboot/Cryptexes/OS/usr/lib'})


@unittest.skipUnless(platform.system() == 'Darwin', 'requires native macOS Seatbelt')
class AppleMission(unittest.TestCase):
    def test_consent_and_read_only_checkout(self):
        with tempfile.TemporaryDirectory() as folder:
            repo = Path(folder).resolve()/'repo'
            repo.mkdir()
            work = repo.parent/'private'
            (repo/'answer.txt').write_text('1')
            for args in [['init', '-qb', 'main'], ['add', 'answer.txt'],
                         ['-c', 'user.name=Test', '-c', 'user.email=t@example.invalid',
                          'commit', '-qm', 'fixture']]:
                subprocess.run(['/usr/bin/git', '-c', 'maintenance.auto=false', *args], cwd=repo, check=True)
            lead = """if grep -q 'Actual Git diff' "$1"; then echo APPROVE
                      else echo 'TASK Replace the value with 42.'; fi"""
            coder = """echo '{"answer.txt":"42"}'"""
            outside = repo/'forbidden'
            outside.write_text('outside marker')
            descriptor = outside.open('rb')
            self.addCleanup(descriptor.close)
            check = """
                test -z "${GIT_INDEX_FILE:-}${GOSH_TEST_SECRET:-}"
                if cat %s >/dev/null 2>&1; then exit 3; fi
                if (cat <&%d) >/dev/null 2>&1; then exit 5; fi
                if (echo bad > touched) 2>/dev/null; then exit 4; fi
                grep -qx 42 answer.txt
            """ % (shlex.quote(str(outside)), descriptor.fileno())
            subprocess.run([APP, 'mission', work, 'main', 'Fix answer', check,
                            lead, coder, 'answer.txt'], cwd=repo, check=True, timeout=20)
            consent = work/'policy/apple-project'
            for value in [None, 'yes', 'experimental-v1']:
                if value is not None:
                    consent.write_text(value)
                run = subprocess.run([APP, 'setup'], cwd=work, timeout=20)
                self.assertEqual(run.returncode, 0 if value == 'experimental-v1' else 1)
            consent.write_text('experimental-v1\n')
            self.assertEqual(subprocess.run([APP, 'step'], cwd=work, timeout=20).returncode, 6)
            consent.write_text('experimental-v1')
            for command in ['step', 'authorize', 'run']:
                subprocess.run([APP, command], cwd=work, check=True, timeout=45,
                               pass_fds=(descriptor.fileno(),), env={**os.environ, 'GOSH_TEST_SECRET': 'must not appear'})
            changed = subprocess.check_output(['/usr/bin/git', 'show', 'main:answer.txt'], cwd=work)
            self.assertEqual(changed, b'42')
            self.assertEqual((repo/'answer.txt').read_text(), '1')


if __name__ == '__main__':
    unittest.main()
