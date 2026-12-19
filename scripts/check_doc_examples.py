#!/usr/bin/env python3
"""Check JSON examples in the user documentation for syntax and profile references."""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DOCUMENTS = ("docs/auto-mode-guide.md", "docs/guide.md")


def check_document(relative_path):
    text = (ROOT / relative_path).read_text(encoding="utf-8")
    blocks = re.findall(r"```json\n(.*?)\n```", text, re.S)
    if not blocks:
        raise ValueError(f"{relative_path}: no JSON example found")
    for index, block in enumerate(blocks, 1):
        data = json.loads(block)
        if "version" not in data:
            continue
        if data["version"] != 2:
            raise ValueError(
                f"{relative_path}: block {index} uses schema {data['version']}, expected 2"
            )
        profiles = data.get("profiles", {})
        if not isinstance(profiles, dict):
            raise ValueError(f"{relative_path}: block {index} has invalid profiles")
        references = []
        for section, key in (
            ("audit", "auditProfile"),
            ("audit", "hardeningProfile"),
            ("audit", "returnProfile"),
            ("escalation", "specialistProfile"),
            ("decision", "conservativeFallbackProfile"),
        ):
            value = data.get(section, {}).get(key)
            if value:
                references.append((f"{section}.{key}", value))
        for name, profile in profiles.items():
            for fallback in profile.get("fallbackProfiles", []):
                references.append((f"profiles.{name}.fallbackProfiles", fallback))
        missing = [f"{field}={value}" for field, value in references if value not in profiles]
        if missing:
            raise ValueError(
                f"{relative_path}: block {index} has unresolved references: {', '.join(missing)}"
            )
        print(
            f"{relative_path}: block {index}: valid schema v2 JSON; "
            f"profiles={sorted(profiles)}; unresolved references=0"
        )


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
