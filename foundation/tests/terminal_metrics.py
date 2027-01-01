"""Measure the dashboard alone, with no agent children or provider calls."""
import fcntl
import json
import sys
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
        if sys.platform == 'linux':
            # /proc reports user and system CPU in clock ticks. ps time on
            # Linux rounds down to a whole second, obscuring small idle loads.
            stat = (Path('/proc')/str(ui.pid)/'stat').read_text().rsplit(')', 1)[1].split()
            seconds = (int(stat[11]) + int(stat[12])) / os.sysconf('SC_CLK_TCK')
            rss_kib = int(stat[21]) * os.sysconf('SC_PAGE_SIZE') // 1024
            return seconds, rss_kib
        cpu, rss = sp.check_output(['ps', '-o', 'time=,rss=', '-p', str(ui.pid)],
                                   text=True).split()
        seconds = sum(float(v) * 60**n for n, v in enumerate(reversed(cpu.split(':'))))
        return seconds, int(rss)

    try:
        for cmd in ['setup', 'step', 'authorize', 'run']:
            sp.check_output([app, cmd], cwd=root, timeout=15)
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', 32, 108, 0, 0))
        opened = time.monotonic()
        ui = sp.Popen([app, 'tui'], cwd=root, stdin=slave, stdout=slave, stderr=slave)
        receive(b'q quit')
        startup_ms = (time.monotonic() - opened) * 1000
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
        print(json.dumps(dict(startup_ms=startup_ms, idle_seconds=elapsed,
                              cpu_seconds=cpu2 - cpu1, rss_kib=[rss1, rss2],
                              navigation_ms=times, median_ms=statistics.median(times),
                              max_ms=max(times))))
    finally:
        if ui is not None and ui.poll() is None:
            ui.kill()
            ui.wait()
        os.close(master)
        os.close(slave)
        shutil.rmtree(root.parent)


if __name__ == '__main__':
    metrics()
