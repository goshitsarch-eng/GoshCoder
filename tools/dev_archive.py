"""Build a release archive from an already compiled native binary."""
import gzip
import hashlib
import io
import os
from pathlib import Path
import platform
import subprocess
import tarfile
import tempfile

ROOT = Path(__file__).resolve().parents[1]
FILES = ('goshcoder', 'LICENSE', 'NOTICE', 'FOUNDATION-LICENSE', 'INSTALL.md',
         'SECURITY-REVIEW.md', 'CONFIGURATION.md', 'PROVIDERS.md',
         'README.md', 'ARCHITECTURE.md', 'CONTRIBUTING.md', 'CHANGELOG.md',
         'SECURITY.md', 'VERIFICATION.md', 'docs/guide.md', 'docs/reference.md', 'docs/discovery.md',
         'docs/screenshots/checkout.png', 'docs/screenshots/guide-start.png',
         'docs/screenshots/guide-key.png', 'docs/screenshots/project-draft.png', 'docs/screenshots/archive-transcript.png',
         'docs/screenshots/amend.png', 'docs/screenshots/progress.png',
         'docs/screenshots/diff.png', 'docs/screenshots/live-overview.png',
         'docs/screenshots/advanced.png', 'docs/screenshots/decision.png',
         'docs/screenshots/extension.png',
         'docs/screenshots/editor.png', 'data/catalog.json', 'data/catalog_extra.json',
         'data/catalog_overrides.json', 'data/catalog_retired.json', 'data/catalog_sources.md')


def target():
    arch = {'arm64': 'arm64', 'aarch64': 'arm64', 'x86_64': 'amd64'}.get(platform.machine())
    tag = {'Darwin': 'macos', 'Linux': 'debian13'}.get(platform.system())
    if not tag or not arch:
        raise RuntimeError('Use a native ARM64 or x86-64 build host')
    if tag == 'debian13' and not Path('/etc/debian_version').read_text().startswith('13.'):
        raise RuntimeError('Linux packages require a Debian 13 build host')
    return tag + '-' + arch


def archive(directory):
    os_name = target()
    version = subprocess.check_output([ROOT/'goshcoder', '--version'], cwd=ROOT,
                                      text=True, timeout=5).strip()
    release = (ROOT/'VERSION').read_text().strip()
    if version != 'GoshCoder ' + release:
        raise RuntimeError('Unexpected GoshCoder version')
    name = 'goshcoder-' + release + '-' + os_name
    dest = directory / (name + '.tar.gz')
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=directory) as staging:
        path = Path(staging)/dest.name
        with path.open('wb') as raw, gzip.GzipFile(filename='', fileobj=raw, mode='wb',
                                                    mtime=0) as stream:
            with tarfile.open(fileobj=stream, mode='w', format=tarfile.USTAR_FORMAT) as tar:
                for member in FILES:
                    source = ROOT/member
                    if source.is_symlink() or not source.is_file():
                        raise RuntimeError('Missing regular file ' + member)
                    data = source.read_bytes()
                    info = tarfile.TarInfo(name + '/' + member)
                    info.size = len(data)
                    info.mode = 0o755 if member == 'goshcoder' else 0o644
                    tar.addfile(info, io.BytesIO(data))
        checksum = path.with_suffix('.gz.sha256')
        checksum.write_text(hashlib.sha256(path.read_bytes()).hexdigest() + '  ' + dest.name + '\n')
        os.replace(path, dest)
        os.replace(checksum, directory/checksum.name)
    return dest


if __name__ == '__main__':
    print(archive(ROOT/'build'/'packages').name)
