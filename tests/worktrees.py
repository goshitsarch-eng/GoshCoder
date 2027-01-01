"""Real linked checkouts, immutable exported results and detached local review."""
import pathlib
import platform
import shlex
import subprocess
import tempfile
import time
import unittest

import projects


@unittest.skipUnless(platform.system() == 'Linux', 'requires Linux project verifier')
class Worktrees(unittest.TestCase):
    git = projects.Project.git
    commit = projects.Project.commit
    cli = projects.Project.cli
    snapshot = projects.Project.snapshot

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = pathlib.Path(temp.name).resolve()
        self.repo = self.root / 'original checkout'
        self.repo.mkdir()
        self.link = self.root / 'linked tree'
        self.work = self.root / 'private workspace'
        self.review = self.root / 'review copy'
        self.branch = 'topic/売上+tax'

    def source(self, fmt='sha1'):
        self.git('init', '-q', '-b', 'trunk', '--object-format=' + fmt)
        self.git('remote', 'add', 'origin', 'https://example.invalid/no-contact')
        (self.repo / 'app').mkdir()
        (self.repo / 'app/value').write_text('1\n')
        (self.repo / 'staged').write_text('baseline')
        (self.repo / '.gitattributes').write_text('app/value filter=trap\n')
        self.git('add', '.')
        self.commit('original')
        self.base = self.git('rev-parse', 'HEAD')
        self.git('worktree', 'add', '-q', '-b', self.branch, self.link)
        for tree in (self.repo, self.link):
            (tree / 'staged').write_text('original work in ' + tree.name)
            self.git('add', 'staged', cwd=tree)
            (tree / 'app/value').write_text('unstaged in ' + tree.name)
            (tree / 'untracked').write_text('private in ' + tree.name)
        self.before = self.state()

    def state(self):
        result = {}
        for tree in (self.repo, self.link):
            gitdir = pathlib.Path(self.git('rev-parse', '--absolute-git-dir', cwd=tree))
            result[tree] = (
                self.git('rev-parse', 'HEAD', cwd=tree),
                self.git('symbolic-ref', 'HEAD', cwd=tree),
                (gitdir / 'index').read_bytes(),
                *((tree / name).read_bytes() for name in ('staged', 'app/value', 'untracked')),
            )
        return result

    def mission(self, ref=None, dest=None, code=0):
        self.cli('mission', dest or self.work, ref or self.branch, 'Set value to 42',
                 'grep -qx 42 app/value',
                 """if grep -q 'Actual Git diff' "$1"; then echo APPROVE
else echo 'TASK Set value to 42'; fi""",
                 projects.emit({'app/value': '42\n'}), 'app/value', cwd=self.link / 'app',
                 code=code)

    def finish(self):
        for command in ('setup', 'step', 'authorize', 'run'):
            self.cli(command)
        state = self.snapshot()
        self.assertTrue(state['approvalCurrent'])
        self.assertEqual(state['phase'], 'merged')
        self.result = state['head']

    def verify_review(self):
        self.assertIn(self.result, self.cli('worktree', self.review))
        self.assertFalse((self.root / 'unexpected').exists())
        self.assertEqual(self.git('rev-parse', 'HEAD', cwd=self.review), self.result)
        self.assertEqual(self.git('rev-parse', '--show-toplevel', cwd=self.review),
                         str(self.review))
        self.assertEqual(self.git('show', ':app/value', cwd=self.review), '42')
        self.assertEqual((self.review / 'app/value').read_text(), '42\n')
        self.assertEqual((self.review / 'staged').read_text(), 'baseline')
        self.assertFalse((self.review / 'untracked').exists())
        self.assertEqual(self.git('--no-optional-locks', 'status', '--porcelain', cwd=self.review), '')
        self.assertEqual(subprocess.run(['/usr/bin/git', 'symbolic-ref', '-q', 'HEAD'],
                                        cwd=self.review).returncode, 1)

    def test_sha256_linked_branch_without_filters_or_hooks(self):
        self.source('sha256')
        marker = self.root / 'unexpected'
        command = 'touch ' + shlex.quote(str(marker))
        hooks = self.root / 'hooks'
        hooks.mkdir()
        for hook in ('reference-transaction', 'post-checkout', 'post-index-change'):
            path = hooks / hook
            path.write_text('#!/bin/sh\n' + command + '\n')
            path.chmod(0o700)
        self.git('config', 'core.hooksPath', str(hooks))
        self.git('config', 'filter.trap.smudge', command + '; cat')
        self.mission()
        self.assertEqual(self.git('rev-parse', '--show-object-format', cwd=self.work), 'sha256')
        self.finish()
        self.assertEqual(len(self.result), 64)
        self.cli('worktree', self.review, code=6)
        self.assertFalse(self.review.exists())
        self.cli('export')
        self.assertFalse(marker.exists())
        self.verify_review()
        self.assertFalse(marker.exists())
        self.assertEqual(self.before, self.state())

    def test_review_does_not_overwrite_user_files_or_follow_aliases(self):
        self.source()
        self.mission('HEAD')
        self.finish()
        self.cli('export')
        alias = self.root / 'alias'
        alias.symlink_to(self.repo, target_is_directory=True)
        for parent in (self.link, self.repo, self.work, alias):
            self.cli('worktree', parent / 'nested', code=1)
            self.assertFalse((parent / 'nested').exists())
        self.cli('worktree', 'relative', code=1)
        self.verify_review()
        (self.review / 'app/value').write_text('operator change')
        self.cli('worktree', self.review, code=1)
        self.assertEqual((self.review / 'app/value').read_text(), 'operator change')
        self.assertEqual(self.before, self.state())

    def test_requires_approved_commit_and_direct_export_ref(self):
        self.source()
        self.mission()
        self.finish()
        exported = self.cli('export').strip()
        self.git('update-ref', exported, self.base)
        self.cli('worktree', self.review, code=6)
        self.git('update-ref', 'refs/heads/other', self.result)
        self.git('symbolic-ref', exported, 'refs/heads/other')
        self.cli('worktree', self.review, code=6)
        self.git('update-ref', '--no-deref', exported, self.result)
        (self.work / 'mission/review').write_text('APPROVE altered')
        self.cli('worktree', self.review, code=6)
        self.assertFalse(self.review.exists())

    def test_reconcile_linked_head_after_source_move(self):
        self.source()
        self.mission('HEAD')
        self.finish()
        self.git('-c', 'user.name=User', '-c', 'user.email=u@example.invalid',
                 'commit', '-qm', 'new upstream', cwd=self.link)
        self.before = self.state()
        self.cli('export', code=6)
        self.cli('reconcile', self.repo / 'wrong', code=1)
        self.assertFalse((self.repo / 'wrong').exists())
        next_workspace = self.root / 'reconciled'
        self.cli('reconcile', next_workspace)
        self.work = next_workspace
        self.finish()
        exported = self.cli('export').strip()
        self.assertEqual(self.git('rev-parse', exported + '^'),
                         self.git('rev-parse', 'HEAD', cwd=self.link))
        self.cli('worktree', self.review)
        self.assertEqual((self.review / 'staged').read_bytes(),
                         (self.link / 'staged').read_bytes())
        self.assertEqual((self.review / 'app/value').read_text(), '42\n')
        self.assertEqual(self.before, self.state())

    def test_integrate_only_recorded_free_branch_after_export(self):
        self.source('sha256')
        target = 'release/v1+fix'
        self.git('branch', target, self.base)
        self.mission(target)
        self.finish()
        self.cli('integrate', target, code=6)
        exported = self.cli('export').strip()
        self.verify_review()
        for other in ('HEAD', 'trunk', self.branch, 'release/v1+fix~0', exported):
            self.cli('integrate', other, code=6)
        self.assertEqual(self.git('rev-parse', target), self.base)
        for _ in range(2):
            self.assertIn(self.result, self.cli('integrate', target))
        self.assertEqual(self.git('rev-parse', target), self.result)
        self.assertEqual(self.git('rev-parse', target + '^'), self.base)
        self.assertEqual(self.before, self.state())

    def test_integrate_refuses_checkout_and_operations_in_progress(self):
        self.source()
        self.mission()
        self.finish()
        self.cli('export')
        self.cli('integrate', self.branch, code=6)
        self.assertEqual(self.before, self.state())
        self.git('update-ref', '--no-deref', 'HEAD', self.base, cwd=self.link)
        metadata = pathlib.Path(self.git('rev-parse', '--absolute-git-dir', cwd=self.link))
        for name in ('HEAD.lock', 'index.lock', 'BISECT_START', 'MERGE_HEAD'):
            marker = metadata / name
            marker.write_text('busy')
            self.cli('integrate', self.branch, code=6)
            self.assertEqual(marker.read_text(), 'busy')
            marker.unlink()
            self.assertEqual(self.git('rev-parse', self.branch), self.base)
        self.cli('integrate', self.branch)
        self.assertEqual(self.git('rev-parse', self.branch), self.result)
        self.assertEqual(self.git('rev-parse', 'HEAD', cwd=self.link), self.base)

    def test_integrate_refuses_symbolic_moved_or_unapproved_refs(self):
        self.source()
        self.git('branch', 'release', self.base)
        self.mission('release')
        self.finish()
        exported = self.cli('export').strip()
        target = 'refs/heads/release'
        self.git('symbolic-ref', target, 'refs/heads/trunk')
        self.cli('integrate', 'release', code=6)
        self.assertEqual(self.git('symbolic-ref', target), 'refs/heads/trunk')
        new = self.git('-c', 'user.name=User', '-c', 'user.email=u@example.invalid',
                       'commit-tree', 'HEAD^{tree}', '-p', self.base, '-m', 'upstream')
        self.git('update-ref', '--no-deref', target, new)
        self.cli('integrate', 'release', code=6)
        self.assertEqual(self.git('rev-parse', target), new)
        self.git('update-ref', target, self.base)
        self.git('update-ref', exported, new)
        self.cli('integrate', 'release', code=6)
        self.git('update-ref', exported, self.result)
        (self.work / 'mission/review').write_text('APPROVE altered')
        self.cli('integrate', 'release', code=6)
        self.assertEqual(self.git('rev-parse', target), self.base)
        self.assertEqual(self.before, self.state())

    def test_target_lock_blocks_concurrent_head_switches(self):
        self.source()
        self.git('branch', 'release', self.base)
        self.mission('release')
        self.finish()
        self.cli('export')
        self.git('config', 'core.filesRefLockTimeout', '6000')
        # Pause the update while Git's existing worktree HEAD locks are held.
        contended = self.repo / '.git/refs/heads/release.lock'
        heads = [pathlib.Path(self.git('rev-parse', '--absolute-git-dir', cwd=tree)) / 'HEAD.lock'
                 for tree in (self.repo, self.link)]
        contended.touch()
        with subprocess.Popen([projects.APP, 'integrate', 'release'], cwd=self.work, text=True,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE) as app:
            try:
                until = time.monotonic() + 5
                while not all(p.exists() for p in heads) and time.monotonic() < until:
                    if app.poll() is not None:
                        break
                    time.sleep(0.01)
                self.assertTrue(all(p.exists() for p in heads))
                self.assertEqual(self.git('rev-parse', 'release'), self.base)
            finally:
                contended.unlink()
            out, err = app.communicate(timeout=20)
            self.assertEqual(app.returncode, 0, (out, err))
        self.assertTrue(all(not p.exists() for p in heads))
        self.assertEqual(self.git('rev-parse', 'release'), self.result)
        self.assertEqual(self.before, self.state())

    def test_only_literal_branches_and_fresh_external_workspace(self):
        self.source()
        self.git('tag', 'refs/heads/ghost')
        for ref in ('ghost', 'HEAD~0', self.branch + '\n', '@{-1}', '--all', 'trunk..trunk'):
            self.mission(ref, code=2)
            self.assertFalse(self.work.exists())
        for parent in (self.repo, self.link):
            self.mission(dest=parent / 'private', code=1)
            self.assertFalse((parent / 'private').exists())
        self.assertEqual(self.before, self.state())


if __name__ == '__main__':
    unittest.main()
