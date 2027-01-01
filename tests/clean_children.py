"""Linux process hygiene check. Run with python3 tests/clean_children.py make local-acceptance."""
import ctypes
import os
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path


def supervise(command):
    if sys.platform != 'linux':
        raise SystemExit('This check requires Linux child subreapers.')
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), 'cannot supervise descendants')
    result = subprocess.run(command)
    # Never reap children of an active test. Only orphans can be left here.
    adopted = Counter()
    deadline = time.monotonic() + 5
    while True:
        try:
            child = os.waitid(os.P_ALL, 0, os.WEXITED | os.WNOHANG | os.WNOWAIT)
        except ChildProcessError:
            break
        if child is None:
            if time.monotonic() >= deadline:
                raise SystemExit('Live descendant five seconds after command exit')
            time.sleep(.01)
            continue
        pid = child.si_pid
        try:
            name = Path('/proc', str(pid), 'comm').read_text().strip()
        except OSError:
            name = 'unknown'
        _, status = os.waitpid(pid, 0)
        adopted[name, os.waitstatus_to_exitcode(status)] += 1
    print('Exit', result.returncode, 'adopted', sum(adopted.values()), dict(adopted))
    return result.returncode or int(bool(adopted))


if __name__ == '__main__':
    raise SystemExit(supervise(sys.argv[1:] or ['make', 'local-acceptance']))
