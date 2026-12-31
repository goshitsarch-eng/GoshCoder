"""Build a private development archive from an already compiled native binary."""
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
         'SECURITY-REVIEW.md', 'CONFIGURATION.md')


def target():
    pair = (platform.system(), platform.machine())
    tag = {('Darwin', 'arm64'): 'macos', ('Linux', 'aarch64'): 'linux'}.get(pair)
    if tag is None or 'target ' + tag not in (ROOT/'foundation.lock').read_text().splitlines():
        raise RuntimeError('Use a matching ARM64 host and Foundation lock target')
    if tag == 'linux' and not Path('/etc/debian_version').read_text().startswith('13.'):
        raise RuntimeError('Only Debian 13 ARM64 has been exercised')
    return 'debian13' if tag == 'linux' else tag


def archive(directory):
    os_name = target()
    version = subprocess.check_output([ROOT/'goshcoder', '--version'], cwd=ROOT,
                                      text=True, timeout=5).strip()
    if version != 'GoshCoder Foundation 0.1.0-dev':
        raise RuntimeError('Unexpected development binary version')
    name = 'goshcoder-foundation-0.1.0-dev-' + os_name + '-arm64'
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
