"""Alternate warm launches of both version commands with empty home directories."""
import pathlib
import statistics
import subprocess
import sys
import tempfile
import time

paths=[pathlib.Path(sys.argv[1]).resolve(),pathlib.Path('goshcoder').resolve()]
samples=[[],[]]
with tempfile.TemporaryDirectory() as home:
    env={'HOME':home,'PATH':'/usr/bin:/bin','GOSHCODER_AGENT_DIR':home+'/agent'}
    for i in range(31):
        for index in (i%2,1-i%2):
            start=time.monotonic_ns()
            data=subprocess.check_output([paths[index],'--version'],env=env,cwd=home,timeout=8)
            ms=(time.monotonic_ns()-start)/1e6
            if i: samples[index].append(ms)
            else: print(data.decode().splitlines()[0])
for app,times in zip(paths,samples):
    print(app.stat().st_size,'bytes',len(times),'samples',round(statistics.median(times),3),
          'ms median',round(max(times),3),'ms max')
