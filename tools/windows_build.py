"""Build a self-contained x64 Windows client from the pinned Foundation SDK."""
import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import zipfile

from dev_archive import FILES, ROOT

RUNTIME = """core runtime fs_host process process_stream_posix process_stream_windows
pty_posix pty_windows terminal desktop crypto parse task cancellation channel
blocking pool reactor watch resiliency net plugin plugin_sandbox""".split()
LIBS = """bcrypt crypt32 ws2_32 userenv advapi32 iphlpapi user32 ole32 shell32
uuid winhttp ntdll""".split()


def build(cc, output):
    compiler = shutil.which('foundationc')
    if not compiler:
        raise SystemExit('Add the pinned Foundation compiler to PATH.')
    sdk = Path(compiler).resolve().parents[1]
    pin = next(line.split()[1] for line in (ROOT/'foundation.package').read_text().splitlines()
               if line.startswith('sdk '))
    if subprocess.check_output([compiler, '--version'], text=True).strip() != 'foundationc '+pin:
        raise SystemExit('Use Foundation '+pin)
    if subprocess.check_output([cc, '-dumpmachine'], text=True).strip() != 'x86_64-w64-mingw32':
        raise SystemExit('Use the 64-bit MinGW-w64 compiler.')
    output.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=output.parent) as work:
        stage = Path(work)
        for entry in ('src', 'unit'):
            shutil.copytree(ROOT/entry, stage/entry)
        for entry in ('foundation.package', 'native_windows.c'):
            shutil.copyfile(ROOT/entry, stage/entry)
        lock = (ROOT/'foundation.lock').read_text()
        (stage/'foundation.lock').write_bytes(lock.replace('target linux', 'target windows').encode())
        for args in (['check', '.'], ['emit-c', '.', '-o', 'app.c']):
            subprocess.run([compiler, *args, '--target', 'windows'], cwd=stage, check=True)
        flags = [cc, '-std=c11', '-O1', '-fno-strict-aliasing', '-D_WIN32_WINNT=0x0A00',
                 '-I'+str(sdk/'runtime/include')]
        # Match the SDK's static link model. Pull only required runtime objects.
        ar = subprocess.check_output([cc, '-print-prog-name=ar'], text=True).strip()
        subprocess.run([*flags, '-c', *(str(sdk/'runtime/src'/(part+'.c')) for part in RUNTIME)],
                       cwd=stage, check=True)
        subprocess.run([ar, 'rcs', 'runtime.a', *(part+'.o' for part in RUNTIME)],
                       cwd=stage, check=True)
        # Use the wide CRT entry point in native_windows.c. Foundation's
        # generated main receives the resulting UTF-8 argument vector.
        subprocess.run([*flags, '-municode', '-Dmain=gc_foundation_main',
                        'app.c', 'native_windows.c', 'runtime.a',
                        '-o', 'goshcoder.exe', '-static', '-s', '-Wl,--no-insert-timestamp',
                        *('-l'+lib for lib in LIBS)], cwd=stage, check=True)
        os.replace(stage/'goshcoder.exe', output)


def package(app, dest):
    name = 'goshcoder-' + (ROOT/'VERSION').read_text().strip() + '-dev-windows-amd64'
    dest.mkdir(parents=True, exist_ok=True)
    result = dest/(name+'.zip')
    with tempfile.TemporaryDirectory(dir=dest) as work:
        archive = Path(work)/result.name
        with zipfile.ZipFile(archive, 'w') as z:
            for member in FILES:
                source = app if member == 'goshcoder' else ROOT/member
                if source.is_symlink() or not source.is_file():
                    raise ValueError(member)
                entry = zipfile.ZipInfo(name+'/'+('goshcoder.exe' if member == 'goshcoder' else member))
                entry.create_system = 0
                entry.external_attr = 0x20
                z.writestr(entry, source.read_bytes(), compress_type=zipfile.ZIP_DEFLATED)
        with zipfile.ZipFile(archive) as z:
            if z.testzip() or z.read(name+'/goshcoder.exe') != app.read_bytes():
                raise ValueError('Invalid Windows archive')
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        checksum = archive.with_suffix('.zip.sha256')
        checksum.write_bytes((digest+'  '+result.name+'\n').encode())
        os.replace(archive, result)
        os.replace(checksum, dest/checksum.name)
    return result


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--package', action='store_true')
    parser.add_argument('--out', type=Path, default=ROOT/'build')
    parser.add_argument('--cc', default=os.getenv('MINGW_CC', 'gcc' if os.name == 'nt'
                                                 else 'x86_64-w64-mingw32-gcc-posix'))
    args = parser.parse_args()
    app = args.out.resolve()/'windows/goshcoder.exe'
    build(args.cc, app)
    print(package(app, args.out.resolve()/'packages') if args.package else app)
