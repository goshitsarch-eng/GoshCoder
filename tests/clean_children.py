"""Linux process hygiene check. Run with python3 tests/clean_children.py make local-acceptance."""
import ctypes
import os
import subprocess
import sys
import time
from collections import Counter
from contextlib import contextmanager
from pathlib import Path


@contextmanager
def collect_after_crash():
    """Only crash tests use this. Their killed controller cannot reap helpers."""
    if sys.platform != 'linux':
        yield
        return
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    previous = ctypes.c_int()
    if prctl(37, ctypes.byref(previous), 0, 0, 0) or prctl(36, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), 'cannot supervise crash fixture')
    try:
        yield
    finally:
        # All explicit children including the concurrent event observer have
        # been joined here. Sandbox helpers can have separate process groups.
        try:
            leftovers = collect()
            if leftovers:
                print('Crash fixture collected', dict(leftovers))
                if any(name not in ('bwrap', 'curl') for name, _ in leftovers):
                    raise AssertionError('unexpected child after controller crash')
        finally:
            if prctl(36, previous.value, 0, 0, 0):
                raise OSError(ctypes.get_errno(), 'cannot restore subreaper state')


def collect():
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
    return adopted


def supervise(command):
    if sys.platform != 'linux':
        raise SystemExit('This check requires Linux child subreapers.')
    libc = ctypes.CDLL(None, use_errno=True)
    if libc.prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        raise OSError(ctypes.get_errno(), 'cannot supervise descendants')
    result = subprocess.run(command)
    # Never reap children of an active test. Only orphans can be left here.
    adopted = collect()
    print('Exit', result.returncode, 'adopted', sum(adopted.values()), dict(adopted))
    return result.returncode or int(bool(adopted))


if __name__ == '__main__':
    raise SystemExit(supervise(sys.argv[1:] or ['make', 'local-acceptance']))
