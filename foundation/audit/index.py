"""Rebuild the historical indexes directly from pinned Git objects."""
import hashlib
import json
import re
import subprocess
from pathlib import Path

PINS = {
    "v2.3.6": "2215d50205610e9b1eca3bbaaaa977b5b876864a",
    "v2.4.3": "631603d2b9d16f253ef05cff72b6b2e599917236",
    "v3.0.2": "ec816be95424e654d57e05d63f29e7a369b0eed0",
}
ROOT = Path(__file__).resolve().parent
TEST = re.compile(r"#\[(?:\w+::)?test\b[^\]]*\]\s*(?:#\[[^\]]*\]\s*)*(?:async )?fn (\w+)")


def git(*args, data=None):
    return subprocess.check_output(["git", "--no-replace-objects", *args], cwd=ROOT, input=data)


def sources(revision):
    entries = {}
    for entry in git("ls-tree", "-rz", "--full-tree", revision).split(b"\0"):
        if not entry:
            continue
        header, path = entry.split(b"\t", 1)
        _, kind, oid = header.split()
        if kind != b"blob":
            raise ValueError(f"Unsupported entry {path!r}")
        entries[path.decode()] = oid
    names = sorted(entries)
    batch = git("cat-file", "--batch", data=b"".join(entries[n]+b"\n" for n in names))
    offset = 0
    for name in names:
        end = batch.index(b"\n", offset)
        oid, kind, size = batch[offset:end].split()
        offset = end + 1 + int(size)
        if oid != entries[name] or kind != b"blob" or batch[offset:offset+1] != b"\n":
            raise ValueError(f"Invalid Git object for {name}")
        yield name, batch[end+1:offset]
        offset += 1


def rebuild():
    outputs = {"providers": [], "config": []}
    for tag, revision in PINS.items():
        if git("rev-parse", "--verify", f"refs/tags/{tag}^{{commit}}").decode().strip() != revision:
            raise ValueError(f"Unexpected revision for {tag}")
        files = outputs[tag] = [("revision", revision)]
        tests = outputs[tag+"-tests"] = []
        for name, raw in sources(revision):
            files.append((name, len(raw.splitlines()), hashlib.sha256(raw).hexdigest()))
            if name.endswith(".rs"):
                tests.extend((name, m[1]) for m in TEST.finditer(raw.decode()))
            if tag != "v2.4.3":
                continue
            path = Path(name)
            if path.parent == Path("src") and path.suffix == ".rs":
                for m in re.finditer(r"pub struct (\w+)\s*\{(.*?)\n\}", raw.decode(), re.S):
                    fields = re.findall(r"^\s*pub (\w+):", m[2], re.M)
                    if fields:
                        outputs["config"].append((path.stem, m[1], ",".join(fields)))
            if path.parent == Path("data") and path.suffix == ".json":
                for key, entries in sorted(json.loads(raw).items()):
                    outputs["providers"].append((path.name, key, len(entries)))
        print(tag, len(files)-1, "files,", len(tests), "test declarations")
    for name, rows in outputs.items():
        (ROOT / (name+".tsv")).write_text("".join("\t".join(map(str, row))+"\n" for row in rows))


if __name__ == "__main__":
    rebuild()
