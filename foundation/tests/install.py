"""Exercise private installation and optional in-place replacement in a disposable clone."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys

root=Path(sp.check_output(['sh','tests/fixture.sh'],text=True).strip())
current=Path(sys.argv[2]).resolve() if len(sys.argv)==3 else Path('goshcoder').resolve()
previous=Path(sys.argv[1]).resolve() if len(sys.argv)>=2 else current
target=root.parent/'bin'/'goshcoder'


def install(source):
    staging=target.with_suffix('.new')
    shutil.copyfile(source,staging)
    staging.chmod(0o700)
    if hashlib.sha256(staging.read_bytes()).digest()!=hashlib.sha256(source.read_bytes()).digest():
        raise RuntimeError('copy mismatch')
    os.replace(staging,target)


def cli(*args):
    return sp.check_output([target,*args],cwd=root,timeout=20)


try:
    target.parent.mkdir(mode=0o700)
    install(previous)
    for action in ['setup','step','authorize','step','step']:
        cli(action)
    before=json.loads(cli('status','--json'))
    if before['phase']!='verified':
        raise RuntimeError('expected verified mission')
    install(current)
    after=json.loads(cli('status','--json'))
    for key in ('mission','phase','requests','event','head','base'):
        if before[key]!=after[key]:
            raise RuntimeError('journal changed during replacement')
    if not after['policyMatches'] or not after['verificationCurrent'] or after['approvalCurrent']:
        raise RuntimeError('incorrect evidence state')
    cli('run')
    final=json.loads(cli('status','--json'))
    if final['phase']!='merged' or not final['approvalCurrent']:
        raise RuntimeError('missing final review')
    if sp.check_output(['git','show','main:solution.txt'],cwd=root)!=b'42\n':
        raise RuntimeError('incorrect installed output')
    print('PASS private install, verified resume, independent review and local integration')
finally:
    shutil.rmtree(root.parent)
