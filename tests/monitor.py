"""Run a separate observer against the journal while the controller writes."""
import json
import platform
import select
import subprocess
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Monitor(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def observer(self, *args):
        child = subprocess.Popen([projects.APP, 'events', '--follow', *args],
                                 cwd=self.work, stdout=subprocess.PIPE, bufsize=0)
        self.addCleanup(child.stdout.close)
        self.addCleanup(child.wait, timeout=5)
        self.addCleanup(child.kill)
        return child

    def read_event(self, child):
        self.assertTrue(select.select([child.stdout], [], [], 5)[0], 'no live event')
        line = child.stdout.readline()
        self.assertTrue(line, child.poll())
        return json.loads(line)

    def tasks(self):
        tasks = json.loads(self.cli('tasks', '--json'))
        self.assertEqual(tasks, json.loads(self.cli('report'))['tasks'])
        return [item['state'] for item in tasks]

    def test_live_subscription_across_authorization_and_pause(self):
        self.init()
        self.cli('setup')
        child = self.observer()
        first = self.read_event(child)
        self.assertEqual(first['type'], 'setup')
        self.cli('step')
        self.assertEqual(self.tasks(), ['pending'])
        self.assertIsNone(self.snapshot()['activeAssignment'])
        self.cli('authorize')
        self.cli('pause')
        self.assertEqual(self.snapshot()['blocker'], 'paused')
        self.assertIn('current', self.cli('tasks'))
        self.assertEqual(self.snapshot()['activeAssignment'], 1)
        self.assertEqual(self.read_event(child)['type'], 'planning')
        self.assertEqual(self.read_event(child)['type'], 'planned')
        self.assertEqual(self.read_event(child)['type'], 'authorized')
        self.assertIsNone(child.poll())
        self.cli('resume')
        tail, _ = child.communicate(timeout=8)
        self.assertEqual(child.returncode, 0)
        rows = self.cli('events', '--json').splitlines(True)
        self.assertEqual(tail.decode(), ''.join(rows[4:]))
        self.assertEqual(self.cli('events', '--follow', '--after', '4',
                                  '--mission', first['mission']), tail.decode())
        self.assertEqual(self.cli('events', '--json', '--after', str(len(rows))), '')
        self.assertEqual(self.tasks(), ['integrated'])
        self.assertEqual(self.snapshot()['remainingAssignments'], 0)
        self.assertIsNone(self.snapshot()['activeAssignment'])

    def test_replaying_a_historical_merge_does_not_attest_stale_evidence(self):
        self.init()
        self.start()
        self.cli('run')
        self.cli('run')
        summary = json.loads(self.cli('report'))
        self.assertEqual(summary['originalObjective'],projects.OBJECTIVE)
        self.assertGreater(summary['verificationEvent'],summary['baselineEvent'])
        self.assertEqual(summary['arbitrations'],0)
        review = self.journal/'review'
        saved = review.read_bytes()
        review.write_bytes(b'untested verdict')
        self.assertEqual(self.snapshot()['blocker'], 'approval-changed')
        self.assertIn('Historical merge only',self.cli('run', code=6))
        review.write_bytes(saved)
        self.cli('run')
        self.git('update-ref','refs/heads/main',self.base,cwd=self.work)
        self.assertEqual(self.snapshot()['blocker'], 'target-changed')
        self.cli('run',code=6)
        self.assertEqual(json.loads(self.cli('report')),summary)

    def test_invalid_cursor_or_mission(self):
        self.init()
        self.cli('setup')
        for invalid in [('--after', '2'), ('--after', '-1'), ('--after', '00'),
                        ('--after', '0', '--after', '0'), ('--mission', ''),
                        ('--mission',), ('--after',), ('--other', 'x')]:
            self.assertEqual(self.cli('events', '--json', *invalid, code=2), '')
        self.assertEqual(self.cli('events', '--follow', '--mission', 'wrong', code=6), '')

    def test_follow_stops_on_head_rollback(self):
        self.init()
        self.cli('setup')
        head = self.journal / 'head'
        original = head.read_bytes()
        self.cli('step')
        child = self.observer('--after', '2')
        self.assertEqual(self.read_event(child)['type'], 'planned')
        head.write_bytes(original)
        self.assertEqual(child.wait(timeout=5), 4)
        self.assertEqual(child.stdout.read(), b'')

    def test_only_published_events_are_visible(self):
        self.init()
        self.cli('setup')
        self.cli('step')
        head = self.journal / 'head'
        head.write_text('2 ' + (self.journal / 'events/2').read_text().splitlines()[1])
        self.assertEqual(self.cli('events', '--json', '--after', '2'), '')
        child = self.observer('--after', '1')
        self.assertEqual(self.read_event(child)['type'], 'planning')
        self.cli('recover')
        self.assertEqual(self.read_event(child)['type'], 'planned')
        self.cli('cancel')
        self.cli('run', code=5)
        self.assertEqual(self.read_event(child)['type'], 'cancelled')
        self.assertEqual(child.wait(timeout=5), 0)
        self.assertEqual(self.tasks(), ['unfinished'])
        (self.journal / 'events/3').write_text('invalid')
        self.assertEqual(self.cli('events', '--json', code=4), '')
        self.assertEqual(self.cli('events', '--follow', '--after', '3', code=4), '')

    def test_replanning_drops_obsolete_work(self):
        self.init(lead="""if grep -q 'Operator amendment' "$1"; then
    echo 'TASK New requirement'
else
    echo 'TASK Initial work'
    echo 'TASK Stale requirement'
fi""")
        self.cli('setup')
        (self.journal/'plan').write_text('TASK Unpublished')
        self.assertEqual(self.tasks(), [])
        self.assertIsNone(self.snapshot()['totalAssignments'])
        self.cli('step')
        self.cli('authorize')
        self.assertEqual(self.tasks(), ['current', 'pending'])
        self.cli('step')
        self.cli('step')
        self.assertEqual(self.tasks(), ['provisional', 'current'])
        self.assertEqual(self.snapshot()['activeAssignment'], 2)
        self.cli('amend', 'Document another case')
        self.assertEqual(self.tasks(), ['provisional'])
        self.assertNotIn('Stale', self.cli('status'))
        self.assertIsNone(self.snapshot()['totalAssignments'])
        self.assertEqual(self.snapshot()['nextRequestRole'], 'lead')
        self.cli('step')
        self.assertEqual(self.tasks(), ['provisional', 'pending'])
        self.assertEqual(self.snapshot()['remainingAssignments'], 1)
        self.assertIn('New requirement', self.cli('tasks'))

    def test_no_budget_warning_while_integrating(self):
        self.init(requests=3)
        self.start()
        for _ in range(3):
            self.cli('step')
        status = self.snapshot()
        self.assertEqual(status['phase'], 'approved')
        self.assertEqual(status['remainingRequests'], 0)
        self.assertIsNone(status['blocker'])
        (self.journal/'review').write_text('tampered')
        self.assertEqual(self.snapshot()['blocker'], 'approval-changed')

    def test_explicit_cap(self):
        self.init()
        (self.policy/'caps').write_text('coder 0')
        self.start()
        self.assertEqual(self.snapshot()['blocker'], 'call-cap')
        self.assertIn('call-cap', self.cli('status'))

    def test_money_limit_reports_without_booking(self):
        self.init()
        (self.policy/'finance').write_text('mission 50\nlead 50 100\ncoder 10 20\n')
        self.start()
        status = self.snapshot()
        self.assertEqual(status['blocker'], 'financial-cap')
        self.assertIn('Financial limit reached for mission', self.cli('run', code=1))
        self.assertEqual(status, self.snapshot())
        self.assertEqual(status['reservedMicrousd'], 50)

    def test_token_limit_reports_without_booking(self):
        self.init()
        (self.policy/'finance').write_text(
            'mission 150\nlead 50 100\ncoder 10 20\ntokens 1000 1000\n')
        self.start()
        status = self.snapshot()
        self.assertEqual(status['blocker'], 'token-limit')
        self.assertIn('token reservation limit', self.cli('run', code=1))
        self.assertEqual(status, self.snapshot())

    def test_revision_evidence_blocker(self):
        self.init(coder='echo invalid')
        self.start()
        self.cli('step')
        (self.journal/'feedback').write_text('tampered')
        self.assertEqual(self.snapshot()['blocker'], 'revision-evidence-changed')
        self.cli('run', code=6)

    def test_reservation_and_retry_evidence(self):
        self.init(coder='echo invalid', requests=3)
        self.start()
        self.cli('step')
        self.assertEqual(self.snapshot()['nextRequestRole'], 'coder')
        self.cli('run', code=1)
        status = self.snapshot()
        self.assertEqual(status['blocker'], 'requests-exhausted')
        self.cli('extend-requests', '2')
        self.assertIsNone(self.snapshot()['blocker'])
        self.assertEqual(self.snapshot()['detail'], status['detail'])
        self.cli('resume', code=5)
        self.assertEqual(self.snapshot()['blocker'], 'no-progress')
        self.assertIn('no-progress', self.cli('status'))


if __name__ == '__main__':
    unittest.main(verbosity=2)
