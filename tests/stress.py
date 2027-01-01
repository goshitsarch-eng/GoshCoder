"""Exercise two pinned loopback models, a real verifier and isolated Git repositories."""
import argparse
import concurrent.futures as futures
import ctypes
import hashlib
import http.server
import json
import os
import pathlib
import resource
import shutil
import subprocess as sp
import sys
import threading
import time

APP = pathlib.Path('goshcoder').resolve()


def require(condition, reason):
    if not condition:
        raise RuntimeError(reason)


def run_controller(root):
    """Sample only the controller process on Linux. The aggregate below includes child tools."""
    peak_fds = peak_kib = None
    start = time.monotonic()
    with sp.Popen([APP, 'run'], cwd=root, stdout=sp.DEVNULL) as controller:
        proc = pathlib.Path('/proc')/str(controller.pid)
        while controller.poll() is None:
            if time.monotonic() - start > 60:
                controller.kill()
                raise TimeoutError('run')
            if sys.platform == 'linux':
                try:
                    peak_fds = max(peak_fds or 0, len(list((proc/'fd').iterdir())))
                    for line in (proc/'status').read_text().splitlines():
                        if line.startswith('VmRSS:'):
                            peak_kib = max(peak_kib or 0, int(line.split()[1]))
                except (FileNotFoundError, ProcessLookupError, PermissionError):
                    pass  # Linux may revoke fd access during exit. Missing samples stay null.
            time.sleep(.01)
        require(controller.returncode == 0, 'controller failed')
    return dict(run_ms=round(1000*(time.monotonic()-start), 2),
                peak_controller_kib=peak_kib, peak_controller_fds=peak_fds)


def exercise(index):
    marker = 'worker' + str(index)
    proposal = '0' * 262144 + '\n' + marker + '\n'
    retry = index % 5 == 0
    calls = []

    class Adapter(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            request = json.loads(self.rfile.read(int(self.headers['Content-Length'])))
            model = request['model']
            prompt = request['messages'][1]['content']
            calls.append(model)
            if self.path != '/v1/chat/completions' or marker not in prompt:
                return self.send_error(400)
            if model == 'advanced' and len(calls) == 1:
                reply = 'Write the zero line and marker. Check both before local integration.'
            elif model == 'worker':
                reply = 'incomplete' if retry and 'exit=1' not in prompt else proposal
            elif model == 'advanced' and proposal in prompt and 'exit=0' in prompt:
                reply = 'APPROVE'
            else:
                return self.send_error(422)
            data = json.dumps(dict(model=model, choices=[dict(message=dict(content=reply),
                                  finish_reason='stop')], usage=dict(total_tokens=101))).encode()
            self.send_response(200)
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)

    root = pathlib.Path(sp.check_output(['sh', 'tests/fixture.sh'], text=True).strip())

    def cmd(*args):
        return sp.check_output(args, cwd=root, timeout=60)

    try:
        with http.server.HTTPServer(('127.0.0.1', 0), Adapter) as server:
            policy = root/'policy'
            (policy/'advisor').unlink()
            settings = {
                'objective': 'Write 262144 zeros and then a line containing ' + marker,
                'lead': f'@openai-local advanced {server.server_port}',
                'coder': f'@openai-local worker {server.server_port}',
                'models': 'lead @openai-local advanced\ncoder @openai-local worker',
                'verify': 'grep -qx ' + marker + ' "$1"',
                'finance': 'mission 22\nlead 10 20\ncoder 1 2',
            }
            for key, value in settings.items():
                (policy/key).write_text(value)
            thread = threading.Thread(target=server.serve_forever, args=(.02,))
            thread.start()
            try:
                for op in ['setup', 'step', 'authorize']:
                    cmd(APP, op)
                result = run_controller(root)
            finally:
                server.shutdown()
                thread.join()
        require(calls == ['advanced'] + ['worker'] * (1 + retry) + ['advanced'], calls)
        status = json.loads(cmd(APP, 'status', '--json'))
        require(status['phase'] == 'merged' and status['requests'] == len(calls), status)
        require(status['verificationCurrent'] and status['approvalCurrent'], status)
        require(status['reservedMicrousd'] == 21 + retry and status['actualMicrousd'] is None,
                status)
        require(cmd('git', 'show', 'main:solution.txt') == proposal.encode(), 'wrong proposal')
        mission = root/'mission'
        events = list((mission/'events').iterdir())
        require(len(events) == status['event'], 'event count')
        reservations = [p.stem for p in events if ' reserved ' in p.read_text()]
        require(len(reservations) == len(calls), 'missing reservation')
        for event in reservations:
            cmd(APP, 'settle', event, '1')
        require(json.loads(cmd(APP, 'status', '--json'))['actualMicrousd'] == len(calls),
                'missing receipt')
        snapshot = cmd(APP, 'status')
        for _ in range(10):
            require(cmd(APP, 'status') == snapshot, 'unstable replay')
        result.update(mission=status['mission'], events=len(events), calls=calls,
                      retries=int(retry), reservations_settled=len(reservations),
                      journal_bytes=sum(p.stat().st_size for p in events),
                      mission_bytes=sum(p.stat().st_size for p in mission.rglob('*') if p.is_file()))
        cmd(APP, 'archive')
        require((root/'archive'/status['mission']/'head').is_file(), 'missing archive')
        return result
    finally:
        shutil.rmtree(root.parent)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--missions', type=int, default=100)
    parser.add_argument('--jsonl', type=pathlib.Path)
    options = parser.parse_args()
    if not 1 <= options.missions <= 1000:
        parser.error('Use 1 to 1000 missions')
    # Catch orphaned grandchildren even on container hosts whose init never
    # collects them. The controller must clean up its own sandbox processes.
    if sys.platform == 'linux':
        pr_set_child_subreaper = 36
        require(ctypes.CDLL(None).prctl(pr_set_child_subreaper, 1, 0, 0, 0) == 0,
                'cannot monitor orphaned children')
    start = time.monotonic()
    with futures.ThreadPoolExecutor(max_workers=4) as pool:
        rows = list(pool.map(exercise, range(options.missions)))
    require(len({r['mission'] for r in rows}) == len(rows), 'duplicate missions')
    try:
        leftover = os.waitpid(-1, os.WNOHANG)
    except ChildProcessError:
        pass
    else:
        raise RuntimeError(f'orphaned child or pending process: {leftover}')
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    summary = dict(missions=len(rows), workers=4, sha256=hashlib.sha256(APP.read_bytes()).hexdigest(),
                   elapsed_seconds=round(time.monotonic()-start, 3),
                   children_cpu_seconds=round(usage.ru_utime+usage.ru_stime, 3),
                   max_child_kib=usage.ru_maxrss // (1024 if sys.platform == 'darwin' else 1))
    for key in ['events', 'retries', 'reservations_settled', 'journal_bytes', 'mission_bytes']:
        summary[key] = sum(row[key] for row in rows)
    if options.jsonl:
        options.jsonl.write_text(''.join(json.dumps(row)+'\n' for row in rows+[summary]))
    print(json.dumps(summary))


if __name__ == '__main__':
    main()
