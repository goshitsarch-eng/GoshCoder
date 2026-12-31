"""Measure the dashboard alone, with no agent children or provider calls."""
import fcntl
import os
from pathlib import Path
import pty
import select
import shutil
import statistics
import struct
import subprocess as sp
import termios
import time


def metrics():
    root = Path(sp.check_output(['sh', 'tests/fixture.sh'], text=True).strip())
    app = Path('goshcoder').resolve()
    master, slave = pty.openpty()
    ui = None

    def receive(text):
        data = b''
        start = time.monotonic()
        while time.monotonic() - start < 5:
            if select.select([master], [], [], .1)[0]:
                data += os.read(master, 65536)
                if text in data:
                    return 1000 * (time.monotonic() - start)
        raise TimeoutError('terminal response')

    def sample():
        cpu, rss = sp.check_output(['ps', '-o', 'time=,rss=', '-p', str(ui.pid)],
                                   text=True).split()
        seconds = sum(float(v) * 60**n for n, v in enumerate(reversed(cpu.split(':'))))
        return seconds, int(rss)

    try:
        for cmd in ['setup', 'step', 'authorize', 'run']:
            sp.check_output([app, cmd], cwd=root, timeout=15)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 108, 0, 0))
        ui = sp.Popen([app, 'tui'], cwd=root, stdin=slave, stdout=slave, stderr=slave)
        receive(b'q quit')
        start = time.monotonic()
        cpu1, rss1 = sample()
        time.sleep(10)
        cpu2, rss2 = sample()
        elapsed = time.monotonic() - start
        times = []
        for key in [b'6', b'9', b'1'] * 10:
            os.write(master, key)
            times.append(receive(b'q quit'))
        os.write(master, b'q')
        receive(b'\x1b[?1049l')
        if ui.wait(timeout=3) != 0:
            raise RuntimeError('abnormal dashboard exit')
        print('idle seconds', round(elapsed, 2), 'CPU seconds', round(cpu2 - cpu1, 3),
              'RSS KiB', rss1, rss2, 'navigation median/max ms',
              round(statistics.median(times), 3), round(max(times), 3))
    finally:
        if ui is not None and ui.poll() is None:
            ui.kill()
            ui.wait()
        os.close(master)
        os.close(slave)
        shutil.rmtree(root.parent)


if __name__ == '__main__':
    metrics()
