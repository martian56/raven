#!/usr/bin/env python3
"""Type-check every ```rust block in docs/guide with `raven check`.

Usage: python .github/tools/check_doc_blocks.py [--raven PATH] [FILE_OR_DIR ...]

A block that defines `fun main` at the top level is checked as written.
Otherwise its top-level declarations (imports, `fun`, `struct`, `enum`,
`impl`, attributes, ...) stay at module level and every other top-level line
is moved into a generated `fun main() { }`, so a snippet of bare statements
checks too. A block with a top-level `print` and no `fun main` is a script,
so it is checked as written instead. Top-level `let` and `var` lines go into that main first; if the
block fails that way they are tried again as module globals.

A block that imports a `github.com/...` package is skipped, since only rvpm
can resolve it. To skip another block that cannot stand alone (a signature listing, a fragment that
uses names from an earlier block, a deliberate compile error), put this
comment on the line right above its fence:

    <!-- check: skip -->
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
FENCE = re.compile(r"^(\s*)```(\w*)\s*$")
SKIP = "<!-- check: skip -->"
DECL = re.compile(
    r"^(pub\s+)?(import|from|fun|struct|enum|trait|impl|class|extern|type|const|macro|test)\b"
    r"|^@"
)
MAIN = re.compile(r"^(pub\s+)?fun\s+main\s*\(")
GLOBAL = re.compile(r"^(pub\s+)?(let|var)\b")
PACKAGE = re.compile(r'^\s*(import|from)\s+"github\.com/')


def extract(path):
    """Yield (line, code) for each checked rust block in a markdown file."""
    lines = path.read_text(encoding="utf-8").splitlines()
    i = 0
    while i < len(lines):
        m = FENCE.match(lines[i])
        if not m:
            i += 1
            continue
        indent, lang = m.group(1), m.group(2)
        start = i
        body = []
        i += 1
        while i < len(lines) and not re.match(r"^\s*```\s*$", lines[i]):
            line = lines[i]
            body.append(line[len(indent):] if line.startswith(indent) else line.lstrip())
            i += 1
        i += 1
        if lang != "rust":
            continue
        prev = start - 1
        while prev >= 0 and not lines[prev].strip():
            prev -= 1
        if prev >= 0 and lines[prev].strip() == SKIP:
            continue
        # A package import needs rvpm and the package; `raven check` cannot
        # resolve it on its own.
        if any(PACKAGE.match(l) for l in body):
            continue
        yield start + 1, "\n".join(body) + "\n"


def wrap(code, globals_ok):
    """Split a block into module items and a generated main body."""
    lines = code.splitlines()
    if any(MAIN.match(l) for l in lines):
        return code
    decls, stmts = [], []
    target = None
    pending = []
    for line in lines:
        top = line and not line[0].isspace() and line[0] != "}"
        if top and line.startswith("//"):
            pending.append(line)
            continue
        if top:
            is_decl = DECL.match(line) or (globals_ok and GLOBAL.match(line))
            target = decls if is_decl else stmts
        if target is None:
            target = stmts
        target.extend(pending)
        pending = []
        target.append(line)
    stmts.extend(pending)
    out = decls + ["", "fun main() {"] + ["    " + l if l else l for l in stmts] + ["}"]
    return "\n".join(out) + "\n"


SCRIPT_STMT = re.compile(r"^print\(")


def is_script(code):
    """A block with top-level `print` and no `fun main` reads as a script."""
    lines = code.splitlines()
    return not any(MAIN.match(l) for l in lines) and any(SCRIPT_STMT.match(l) for l in lines)


def check(raven, workdir, md, line, code):
    if is_script(code):
        path = Path(workdir) / f"{md.stem}_{line}_script.rv"
        path.write_text(code, encoding="utf-8")
        proc = subprocess.run(
            [raven, "check", str(path)], capture_output=True, text=True, cwd=workdir
        )
        if proc.returncode != 0:
            return (
                f"{md.relative_to(ROOT)}:{line}: block does not check as a script:\n"
                f"{code}\n{proc.stdout + proc.stderr}"
            )
        return None
    variants = [wrap(code, False)]
    if any(GLOBAL.match(l) for l in code.splitlines()):
        variants.append(wrap(code, True))
    path = Path(workdir) / f"{md.stem}_{line}.rv"
    first = None
    for src in variants:
        path.write_text(src, encoding="utf-8")
        proc = subprocess.run(
            [raven, "check", str(path)], capture_output=True, text=True, cwd=workdir
        )
        if proc.returncode == 0:
            return None
        if first is None:
            first = (src, proc.stdout + proc.stderr)
    src, out = first
    return f"{md.relative_to(ROOT)}:{line}: block does not check, as checked:\n{src}\n{out}"


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--raven", default=os.environ.get("RAVEN", "raven"))
    ap.add_argument("paths", nargs="*", default=[str(ROOT / "docs" / "guide")])
    args = ap.parse_args()
    raven = str(Path(shutil.which(args.raven) or args.raven).resolve())

    files = []
    for p in map(Path, args.paths):
        files.extend(sorted(p.rglob("*.md")) if p.is_dir() else [p])
    jobs = [(md.resolve(), line, code) for md in files for line, code in extract(md)]

    with tempfile.TemporaryDirectory() as work:
        with ThreadPoolExecutor(max_workers=os.cpu_count() or 4) as pool:
            failures = [f for f in pool.map(lambda j: check(raven, work, *j), jobs) if f]

    for f in failures:
        print(f)
    print(f"{len(jobs) - len(failures)}/{len(jobs)} blocks check")
    return 1 if failures else 0


if __name__ == "__main__":
    sys.exit(main())
