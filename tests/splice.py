"""Exact fragment edits must never rewrite neighboring source."""
import json
import platform
import unittest
import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux sandbox')
class Splice(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot
    start = projects.Project.start

    def prepare(self, coder):
        self.init(coder=coder,lead="""if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'TASK fix addition'; fi""",paths=['src/total.py'],check='python3 -B check.py')
        (self.policy/'splice').touch()
        (self.policy/'structured').touch()

    def test_small_edit_preserves_unicode_and_unusual_spacing(self):
        old = '"""中文 🧮."""\n\ndef total(a,b): return a-b  # prices\n'
        (self.repo/'src/total.py').write_text(old)
        self.git('add','src/total.py')
        self.commit('documentation')
        self.prepare(projects.emit(dict(find='中文 🧮."""\n\ndef total(a,b): return a-b',
                                        replace='中文 🧮."""\n\ndef total(a,b): return a+b')))
        self.start()
        self.cli('run')
        self.assertEqual(json.loads((self.journal/'source').read_text()),
                         {'src/total.py':old.replace('a-b','a+b')})
        self.assertEqual(self.snapshot()['phase'],'merged')
        self.git('-c','user.email=test@example.invalid','-c','user.name=test',
                 'commit','--allow-empty','-qm','upstream')
        fresh=self.root/'other'
        self.cli('reconcile',fresh)
        self.assertTrue((fresh/'policy/transfer').read_text().startswith('resolve '))
        self.cli('setup',cwd=fresh)

    def test_repair_uses_approved_anchor(self):
        self.prepare(f"""if grep -q 'Latest failure' "$1"; then
{projects.emit(dict(find='a-b',replace='a+b'))}
else {projects.emit(dict(find='a-b',replace='a*b'))}; fi""")
        self.start()
        self.cli('run')
        self.assertEqual(self.cli('history').count(' testing '),2)
        self.assertEqual(self.snapshot()['phase'],'merged')

    def test_ambiguous_overlapping_match_cannot_select_source(self):
        (self.repo/'src/total.py').write_text('# ababa\ndef total(a,b): return a-b\n')
        self.git('add','src/total.py')
        self.commit('overlapping substrings')
        self.prepare(projects.emit(dict(find='aba',replace='x')))
        (self.policy/'revisions').write_text('0')
        self.start()
        self.cli('run',code=5)
        self.assertNotIn(' generated ',self.cli('history'))

    def test_missing_path_or_incompatible_scope_refused(self):
        self.init()
        (self.policy/'splice').touch()
        self.cli('setup',code=1)
        (self.policy/'files').write_text('new.py')
        (self.policy/'file').write_text('new.py')
        self.cli('setup',code=1)
        self.assertFalse(self.journal.exists())


if __name__ == '__main__':
    unittest.main()
