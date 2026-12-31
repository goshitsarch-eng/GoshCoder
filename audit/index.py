"""Rebuild historical indexes from detached checkouts. Run from project root."""
import hashlib, json, re, subprocess
from pathlib import Path
root = Path('../gc-references')
for tag in ('v2.3.6','v2.4.3','v3.0.2'):
    base=root/tag
    revision=subprocess.check_output(['git','-C',base,'rev-parse','HEAD'],text=True).strip()
    with open('audit/'+tag+'.tsv','w') as files, open('audit/'+tag+'-tests.tsv','w') as tests:
        print('revision',revision,sep='\t',file=files)
        for name in sorted(subprocess.check_output(['git','-C',base,'ls-files'],text=True).splitlines()):
            raw=(base/name).read_bytes()
            print(name,len(raw.splitlines()),hashlib.sha256(raw).hexdigest(),sep='\t',file=files)
            if name.endswith('.rs'):
                source=raw.decode()
                for m in re.finditer(r'#\[(?:\w+::)?test\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:async )?fn (\w+)',source):
                    print(name,m[1],sep='\t',file=tests)
base=root/'v2.4.3'
with open('audit/config.tsv','w') as out:
    for p in sorted((base/'src').glob('*.rs')):
        for m in re.finditer(r'pub struct (\w+)\s*\{(.*?)\n\}',p.read_text(),re.S):
            fields=re.findall(r'^\s*pub (\w+):',m[2],re.M)
            if fields: print(p.stem,m[1],','.join(fields),sep='\t',file=out)
with open('audit/providers.tsv','w') as out:
    for f in sorted((base/'data').glob('*.json')):
        for key, entries in sorted(json.loads(f.read_text()).items()):
            print(f.name,key,len(entries),sep='\t',file=out)
