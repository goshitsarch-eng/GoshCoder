"""Keep one TUI open across repeated offline missions and CLI restarts."""
import argparse, fcntl, hashlib, json, os, pathlib, pty, resource, select, shutil
import struct, subprocess as sp, sys, termios, time

def soak(seconds):
    app=pathlib.Path('goshcoder').resolve()
    starting_hash=hashlib.sha256(app.read_bytes()).hexdigest()
    root=pathlib.Path(sp.check_output(['sh','tests/fixture.sh'],text=True).strip())
    binary=root.parent/'goshcoder'
    shutil.copy2(app,binary)
    master,slave=pty.openpty()
    ui=None
    def cli(*args):
        return sp.check_output([binary,*args],cwd=root,timeout=20)
    def receive(panel,phase):
        until=time.monotonic()+5
        data=b''
        while time.monotonic()<until:
            if not select.select([master],[],[],.2)[0]: continue
            data+=os.read(master,32768)
            for frame in data.split(b'\x1b[2J'):
                if (b'ENGINEERING' in frame and panel.upper() in frame and
                    b'  '+phase+b'   |' in frame and b'q quit' in frame):
                    return
        raise RuntimeError('missing complete terminal panel '+panel.decode())
    def shutdown():
        # Keep consuming the PTY as a terminal emulator would through restoration.
        os.write(master,b'q')
        deadline=time.monotonic()+5
        output=b''
        while time.monotonic()<deadline:
            if select.select([master],[],[],.05)[0]:
                output+=os.read(master,32768)
            if ui.poll() is not None and b'\x1b[?1049l' in output: break
        if ui.poll()!=0 or b'\x1b[?25h' not in output or b'\x1b[?1049l' not in output:
            raise RuntimeError('terminal did not exit cleanly and restore the screen')
    start=time.monotonic()
    missions=set()
    frames=0
    max_ui=0
    peak=0
    try:
        print(json.dumps(dict(binary=starting_hash,seconds=seconds)),flush=True)
        while time.monotonic()-start<seconds:
            number=len(missions)+1
            marker='answer'+str(number)
            (root/'policy/coder').write_text(
                "if grep -q 'exit=1' \"$1\"; then echo "+marker+"; else echo rejected; fi")
            (root/'policy/verify').write_text('grep -qx '+marker+' "$1"')
            (root/'policy/advisor').write_text('grep -qx '+marker+' "$1" && echo APPROVE')
            for op in ('setup','step','authorize'): cli(op)
            fcntl.ioctl(slave,termios.TIOCSWINSZ,struct.pack('HHHH',22+number%12, 90+number%40,0,0))
            if ui is None:
                ui=sp.Popen([binary,'tui'],cwd=root,stdin=slave,stdout=slave,stderr=slave)
            else: os.write(master,b'1')
            receive(b'overview',b'authorized')
            cli('run')
            snap=json.loads(cli('status','--json'))
            if snap['mission'] in missions or snap['phase']!='merged' or snap['requests']!=4:
                raise RuntimeError('invalid mission summary')
            if sp.check_output(['git','show','main:solution.txt'],cwd=root).strip()!=marker.encode():
                raise RuntimeError('unexpected target')
            if b'verification-exit-1' not in cli('events'): raise RuntimeError('missing failure')
            tick=time.monotonic()
            os.write(master,b'6')
            receive(b'events',b'merged')
            max_ui=max(max_ui,time.monotonic()-tick)
            frames+=2
            peak=max(peak,int(sp.check_output(['ps','-o','rss=','-p',str(ui.pid)])))
            missions.add(snap['mission'])
            cli('archive')
            cli('restore', snap['mission'])
            if json.loads(cli('status','--json')) != snap:
                raise RuntimeError('mission changed during restore')
            cli('archive')
            if number%25==0: print(json.dumps(dict(missions=number,elapsed=round(time.monotonic()-start,2),peak_ui_kib=peak)),flush=True)
        shutdown()
        sp.run(['git','fsck','--no-progress'],cwd=root,check=True,stdout=sp.DEVNULL)
        print(json.dumps(dict(passed=True,missions=len(missions),restores=len(missions),elapsed=round(time.monotonic()-start,3),
              frames=frames,max_refresh_ms=round(1000*max_ui,3),peak_ui_kib=peak,
              peak_child_kib=resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss //
              (1024 if sys.platform == "darwin" else 1))),flush=True)
    finally:
        if ui and ui.poll() is None: ui.kill(); ui.wait()
        os.close(master); os.close(slave)
        shutil.rmtree(root.parent)

if __name__=='__main__':
    args=argparse.ArgumentParser()
    args.add_argument('--seconds',type=int,default=60)
    duration=args.parse_args().seconds
    if not 1<=duration<=7200: raise SystemExit('duration out of range')
    soak(duration)
