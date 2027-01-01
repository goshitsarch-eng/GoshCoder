"""Exercise case identities through the actual baseline and candidate gates."""
import platform
import shlex
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project sandbox')
class Diagnostics(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    start = projects.Project.start
    snapshot = projects.Project.snapshot

    def compare(self, command):
        self.init(check=command)
        self.start()
        self.cli('step')
        self.cli('step')
        status = self.snapshot()
        self.assertEqual(status['phase'], 'revision')
        self.assertFalse(status['verificationCurrent'])
        self.assertFalse(status['approvalCurrent'])
        return (self.journal/'test').read_text().splitlines()[0]

    def compare_lines(self, before, after):
        return self.compare(f'''if test -f test_total.py; then
    echo {shlex.quote(after)}
else
    echo {shlex.quote(before)}
fi
exit 1''')

    def test_three_assertion_failures_match_three_of_four_baseline_errors(self):
        header = self.compare("""python3 -B - <<'UNITS'
from pathlib import Path
import unittest

def pointer(index):
    if not Path('test_total.py').is_file():
        raise NotImplementedError
    return 0

class Locations(unittest.TestCase):
    def test_root(self):
        self.assertEqual(pointer(0), 0)
    def test_index(self):
        self.assertEqual(pointer(1), 1)
    def test_escape(self):
        self.assertEqual(pointer(2), 2)
    def test_actual(self):
        self.assertEqual(pointer(3), 3)

unittest.main()
UNITS""")
        self.assertIn('comparison=changed-failure priorIds=3 newIds=0', header)
        self.assertIn('FAILED (errors=4)', (self.journal/'baseline').read_text())
        self.assertIn('FAILED (failures=3)', (self.journal/'test').read_text())

    def test_summary_only_does_not_invent_a_test(self):
        header = self.compare_lines('FAILED (errors=1)', 'FAILED (failures=1, errors=2)')
        self.assertIn('comparison=changed-failure', header)
        self.assertNotIn('priorIds', header)
        self.assertNotIn('newIds', header)

    def test_markers_and_pytest_nodes_keep_their_identities(self):
        prior = ('GOSH_FAIL orders.tax\nFAILED tests/test_tax.py::test_total[net]\n'
                 'ERROR: test_total (orders.Tax.test_total) (value=1)')
        current = (prior + '\nGOSH_FAIL orders.tax\nGOSH_FAIL orders.credit\n'
                   'FAILED tests/test_tax.py::test_total[gross]\n'
                   'FAIL: test_total (orders.Tax.test_total) (value=1)\n'
                   'FAIL: test_total (orders.Tax.test_total) (value=2)\n'
                   'FAILED (failures=2, errors=1)')
        self.assertIn('priorIds=3 newIds=3', self.compare_lines(prior, current))

    def test_summary_and_duplicates_do_not_spend_the_id_limit(self):
        previous = '\n'.join(f'GOSH_FAIL old-{i}' for i in range(63))
        current = ('FAILED (errors=2)\nERROR: ' + 'x'*250 + '\n'
                   'GOSH_FAIL old-0\n' + previous + '\nFAIL: first\nFAIL: second')
        self.assertIn('priorIds=63 newIds=1', self.compare_lines(previous, current))


if __name__ == '__main__':
    unittest.main()
