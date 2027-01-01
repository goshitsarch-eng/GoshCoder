"""Exercise parallel child controllers and independent combined acceptance."""
import json
import platform
import subprocess
import time
import unittest
import projects


@unittest.skipUnless(platform.system() == 'Linux', 'Linux project verifier')
class Parallel(unittest.TestCase):
    setUp = projects.Project.setUp
    cli = projects.Project.cli
    git = projects.Project.git
    commit = projects.Project.commit
    snapshot = projects.Project.snapshot

    def prepare(self, folder, paths, check, coder, authorize=True):
        leader = """if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'TASK implement and test all changes'; fi"""
        self.cli('mission',folder,'develop','Deliver '+', '.join(paths), check,
                 leader,coder,*paths,cwd=self.repo)
        if folder == self.work:
            return
        self.cli('setup',cwd=folder)
        self.cli('step',cwd=folder)
        if authorize:
            self.cli('authorize',cwd=folder)

    def setup_group(self, authorize=True, overlap=False, fail=False):
        self.children = [self.root/'one', self.root/'two words']
        for n,child in enumerate(self.children):
            name = 'fees.py' if n == 0 or overlap else 'discount.py'
            code = 'def apply(x): return x ' + ('+ 5' if n == 0 else '- 3')
            check = 'python3 -B -c "from '+name[:-3]+' import apply; assert apply(10) == '+str(15 if n==0 else 7)+'"'
            self.prepare(child,[name],check, 'sleep 2; '+projects.emit({name:code+'\n'}),authorize)
        combined = 'python3 -B -c "import fees,discount; assert discount.apply(fees.apply(20)) == 22"'
        self.prepare(self.work,['fees.py','discount.py'],combined,'exit 1')
        if fail:
            (self.policy/'final').write_text('exit 4')
            (self.policy/'revisions').write_text('0')

    def test_concurrency_and_aggregate_validation(self):
        self.setup_group()
        child = subprocess.Popen([projects.APP,'parallel','2',*self.children],cwd=self.work,
                                 stdout=subprocess.PIPE,stderr=subprocess.PIPE)
        overlap = False
        for _ in range(120):
            if child.poll() is not None:
                break
            states = [json.loads(self.cli('status','--json',cwd=p))['phase'] for p in self.children]
            if states == ['coding','coding']:
                overlap = True
                break
            time.sleep(.1)
        result = child.communicate(timeout=60)
        self.assertEqual(child.returncode,0,result)
        self.assertTrue(overlap,'No concurrent child reservations observed')
        self.assertFalse(self.journal.exists())
        self.assertEqual(list(json.loads((self.policy/'changes').read_text())),['fees.py','discount.py'])
        self.cli('setup')
        self.cli('run',code=7)
        self.assertIn('Untrusted prior changes',self.cli('plan'))
        self.cli('authorize')
        self.cli('run')
        self.assertEqual(self.snapshot()['phase'],'merged')
        self.assertEqual(self.snapshot()['requests'],2)
        self.assertIn(' reviewing ',self.cli('history'))
        self.assertEqual(self.git('status','--porcelain'),self.dirty)
        for p in self.children:
            self.assertEqual(json.loads(self.cli('status','--json',cwd=p))['requests'],3)

    def test_overlap_stops_before_any_worker_runs(self):
        self.setup_group(overlap=True)
        self.cli('parallel','2',*self.children,code=6)
        for p in self.children:
            self.assertEqual(json.loads(self.cli('status','--json',cwd=p))['phase'],'authorized')
        self.assertFalse((self.policy/'transfer').exists())

    def test_existing_draft_and_ancestor_path_collisions_rejected(self):
        self.setup_group()
        existing = self.policy/'changes'
        existing.write_text('preserve draft')
        self.cli('parallel','2',*self.children,code=1)
        self.assertEqual(existing.read_text(),'preserve draft')
        existing.unlink()
        # Both paths are authorized individually but cannot coexist in one tree.
        nested = self.root/'subproject'
        self.prepare(nested,['fees.py/schema'], 'true', 'exit 1')
        (self.policy/'files').write_text('fees.py\nfees.py/schema')
        self.cli('parallel','2',self.children[0],nested,code=6)
        self.assertEqual(json.loads(self.cli('status','--json',cwd=nested))['phase'],'authorized')

    def test_unauthorized_or_excess_concurrency(self):
        self.setup_group(authorize=False)
        for workers in ('0','5','-1'):
            self.cli('parallel',workers,*self.children,code=2)
        self.cli('parallel','2',*self.children,code=6)
        for p in self.children:
            self.assertEqual(json.loads(self.cli('status','--json',cwd=p))['phase'],'planned')

    def test_completed_child_not_redispatched_after_partial_failure(self):
        self.setup_group(fail=True)
        other = self.children[1]
        objective = other/'policy/objective'
        old = objective.read_text()
        objective.write_text('different')
        self.cli('parallel','1',*self.children,code=1)
        self.assertFalse((self.policy/'transfer').exists())
        first = self.children[0]/'mission/head'
        saved = first.read_bytes()
        objective.write_text(old)
        self.cli('parallel','2',*self.children)
        self.assertEqual(saved,first.read_bytes())
        self.cli('setup')
        self.cli('run',code=7)
        self.cli('authorize')
        self.cli('run',code=5)
        self.assertEqual(self.snapshot()['head'],self.base)
        self.assertIn('gate=final', (self.journal/'test').read_text())


if __name__ == '__main__':
    unittest.main()
