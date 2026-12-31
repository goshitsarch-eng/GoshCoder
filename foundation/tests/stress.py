"""Parallel repositories, repeated CLI restarts and large proposals."""
import concurrent.futures as cf
import pathlib, subprocess as sp, time, shutil, resource
app=pathlib.Path('goshcoder').resolve()
def exercise(index):
    root=pathlib.Path(sp.check_output(['sh','tests/fixture.sh'],text=True).strip())
    def cmd(*args):
        return sp.check_output(args,cwd=root,timeout=60)
    try:
        marker='worker'+str(index)
        (root/'policy/coder').write_text("printf '%0262144d\\n' 0; echo "+marker)
        (root/'policy/verify').write_text('grep -qx '+marker+' "$1"')
        (root/'policy/advisor').write_text('grep -qx '+marker+' "$1" && echo APPROVE')
        for op in ['setup','step','authorize','run']:
            cmd(app,op)
        status=cmd(app,'status')
        assert b'merged' in status
        assert cmd('git','show','main:solution.txt').endswith((marker+'\n').encode())
        for _ in range(10):
            assert cmd(app,'status')==status
        return status.split()[1]
    finally:
        shutil.rmtree(root.parent)
start=time.monotonic()
with cf.ThreadPoolExecutor(max_workers=4) as executor:
    ids=set(executor.map(exercise,range(12)))
assert len(ids)==12
print('12 missions, 4 concurrent, 120 repeated status checks, 256 KiB each',
      round(time.monotonic()-start,2),'seconds, peak child bytes',
      resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)
