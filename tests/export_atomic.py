"""Export must verify the source and create a direct ref under one Git transaction."""
import platform
import subprocess
import time
import unittest

import projects

GIT = '/usr/bin/git'
SOURCE = 'refs/heads/develop'


@unittest.skipUnless(platform.system() == 'Linux', 'requires Linux project fixtures')
class AtomicExport(unittest.TestCase):
    setUp = projects.Project.setUp
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    init = projects.Project.init
    start = projects.Project.start
    snapshot = projects.Project.snapshot

    def finish(self, use_head=False):
        self.init()
        if use_head:
            (self.policy/'ref').write_text('HEAD')
        self.start()
        self.cli('run')
        state = self.snapshot()
        self.assertEqual(state['phase'], 'merged')
        self.branch = 'refs/heads/goshcoder/' + state['mission']
        self.result = state['head']
        self.gitdir = self.repo/'.git'

    def assert_absent(self):
        self.assertEqual(subprocess.run([GIT, 'show-ref', '--verify', '--quiet', self.branch],
                                        cwd=self.repo).returncode, 1)

    def test_source_move_in_progress(self):
        self.finish()
        tree = self.git('rev-parse', 'HEAD^{tree}')
        new = self.git('-c', 'user.name=Test', '-c', 'user.email=t@example.invalid',
                       'commit-tree', tree, '-p', self.base, '-m', 'concurrent work')
        with subprocess.Popen([GIT, 'update-ref', '--stdin'], cwd=self.repo, text=True,
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as writer:
            writer.stdin.write(f'start\nupdate {SOURCE} {new} {self.base}\nprepare\n')
            writer.stdin.flush()
            self.assertEqual(writer.stdout.readline(), 'start: ok\n')
            self.assertEqual(writer.stdout.readline(), 'prepare: ok\n')
            # An unlocked rev-parse sees the old base. A second ref writer must fail.
            self.assertEqual(self.git('rev-parse', SOURCE), self.base)
            self.cli('export', code=6)
            self.assert_absent()
            writer.communicate('commit\n', timeout=10)
            self.assertEqual(writer.returncode, 0)
        self.assertEqual(self.git('rev-parse', SOURCE), new)
        self.cli('export', code=6)
        self.assert_absent()

    def test_source_locked_while_destination_contended(self):
        self.finish()
        self.git('config', 'core.filesRefLockTimeout', '5000')
        self.git('config', 'core.hooksPath', str(self.repo/'hooks'))
        hook = self.repo/'hooks'/'reference-transaction'
        hook.parent.mkdir()
        hook.write_text('#!/bin/sh\ntouch unexpected-hook\nexit 1\n')
        hook.chmod(0o700)
        before = self.git('status', '--porcelain')
        destination = self.gitdir/(self.branch + '.lock')
        destination.parent.mkdir(parents=True, exist_ok=True)
        destination.touch()
        source = self.gitdir/(SOURCE + '.lock')
        with subprocess.Popen([projects.APP, 'export'], cwd=self.work, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as app:
            try:
                until = time.monotonic() + 4
                while not source.exists() and app.poll() is None and time.monotonic() < until:
                    time.sleep(0.01)
                self.assertTrue(source.exists(), 'source lock must span destination creation')
                self.assert_absent()
            finally:
                destination.unlink()
            out, err = app.communicate(timeout=10)
            self.assertEqual(app.returncode, 0, (out, err))
        self.assertEqual(self.git('rev-parse', self.branch), self.result)
        self.assertFalse((self.repo/'unexpected-hook').exists())
        self.assertFalse((self.gitdir/'unexpected-hook').exists())
        self.assertEqual(self.git('status', '--porcelain'), before)

    def test_refuse_symbolic_and_conflicting_destinations(self):
        self.finish()
        alias = 'refs/heads/other'
        self.git('symbolic-ref', self.branch, alias)
        self.cli('export', code=6)
        self.assertEqual(self.git('symbolic-ref', self.branch), alias)
        self.assert_absent()
        # Fetch copied the objects. A symbolic ref resolving to the expected
        # commit is still not a successful idempotent export.
        self.git('update-ref', alias, self.result)
        self.cli('export', code=6)
        self.assertEqual(self.git('symbolic-ref', self.branch), alias)
        self.git('symbolic-ref', '--delete', self.branch)
        self.git('update-ref', self.branch, self.base)
        self.cli('export', code=6)
        self.assertEqual(self.git('rev-parse', self.branch), self.base)
        self.assertEqual(self.git('rev-parse', alias), self.result)
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)

    def test_unborn_destination_in_linked_worktree(self):
        self.finish()
        other = self.root/'other checkout'
        self.git('worktree', 'add', '-q', '--detach', str(other), 'HEAD')
        self.git('symbolic-ref', 'HEAD', self.branch, cwd=other)
        before = self.git('status', '--porcelain', cwd=other)
        self.cli('export', code=6)
        self.assert_absent()
        self.assertEqual(self.git('symbolic-ref', 'HEAD', cwd=other), self.branch)
        self.assertEqual(self.git('status', '--porcelain', cwd=other), before)
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)

    def test_attached_and_detached_head_and_idempotent_retry(self):
        self.finish(use_head=True)
        self.assertEqual(self.cli('export').strip(), self.branch)
        self.assertEqual(self.git('symbolic-ref', 'HEAD'), SOURCE)
        self.git('update-ref', '--no-deref', 'HEAD', self.base)
        self.assertEqual(self.cli('export').strip(), self.branch)
        locked = self.gitdir/'HEAD.lock'
        locked.touch()
        try:
            self.cli('export', code=6)
        finally:
            locked.unlink()
        self.assertEqual(self.cli('export').strip(), self.branch)
        self.assertEqual(self.git('rev-parse', 'HEAD'), self.base)
        self.assertEqual(self.git('rev-parse', self.branch), self.result)
        self.assertEqual(self.git('status', '--porcelain'), self.dirty)


if __name__ == '__main__':
    unittest.main()
