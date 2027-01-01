"""Check exact package contents, repeatability, executable mode and private upgrade."""
import hashlib
import os
import re
from pathlib import Path
import subprocess as sp
import sys
import tarfile
import tempfile
import unittest

import terminal

sys.path.insert(0, str(Path(__file__).resolve().parents[1]/'tools'))
from dev_archive import archive, FILES, ROOT


def check_manual(root):
    # Check what an operator gets after extraction, independently of FILES.
    total = 0
    for page in root.rglob('*.md'):
        for link in re.findall(r'\]\(([^)]+)\)', page.read_text()):
            if '://' in link or link.startswith('mailto:'):
                continue
            name, _, anchor = link.partition('#')
            target = (page.parent / name).resolve() if name else page
            if not target.is_relative_to(root) or not target.is_file():
                raise RuntimeError(f'Broken link in {page.name}: {link}')
            if anchor:
                headings = re.findall(r'^#+ (.+)', target.read_text(), re.M)
                ids = [re.sub(r'[^a-z0-9 -]', '', h.lower()).strip().replace(' ', '-')
                       for h in headings]
                if anchor not in ids:
                    raise RuntimeError(f'Missing section in {page.name}: {link}')
            total += 1
    print('Checked', total, 'local links in the extracted manual')


def check():
    with tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp)
        first, second = [archive(dest/name) for name in ('a', 'b')]
        if first.read_bytes() != second.read_bytes():
            raise RuntimeError('archive bytes differ')
        digest = hashlib.sha256(first.read_bytes()).hexdigest()
        if Path(str(first)+'.sha256').read_text() != f'{digest}  {first.name}\n':
            raise RuntimeError('wrong checksum')
        folder = first.name.removesuffix('.tar.gz')
        with tarfile.open(first) as tar:
            if tar.getnames() != [folder+'/'+n for n in FILES]:
                raise RuntimeError('unexpected archive inventory')
            for f in tar.getmembers():
                if not f.isfile() or f.uid or f.gid or f.mtime:
                    raise RuntimeError('unexpected archive metadata')
            tar.extractall(dest, filter='data')
        check_manual((dest/folder).resolve())
        exe = dest/folder/'goshcoder'
        for name in FILES:
            if (dest/folder/name).read_bytes() != (ROOT/name).read_bytes():
                raise RuntimeError('archive changed ' + name)
        if not os.access(exe, os.X_OK):
            raise RuntimeError('archive did not preserve executable mode')
        if not sp.check_output([exe,'--help'], cwd=dest, timeout=5).startswith(b'GoshCoder'):
            raise RuntimeError('installed executable failed')
        sp.run([sys.executable, 'tests/install.py', str(exe), str(exe)],
               cwd=ROOT, check=True, timeout=90)
        # Run the real PTY suite from a directory separate from the checkout.
        terminal.APP = exe
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(terminal.Terminal)
        if not unittest.TextTestRunner().run(suite).wasSuccessful():
            raise RuntimeError('packaged terminal failed')
        print('PASS', first.name, digest)


if __name__ == '__main__':
    check()
