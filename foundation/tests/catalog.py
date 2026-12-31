"""Compare the native resolver with the four historical data layers."""
import json
from pathlib import Path
import subprocess
import sys

directory=Path(__file__).resolve().parents[2]/'data'
def layer(suffix):
    return json.loads((directory/f'catalog{suffix}.json').read_bytes())

def check(provider,model,expected):
    result=subprocess.run(['./goshcoder','catalog',directory,provider,model],
                          capture_output=True,timeout=10)
    if expected is None:
        if result.returncode!=1 or result.stdout:
            raise RuntimeError((provider,model,'expected unavailable'))
    elif result.returncode or json.loads(result.stdout)!=expected:
        raise RuntimeError((provider,model,'catalog mismatch'))

models=layer('')
for provider,patches in layer('_overrides').items():
    for name,patch in patches.items():
        models[provider][name].update(patch)
for provider,entries in layer('_extra').items():
    for name,entry in entries.items():
        models.setdefault(provider,{}).setdefault(name,entry)
for provider,entries in layer('_retired').items():
    for name in entries:
        models[provider][name]=None
count=0
for provider,entries in models.items():
    removed=provider in {'github-copilot','openai-codex','grok-cli','meta-muse'}
    for name,entry in entries.items():
        check(provider,name,None if removed else entry)
        count+=1
        if '--all' not in sys.argv:
            break
check('unknown','gpt-4',None)
check('google','../invalid',None)
print(count,'entries checked across',len(models),'provider keys plus two missing lookups')
