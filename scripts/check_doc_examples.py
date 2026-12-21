#!/usr/bin/env python3
"""Check JSON examples in the user documentation for syntax and profile references."""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOCUMENTS = ("docs/guide.md",)
ROLES = ("coder", "advisor", "lead")


def check_document(relative_path):
    text = (ROOT / relative_path).read_text(encoding="utf-8")
    blocks = re.findall(r"```json\n(.*?)\n```", text, re.S)
    if not blocks:
        raise ValueError(f"{relative_path}: no JSON example found")
    for index, block in enumerate(blocks, 1):
        data = json.loads(block)
        if "schemaVersion" not in data:
            continue
        if data["schemaVersion"] != 3:
            raise ValueError(
                f"{relative_path}: block {index} uses schema {data['schemaVersion']}, expected 3"
            )
        missing = [
            role
            for role in ROLES
            if not (data.get(role, {}).get("provider") and data[role].get("model"))
        ]
        if missing:
            raise ValueError(
                f"{relative_path}: block {index} names no model for: {', '.join(missing)}"
            )
        print(f"{relative_path}: block {index}: valid schema v3 team file")


def main():
    try:
        for document in DOCUMENTS:
            check_document(document)
    except (OSError, ValueError, json.JSONDecodeError) as error:
        print(f"documentation example check failed: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
