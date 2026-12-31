"""Local fixture timings, including process launch and child tools."""
from pathlib import Path
import resource, shutil, statistics, subprocess as sp, time
app=Path('goshcoder').resolve()
root=Path(sp.check_output(['sh','tests/fixture.sh'],text=True).strip())
def sample(cmd,expected=0):
    start=time.monotonic()
    result=sp.run([app,cmd],cwd=root,capture_output=True,timeout=180)
    assert result.returncode==expected,(result.stdout[-250:],result.stderr[-250:])
    return (time.monotonic()-start)*1000
def profile(cmd,n):
    values=[sample(cmd) for _ in range(n)]
    print(cmd,n,'median ms',round(statistics.median(values),2),'max ms',round(max(values),2),flush=True)
try:
    (root/'policy/coder').write_text('exit 17')
    (root/'policy/requests').write_text('100')
    sample('setup')
    profile('status',20)
    sample('step')
    sample('authorize')
    print('99 worker failures ms',round(sample('run',1),2))
    print('event count',len(list((root/'mission/events').iterdir())))
    profile('status',20)
    print('max child RSS (Darwin bytes)',resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)
finally:
    shutil.rmtree(root.parent)
