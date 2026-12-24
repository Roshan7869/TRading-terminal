#!/usr/bin/env python3
"""Catalogue the strategies of an algotrading checkout without importing them.

Everything is read with `ast`, so no strategy code runs.
"""

import argparse
import ast
import json
import sys
from pathlib import Path

FIELDS = ("timeframe", "can_short", "stoploss", "minimal_roi", "trailing_stop",
          "startup_candle_count", "INTERFACE_VERSION")


def strategy_files(root, generated=True, archived=True):
    """Yield the .py files under user_data/strategies, top level first."""
    base = Path(root) / "user_data" / "strategies"
    if not base.is_dir():
        raise FileNotFoundError(f"no strategy folder at {base}")
    yield from sorted(base.glob("*.py"))
    extra = []
    if generated:
        extra.append(base / "generated")
    if archived:
        extra.append(base / "_archived")
    for folder in extra:
        yield from sorted(folder.rglob("*.py"))
    # Research sub-folders (ssrn-*) hold strategies too.
    for folder in sorted(base.glob("ssrn-*")):
        yield from sorted(folder.rglob("*.py"))


def _name(node):
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return node.attr
    return None


def _classes(path):
    try:
        tree = ast.parse(path.read_text(encoding="utf-8", errors="replace"))
    except (SyntaxError, ValueError):
        return []
    found = []
    for node in tree.body:
        if not isinstance(node, ast.ClassDef):
            continue
        attrs = {}
        for stmt in node.body:
            if isinstance(stmt, ast.Assign):
                targets, value = stmt.targets, stmt.value
            elif isinstance(stmt, ast.AnnAssign) and stmt.value is not None:
                targets, value = [stmt.target], stmt.value
            else:
                continue
            for target in targets:
                if isinstance(target, ast.Name) and target.id in FIELDS:
                    try:
                        attrs[target.id] = ast.literal_eval(value)
                    except (ValueError, TypeError, SyntaxError, MemoryError, RecursionError):
                        attrs[target.id] = None  # computed, not a literal
        found.append((node.name, [_name(b) for b in node.bases], attrs))
    return found


def catalogue(root, generated=True, archived=True):
    base = Path(root) / "user_data" / "strategies"
    classes = []
    for path in strategy_files(root, generated, archived):
        for name, bases, attrs in _classes(path):
            classes.append((path, name, bases, attrs))

    by_name = {}
    for entry in classes:
        by_name.setdefault(entry[1], entry)

    def resolve(entry, seen):
        """Return inherited attributes if the class derives from IStrategy."""
        _, name, bases, attrs = entry
        if "IStrategy" in bases:
            return dict(attrs)
        for parent in bases:
            if parent in by_name and parent not in seen:
                inherited = resolve(by_name[parent], seen | {name})
                if inherited is not None:
                    inherited.update(attrs)
                    return inherited
        return None

    out = []
    for path, name, bases, attrs in classes:
        merged = resolve((path, name, bases, attrs), {name})
        if merged is None:
            continue
        rel = path.relative_to(base)
        parts = rel.parts[:-1]
        item = {
            "name": name,
            "file": rel.as_posix(),
            "archived": "_archived" in parts,
            "quarantined": any(p.startswith(("lookahead_", "quarantine")) for p in parts),
            "generated": "generated" in parts,
        }
        for field in FIELDS:
            item[field] = merged.get(field)
        out.append(item)
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--algotrading", required=True)
    parser.add_argument("--no-generated", action="store_true")
    parser.add_argument("--no-archived", action="store_true")
    args = parser.parse_args(argv)
    items = catalogue(args.algotrading, not args.no_generated, not args.no_archived)
    json.dump({"schema": "flowsurface-strategy-catalogue-v1", "strategies": items},
              sys.stdout, indent=1)
    print()


if __name__ == "__main__":
    main()
