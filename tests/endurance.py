"""One authorized mission, 100 incremental checkpoints, two deterministic role programs."""
import json
import resource
import time
from projects import Project

case = Project()
case.setUp()
try:
    start = time.monotonic()
    lead = """if grep -q 'Actual Git diff' "$1"; then
grep -q 'sequence.*100' "$1" && echo APPROVE
else
for i in {1..100}; do echo "TASK Advance the sequence to $i"; done
fi"""
    coder = r"""n=$(grep -o '^Assignment [0-9]*:' "$1")
n=${n#Assignment }
n=${n%:}
if [[ "$n" != 1 ]]; then grep -q "sequence.*$((n-1))" "$1" || exit 23; fi
printf '{"sequence.json":"{\\"sequence\\":%d}"}' "$n" """
    case.init(coder=coder, lead=lead, paths=['sequence.json'], requests=105,
              check="python3 -c 'import json; assert 0 < json.load(open(\"sequence.json\"))[\"sequence\"] <= 100'")
    objective = 'Implement one hundred ordered sequence advances with a check after each.'
    (case.policy/'objective').write_text(objective)
    case.start()
    for group in range(3):
        case.cli('step')
        case.cli('step')
        assert case.snapshot()['phase'] == 'milestone'
    case.cli('resume', timeout=360)
    status = case.snapshot()
    assert status['phase'] == 'merged' and status['requests'] == 102, status
    assert status['approvalCurrent'] and status['verificationCurrent']
    log = case.cli('history')
    assert log.count(' milestone ') == 99 and log.count(' testing ') == 100
    assert log.count(' reviewing ') == 1 and log.count(' coding ') == 100
    assert len(case.git('for-each-ref','refs/gosh/tasks',cwd=case.work).splitlines()) == 99
    for i in range(100):
        assert objective in (case.journal/f'input-{5 + 4*i}').read_text()
        assert 'exit=0' in (case.journal/f'report-{7 + 4*i}').read_text()
    assert json.loads(case.git('show','main:sequence.json',cwd=case.work)) == {'sequence':100}
    size = sum(p.stat().st_size for p in case.journal.rglob('*') if p.is_file())
    print(json.dumps(dict(status=status, elapsed=time.monotonic()-start, bytes=size,
                          max_child_kib=resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)))
finally:
    case.doCleanups()
