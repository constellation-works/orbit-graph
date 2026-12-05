#!/usr/bin/env python3
"""Check explicit crate-relative references between top-level Rust units."""
import re
import sys
from pathlib import Path

# Strip comments and strings before looking for paths, retaining token boundaries.
TOKEN = re.compile(r'//[^\n]*|/\*.*?\*/|r#*".*?"#*|"(?:\\.|[^"\\])*"|[A-Za-z_][A-Za-z_0-9]*|::|\S', re.S)


def tokens(text):
    return [m.group() for m in TOKEN.finditer(text)
            if not m.group().startswith(('//', '/*', '"', 'r"', 'r#"'))]


def check(src):
    units = {p.stem if p.is_file() else p.name for p in src.iterdir()
             if (p.is_file() and p.suffix == '.rs' and p.stem not in ('lib', 'main'))
             or (p.is_dir() and (p / 'mod.rs').is_file())}
    edges = {name: set() for name in units}
    for name in sorted(units):
        root_file = src / (name + '.rs')
        files = [root_file] if root_file.is_file() else []
        if (src / name).is_dir():
            files += sorted((src / name).rglob('*.rs'))
        for path in files:
            if 'tests' in path.relative_to(src).parts:
                continue
            ts = tokens(path.read_text())
            relative = path.relative_to(src)
            depth = len(relative.parts) - (1 if path.name == 'mod.rs' else 0)
            for i in range(len(ts) - 2):
                if ts[i:i+2] == ['crate', '::']:
                    start = i + 2
                else:
                    start = i
                    for _ in range(depth):
                        if ts[start:start+2] != ['super', '::']:
                            break
                        start += 2
                    if start != i + 2 * depth or start >= len(ts):
                        continue
                    # A preceding super means this is an interior suffix, not a root path.
                    if i >= 2 and ts[i-2:i] == ['super', '::']:
                        continue
                target = ts[start]
                if target in units and target != name:
                    edges[name].add(target)
                elif target == '{':
                    group_depth = 1
                    for token in ts[start+1:]:
                        if token == '{':
                            group_depth += 1
                        elif token == '}':
                            group_depth -= 1
                            if group_depth == 0:
                                break
                        elif group_depth == 1 and token in units and token != name:
                            edges[name].add(token)
    active, done = [], set()
    def visit(node):
        if node in active:
            cycle = active[active.index(node):] + [node]
            print(f'dependency-direction: {src}: module cycle: {" -> ".join(cycle)}', file=sys.stderr)
            return False
        if node in done:
            return True
        active.append(node)
        ok = all([visit(other) for other in sorted(edges[node])])
        active.pop()
        done.add(node)
        return ok
    return all([visit(node) for node in sorted(units)])


if __name__ == '__main__':
    sys.exit(0 if all([check(path) for path in sorted(Path('crates').glob('*/src'))]) else 1)
