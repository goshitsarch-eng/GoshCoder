"""Repeatable native CLI timings. Includes process launch and child tools."""
import argparse
import hashlib
import json
from pathlib import Path
import resource
import shutil
import statistics
import subprocess as sp
import sys
import time


def run_benchmark(app):
    data = dict(binary_bytes=app.stat().st_size,
                sha256=hashlib.sha256(app.read_bytes()).hexdigest(), milliseconds={})
    root = Path(sp.check_output(['sh', 'tests/fixture.sh'], text=True).strip())

    def sample(*args, expected=0, contains=b''):
        start = time.monotonic_ns()
        result = sp.run([app, *args], cwd=root, capture_output=True, timeout=180)
        elapsed = (time.monotonic_ns() - start) / 1e6
        if result.returncode != expected or contains not in result.stdout:
            raise RuntimeError((args, result.returncode, result.stdout[-250:], result.stderr[-250:]))
        return elapsed

    def profile(name, *args, n=20, **conditions):
        values = [sample(*args, **conditions) for _ in range(n)]
        data['milliseconds'][name] = values
        print(name, n, 'median ms', round(statistics.median(values), 3),
              'max ms', round(max(values), 3), flush=True)

    try:
        # The first invocation is separate. OS caches are intentionally left intact.
        profile('first_launch', '--version', n=1, contains=b'GoshCoder')
        profile('version', '--version', contains=b'GoshCoder')
        profile('help', '--help', contains=b'GoshCoder')
        (root/'policy/coder').write_text('exit 17')
        (root/'policy/requests').write_text('100')
        sample('setup')
        profile('fresh_status', 'status', contains=b'setup')
        sample('step')
        sample('authorize')
        profile('worker_failures', 'run', n=1, expected=1, contains=b'Request budget exhausted')
        data['event_count'] = len(list((root/'mission/events').iterdir()))
        profile('replay_status', 'status', contains=b'100/100')
        sample('cancel')
        sample('run', expected=5)
        sample('archive')

        (root/'policy/coder').write_text("printf '%0262144d\\n' 0; echo benchmark")
        (root/'policy/advisor').write_text('grep -qx benchmark "$1" && echo APPROVE')
        (root/'policy/verify').write_text('grep -qx benchmark "$1"')
        for action in ['setup', 'step', 'authorize', 'run']:
            sample(action)
        profile('diff_256k', 'diff', contains=b'+benchmark')
        profile('transcript_256k', 'transcript', '5', contains=b'benchmark')
        usage = resource.getrusage(resource.RUSAGE_CHILDREN)
        data.update(max_child_kib=usage.ru_maxrss // (1024 if sys.platform == 'darwin' else 1),
                    children_cpu_seconds=round(usage.ru_utime + usage.ru_stime, 3))
        return data
    finally:
        shutil.rmtree(root.parent)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('--app', type=Path, default=Path('goshcoder'))
    parser.add_argument('--json', type=Path)
    options = parser.parse_args()
    result = run_benchmark(options.app.resolve())
    if options.json:
        options.json.write_text(json.dumps(result, indent=2) + '\n')
    print({key: value for key, value in result.items() if key != 'milliseconds'})
