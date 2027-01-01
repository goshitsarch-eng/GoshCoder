"""Build and exercise the native Debian package under an unprivileged prefix."""
import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'tools'))
import debian_package as deb
from package import check_manual


class DebianPackage(unittest.TestCase):
    def test_refuse_foreign_and_non_elf_inputs(self):
        binary = deb.ROOT/'goshcoder'
        other = 'arm64' if deb.native_arch() == 'amd64' else 'amd64'
        with self.assertRaisesRegex(RuntimeError, 'native 64-bit'):
            deb.check_executable(binary, other, '0')
        with self.assertRaisesRegex(RuntimeError, 'native 64-bit'):
            deb.check_executable(deb.ROOT/'VERSION', deb.native_arch(), '0')
        with self.assertRaisesRegex(RuntimeError, 'version'):
            deb.check_executable(binary, deb.native_arch(), '0')

    def test_package_and_private_install(self):
        with tempfile.TemporaryDirectory(prefix='debian build ') as work:
            folder = Path(work)
            previous = os.umask(0o077)
            try:
                first = deb.package(folder/'first')
                os.umask(0o022)
                second = deb.package(folder/'second')
            finally:
                os.umask(previous)
            digest = hashlib.sha256(first.read_bytes()).hexdigest()
            self.assertEqual(digest, hashlib.sha256(second.read_bytes()).hexdigest())
            self.assertEqual(first.with_suffix('.deb.sha256').read_text(),
                             f'{digest}  {first.name}\n')
            version = (deb.ROOT/'VERSION').read_text().strip()
            self.assertEqual(first.name, f'goshcoder_{version}~dev_{deb.native_arch()}.deb')
            self.assertEqual(deb.run('dpkg-deb', '-f', first, 'Package'), 'goshcoder')
            self.assertEqual(deb.run('dpkg-deb', '-f', first, 'Version'), version + '~dev')
            self.assertEqual(deb.run('dpkg-deb', '-f', first, 'Architecture'), deb.native_arch())
            depends = deb.run('dpkg-deb', '-f', first, 'Depends')
            self.assertRegex(depends, r'libc6 \(>= [0-9.]+\)')
            self.assertIn('git', depends.split(', '))
            self.assertIn('bubblewrap', depends.split(', '))
            self.assertNotIn('python', depends)
            self.assertNotIn('foundation', depends)
            self.check_members(first)
            prefix = folder/'unpacked'
            control = folder/'metadata'
            deb.run('dpkg-deb', '--extract', first, prefix)
            check_manual(prefix.resolve())
            deb.run('dpkg-deb', '--control', first, control)
            self.assertEqual({p.name for p in control.iterdir()}, {'control', 'md5sums'})
            deb.run('md5sum', '--strict', '--check', control/'md5sums', cwd=prefix)
            exe = prefix/'usr/bin/goshcoder'
            self.assertEqual(exe.read_bytes(), (deb.ROOT/'goshcoder').read_bytes())
            self.assertEqual(deb.run(exe, '--version', cwd=folder), 'GoshCoder ' + version + '-dev')
            self.assertIn('linux-bubblewrap', deb.run(exe, 'doctor', cwd=folder))
            catalog = deb.run(exe, 'catalog', prefix/'usr/share/goshcoder', 'openai',
                              'gpt-4o', cwd=folder)
            self.assertEqual(json.loads(catalog)['id'], 'gpt-4o')
            subprocess.run([sys.executable, 'tests/install.py', exe, exe],
                           cwd=deb.ROOT, check=True, timeout=90,
                           env={'PATH': '/usr/bin:/bin', 'HOME': str(folder), 'LC_ALL': 'C'})
            print('PASS', first.name, digest, depends)

    def check_members(self, path):
        files = {'usr/share/doc/goshcoder/copyright'}
        for member in deb.FILES:
            if member == 'goshcoder':
                files.add('usr/bin/goshcoder')
            elif member.startswith('data/') and member.endswith('.json'):
                files.add('usr/share/goshcoder/' + Path(member).name)
            else:
                files.add('usr/share/doc/goshcoder/' + member)
        payload = subprocess.check_output(['dpkg-deb', '--fsys-tarfile', path], timeout=30)
        with tarfile.open(fileobj=io.BytesIO(payload)) as archive:
            for item in archive:
                self.assertEqual((item.uid, item.gid, item.mtime), (0, 0, 0))
                name = item.name.removeprefix('./')
                self.assertEqual(item.mode, 0o755 if item.isdir() or name == 'usr/bin/goshcoder'
                                 else 0o644)
                if item.isdir():
                    continue
                self.assertTrue(item.isfile())
                self.assertIn(name, files)
                files.remove(name)
        self.assertFalse(files)


if __name__ == '__main__':
    unittest.main()
