"""Build an unsigned Debian 13 development package without installing anything."""
import hashlib
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

from dev_archive import FILES, ROOT, target

# Debian supplies bash, coreutils, diffutils and grep as Essential packages.
# curl enables HTTP requests. Perl supplies shasum for pinned programs.
PACKAGE = 'goshcoder'
DOCS = Path('usr/share/doc') / PACKAGE
DATA = Path('usr/share') / PACKAGE
EXECUTABLE = Path('usr/bin') / PACKAGE
MAINTAINER = 'Local GoshCoder build <noreply@localhost.invalid>'
ENV = {'LC_ALL': 'C', 'PATH': '/usr/bin:/bin', 'SOURCE_DATE_EPOCH': '0'}
INTERPRETERS = {
    'amd64': '/lib64/ld-linux-x86-64.so.2',
    'arm64': '/lib/ld-linux-aarch64.so.1',
}


def run(*args, cwd=None):
    return subprocess.check_output(args, text=True, timeout=90, env=ENV, cwd=cwd).strip()


def native_arch():
    host = target()
    if not host.startswith('debian13-'):
        raise RuntimeError('This package requires a native Debian 13 build host')
    arch = run('dpkg', '--print-architecture')
    if arch not in INTERPRETERS or host != 'debian13-' + arch:
        raise RuntimeError('Debian architecture does not match the build host')
    return arch


def check_executable(path, arch, version):
    # Inspect the actual staged binary before executing it. A foreign binary
    # under transparent emulation must not be labelled with the host arch.
    with path.open('rb') as source:
        header = source.read(20)
    machine = {'amd64': 62, 'arm64': 183}[arch]
    if header[:6] != b'\x7fELF\x02\x01' or int.from_bytes(header[18:20], 'little') != machine:
        raise RuntimeError('Expected a native 64-bit Linux ELF executable')
    segments = run('readelf', '--program-headers', '--wide', path)
    if f'[Requesting program interpreter: {INTERPRETERS[arch]}]' not in segments:
        raise RuntimeError('Unexpected native program interpreter')
    if run(path, '--version', cwd=path.parent) != 'GoshCoder ' + version + '-dev':
        raise RuntimeError('Unexpected GoshCoder version')


def stage(root):
    for member in FILES:
        source = ROOT/member
        if not source.is_file() or source.resolve() != source:
            raise RuntimeError('Expected regular package input ' + member)
        if member == PACKAGE:
            path = root/EXECUTABLE
        elif member.startswith('data/') and member.endswith('.json'):
            path = root/DATA/source.name
        else:
            path = root/DOCS/member
        path.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(source, path)
        path.chmod(0o755 if member == PACKAGE else 0o644)
    notices = [root/DOCS/name for name in ('LICENSE', 'NOTICE', 'FOUNDATION-LICENSE')]
    copyright_file = root/DOCS/'copyright'
    copyright_file.write_bytes(b'\n\n'.join(p.read_bytes() for p in notices))
    copyright_file.chmod(0o644)
    # Preserve traversability even when the developer builds with umask 077.
    for directory in [root, *(p for p in root.rglob('*') if p.is_dir())]:
        directory.chmod(0o755)


def metadata(root, version, arch):
    # dpkg-shlibdeps reads the Debian symbols database and needs source metadata.
    source = root.parent/'control'
    source.write_text(f'Source: {PACKAGE}\nMaintainer: {MAINTAINER}\n\n'
                      f'Package: {PACKAGE}\nArchitecture: any\nDescription: Development build\n')
    installed = 0
    sums = []
    for path in sorted(root.rglob('*')):
        if path.is_dir():
            installed += 1
            continue
        installed += (path.stat().st_size + 1023) // 1024
        # dpkg --verify uses this standard package field. The sidecar is SHA-256.
        checksum = hashlib.md5(path.read_bytes(), usedforsecurity=False).hexdigest()
        sums.append(f'{checksum}  {path.relative_to(root)}\n')
    info = root/'DEBIAN'
    info.mkdir()
    info.chmod(0o755)
    line = run('dpkg-shlibdeps', '-O', root/EXECUTABLE, cwd=root.parent.parent)
    prefix = 'shlibs:Depends='
    if not line.startswith(prefix) or '\n' in line or not line[len(prefix):]:
        raise RuntimeError('Could not determine shared library dependencies')
    depends = line[len(prefix):]
    (info/'md5sums').write_text(''.join(sums))
    (info/'control').write_text(
        f'Package: {PACKAGE}\nVersion: {version}~dev\nArchitecture: {arch}\n'
        f'Section: devel\nPriority: optional\nMaintainer: {MAINTAINER}\n'
        f'Installed-Size: {installed}\nDepends: {depends}, git, bubblewrap\n'
        'Suggests: curl, ca-certificates, perl\n'
        'Description: GoshCoder local engineering missions (development preview)\n'
        ' Plan, verify and review changes in isolated Git workspaces.\n'
        ' Running checks requires bubblewrap and unprivileged user namespaces.\n')
    for path in info.iterdir():
        path.chmod(0o644)


def package(directory):
    arch = native_arch()
    version = (ROOT/'VERSION').read_text().strip()
    if not re.fullmatch(r'[0-9]+\.[0-9]+\.[0-9]+', version):
        raise RuntimeError('Invalid version')
    directory = directory.resolve()
    directory.mkdir(parents=True, mode=0o700, exist_ok=True)
    dest = directory/f'{PACKAGE}_{version}~dev_{arch}.deb'
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        root = Path(tmp)/'debian'/PACKAGE
        stage(root)
        check_executable(root/EXECUTABLE, arch, version)
        metadata(root, version, arch)
        path = Path(tmp)/dest.name
        run('dpkg-deb', '--root-owner-group', '--threads-max=1', '-Zxz', '-z6',
            '--build', root, path)
        checksum = path.with_suffix('.deb.sha256')
        checksum.write_text(hashlib.sha256(path.read_bytes()).hexdigest() + '  ' + dest.name + '\n')
        os.replace(path, dest)
        os.replace(checksum, directory/checksum.name)
    return dest


if __name__ == '__main__':
    print(package(ROOT/'build'/'packages'))
