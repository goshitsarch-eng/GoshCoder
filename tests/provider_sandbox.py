"""Linux network-isolated HTTP contract fixture. No real service is reachable."""
import ctypes
import os
import subprocess
import time

import integration


def _collect(group):
    # The outer bubblewrap here belongs to the test, outside the controller's
    # subreaper. Its namespace helper may exit after the main process.
    deadline = time.monotonic() + 2
    while True:
        try:
            pid, _ = os.waitpid(-group, os.WNOHANG)
        except ChildProcessError:
            return
        if not pid:
            if time.monotonic() >= deadline:
                raise RuntimeError('Provider fixture left a live sandbox child')
            time.sleep(0.002)


def call(case, action, ok, env):
    command = ['/usr/bin/bwrap', '--unshare-all', '--die-with-parent', '--ro-bind',
               '/usr', '/usr', '--symlink', 'usr/bin', '/bin', '--symlink', 'usr/lib',
               '/lib', '--symlink', 'usr/lib64', '/lib64', '--proc', '/proc', '--dev',
               '/dev', '--tmpfs', '/tmp', '--bind', case.tmp, '/case', '--ro-bind',
               integration.APP, '/goshcoder', '--ro-bind', case.tmp/'fake', '/usr/bin/curl',
               '--chdir', '/case/work', '--', '/goshcoder', action]
    # Preserve any outer test runner's subreaper setting. Use a separate group
    # so the wait below can never consume another fixture's process handle.
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    previous = ctypes.c_int()
    get_subreaper, set_subreaper = 37, 36
    if prctl(get_subreaper, ctypes.byref(previous), 0, 0, 0) or prctl(set_subreaper, 1, 0, 0, 0):
        raise OSError(ctypes.get_errno(), 'Cannot supervise sandbox helpers')
    child = None
    try:
        with subprocess.Popen(command, env=env, process_group=0, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as child:
            try:
                out, err = child.communicate(timeout=15)
            except BaseException:
                child.kill()
                raise
    finally:
        try:
            if child is not None:
                _collect(child.pid)
        finally:
            if prctl(set_subreaper, previous.value, 0, 0, 0):
                raise OSError(ctypes.get_errno(), 'Cannot restore child supervision')
    case.assertNotIn('private-sentinel', out + err)
    case.assertGreaterEqual(child.returncode, 0)
    case.assertEqual(child.returncode == 0, ok, (action, out, err))
    return out
