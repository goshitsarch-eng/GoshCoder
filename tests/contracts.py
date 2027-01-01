"""Check the native gates independent of a shell checkout or provider."""
import unittest
import platform
import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Uses Linux role programs')
class Contracts(unittest.TestCase):
    setUp = projects.Project.setUp
    init = projects.Project.init
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    start = projects.Project.start
    snapshot = projects.Project.snapshot

    def test_native_contracts_wrong_type_then_repair(self):
        self.files['config.json'] = '{"retry":3,"ok":true}\n'
        bad = {**self.files, 'config.json':'{"retry":"3","ok":true}'}
        self.init(coder=f'''if grep -q "Latest failure" "$1"; then {projects.emit(self.files)}
else {projects.emit(bad)}; fi''', check='@json-field config.json retry 3',
                  paths=['src/total.py','test_total.py','docs/prices.md','-obsolete','config.json'])
        (self.policy/'final').write_text(r'@text docs/prices.md "Prices in cents. Example: 4 + 3 = 7.\n"')
        (self.policy/'criteria').write_text('enabled\tEnabled\t@json-field config.json ok true')
        self.start()
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'], 'merged')
        self.assertIn('verification-exit-1', self.cli('history'))
        self.assertEqual((self.journal/'test').read_text().count('sandbox=git-blob'), 3)
        self.assertIn('Missing or invalid text', (self.journal/'baseline').read_text())
        (self.policy/'final').write_text('@text docs/prices.md "no"')
        self.cli('export', code=6)

    def test_invalid_check_refused_prior_to_inference(self):
        self.init()
        for spec in ('@text AGENTS.md "outside"', '@text src/total.py false',
                     '@json-field src/total.py ok {', '@json-field ../bad x 1',
                     '@json-field src/total.py ok []', '@text src/total.py "ok" bash'):
            with self.subTest(spec=spec):
                (self.policy/'final').write_text(spec)
                self.cli('setup', code=1)
                self.assertFalse(self.journal.exists())


if __name__ == '__main__':
    unittest.main()
