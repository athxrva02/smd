#!/usr/bin/env python3
"""Validate SMD wire schemas, examples, and repository Markdown references.

Install requirements-check-spec.txt first. This validates documentation contracts;
it does not imply the implementation supports every specified mutation yet.
"""

from __future__ import annotations

import copy
import hashlib
import json
import re
import sys
from pathlib import Path
from urllib.parse import unquote

from jsonschema import Draft202012Validator


ROOT = Path(__file__).resolve().parent.parent


def load_json(path: Path) -> object:
    def reject_duplicate_keys(pairs: list[tuple[str, object]]) -> dict:
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError(f"duplicate JSON key {key!r} in {path}")
            result[key] = value
        return result

    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=reject_duplicate_keys)


def sample(schema: dict, key: str = "") -> object:
    """Construct shape checks for every operation branch (not semantic fixtures)."""
    if "const" in schema:
        return schema["const"]
    if "enum" in schema:
        return schema["enum"][0]
    if "anyOf" in schema:
        return sample(schema["anyOf"][0], key)
    if schema.get("type") == "object":
        return {name: sample(schema["properties"][name], name) for name in schema["required"]}
    if schema.get("type") == "array":
        return [sample(schema["items"], key)]
    if schema.get("type") == "integer":
        return schema.get("minimum", 0)
    if schema.get("type") == "boolean":
        return True
    pattern = schema.get("pattern", "")
    if pattern.startswith("^r:"):
        return "r:00000000-0000-4000-8000-000000000004:11"
    if pattern:
        return pattern.split("_")[0].removeprefix("^") + "_00000000-0000-4000-8000-000000000001"
    if key in {"path", "new_path"}:
        return "docs/example.md"
    return "example content"


def check_contracts() -> None:
    for name in ("proposal", "commit"):
        schema = load_json(ROOT / f"spec/schemas/{name}.schema.json")
        Draft202012Validator.check_schema(schema)
        validator = Draft202012Validator(schema)
        example = load_json(ROOT / f"spec/examples/{name}.json")
        validator.validate(example)
        assert not validator.is_valid(dict(example, unexpected_field=True))
        for field in schema["required"]:
            missing = dict(example)
            del missing[field]
            assert not validator.is_valid(missing), f"missing required field accepted: {field}"
        if name == "proposal":
            for branch in schema["properties"]["operations"]["items"]["oneOf"]:
                operation = sample(branch)
                payload = dict(example, operations=[operation])
                validator.validate(payload)
                malformed = copy.deepcopy(payload)
                malformed["operations"][0]["unexpected_field"] = True
                assert not validator.is_valid(malformed)
            malformed = copy.deepcopy(example)
            malformed["operations"][0]["type"] = "unknown_operation"
            assert not validator.is_valid(malformed)
        print(f"{name}: schema, example, required fields and closed mutation shape passed")


def check_markdown() -> None:
    paths = [*sorted(ROOT.glob("*.md")), *sorted((ROOT / "spec").rglob("*.md")), *sorted((ROOT / "planning").rglob("*.md")), *sorted((ROOT / "docs").rglob("*.md")), *sorted((ROOT / "tests/fixtures").rglob("*.md"))]
    for path in paths:
        text = path.read_text(encoding="utf-8")
        assert sum(line.startswith("```") for line in text.splitlines()) % 2 == 0, f"unclosed fence in {path}"
        for link in re.findall(r"\[[^\]]*\]\(([^)]+)\)", text):
            target = link.strip("<>").split("#", 1)[0]
            if not target or re.match(r"[a-zA-Z][a-zA-Z0-9+.-]*:", target):
                continue
            target = unquote(target)
            assert not Path(target).is_absolute(), f"nonportable repository link: {path}: {link}"
            assert (path.parent / target).exists(), f"broken link: {path}: {link}"
    print(f"Markdown: {len(paths)} files have balanced fences and resolvable local links")


def check_corpus() -> None:
    path = ROOT / "tests/fixtures/commonmark/spec-0.31.2.json"
    expected = "d431b29d97b6f73e69d547109cf5081578fac931e72afe95639ebe766c1b2a20"
    assert hashlib.sha256(path.read_bytes()).hexdigest() == expected, "CommonMark corpus checksum changed"
    assert len(load_json(path)) == 652, "CommonMark example count changed"
    assert (ROOT / "LICENSES/CC-BY-SA-4.0.txt").is_file(), "missing corpus license"
    print("CommonMark: pinned corpus SHA-256 and 652 examples verified")


if __name__ == "__main__":
    try:
        check_contracts()
        check_markdown()
        check_corpus()
    except Exception as error:
        print(f"Specification check failed: {error}", file=sys.stderr)
        raise SystemExit(1) from error
