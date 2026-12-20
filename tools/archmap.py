#!/usr/bin/env python3
"""Architecture map: reads the three crates and `tools/archmap.toml`, writes one self-contained page.

Everything on the map comes from the code except the groups, box names and flows in the TOML.
Boxes own files by longest path prefix. An edge is a path in production code (a file stops counting
at its `#[cfg(test)] mod`) that resolves, through `use` aliases, child modules, globs and `pub use`
re-exports, to an item defined in another box. External crates are left out, as are test-only
modules. Exits 1, after writing the page, when a check fails: a production file no box owns, a group
missing from the layout, a flow anchor that no longer names a function, or too many two-way pairs.

Usage: archmap.py [OUTPUT.html]   (default docs/development/architecture.html)
"""

import json
import os
import re
import subprocess
import sys
import tomllib
from collections import defaultdict
from functools import lru_cache

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRATES = {"supervisor": "supervisor/src", "renderer": "renderer/src", "shared": "shared/src"}
TEST_MOD = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*([;{])")
CFG_TEST = re.compile(r"^\s*#\[cfg\(test\)\]")
USE = re.compile(r"^\s*(pub(?:\([^)]*\))?\s+)?use\s+(.*?);", re.S | re.M)
# A path in code: its head must not follow `::` or a word character, and types (uppercase heads)
# are skipped because their `use` already counts.
BODY_PATH = re.compile(r"(?<![\w:$])([a-z_]\w*)((?:::\w+)+)")
ITEM = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:unsafe|async|const|extern\s+\"C\")\s+)*"
                  r"(?:fn|struct|enum|trait|type|const|static|union|mod)\s+(\w+)", re.M)
MACRO = re.compile(r"macro_rules!\s*(\w+)\s*\{")
PUB_IN = re.compile(r"pub\(in [^)]*\)")
LINE_COMMENT = re.compile(r"//.*")
STRING = re.compile(r'"(?:\\.|[^"\\])*"')
CHAR = re.compile(r"'(?:\\.|[^'\\])'")


def rel(path):
    return os.path.relpath(path, ROOT)


def production_text(path):
    """The file's lines up to its `#[cfg(test)] mod ... {`."""
    lines = open(path, encoding="utf-8").read().split("\n")
    out = []
    for i, line in enumerate(lines):
        if CFG_TEST.match(line) and i + 1 < len(lines) and (m := TEST_MOD.match(lines[i + 1])) and m.group(2) == "{":
            break
        out.append(line)
    return out


def code_text(path):
    """Production text with comments, strings and char literals blanked."""
    return "\n".join(LINE_COMMENT.sub("", STRING.sub('""', CHAR.sub("' '", line))) for line in production_text(path))


def module_files():
    """Every production `.rs` file: `cfg(test)` child modules (`mod x;`) and what they own are dropped."""
    test_only = set()
    files = []
    for crate, src in CRATES.items():
        for dirpath, dirnames, filenames in os.walk(os.path.join(ROOT, src)):
            dirnames.sort()
            for name in sorted(filenames):
                if name.endswith(".rs"):
                    files.append(os.path.join(dirpath, name))
    production = set()
    for path in files:
        lines = open(path, encoding="utf-8").read().split("\n")
        base = os.path.dirname(path) if os.path.basename(path) in ("mod.rs", "lib.rs", "main.rs") else path[:-3]
        for i, line in enumerate(lines):
            if (m := TEST_MOD.match(line)) and m.group(2) == ";":
                attrs = []
                for prev in reversed(lines[:i]):
                    if not prev.strip().startswith("#"):
                        break
                    attrs.append(prev)
                # A `cfg(test)` declaration paired with a `cfg(not(test))` one is still production code.
                bucket = test_only if any(CFG_TEST.match(a) for a in attrs) else production
                bucket.add(os.path.join(base, m.group(1)))
    test_only -= production
    keep = []
    for path in files:
        stem = path[:-3] if not path.endswith("/mod.rs") else os.path.dirname(path)
        if any(stem == t or stem.startswith(t + "/") for t in test_only):
            continue
        keep.append(path)
    return keep


def module_path(path):
    """`renderer/src/layout/scene/pass.rs` -> ("renderer", ["layout", "scene", "pass"])."""
    for crate, src in CRATES.items():
        prefix = os.path.join(ROOT, src) + "/"
        if path.startswith(prefix):
            parts = path[len(prefix) : -3].split("/")
            if parts[-1] in ("mod", "lib", "main"):
                parts = parts[:-1]
            return crate, parts
    raise ValueError(path)


@lru_cache(maxsize=None)
def walk_modules(crate, segments):
    """Walks `segments` (a tuple) down `crate`'s module tree; returns (file, leftover segments)."""
    segments = list(segments)
    src = os.path.join(ROOT, CRATES[crate])
    base = os.path.join(src, "main.rs" if crate != "shared" else "lib.rs")
    here = src
    for i, seg in enumerate(segments):
        if os.path.isfile(os.path.join(here, seg + ".rs")):
            base = os.path.join(here, seg + ".rs")
            here = os.path.join(here, seg)
        elif os.path.isfile(os.path.join(here, seg, "mod.rs")):
            here = os.path.join(here, seg)
            base = os.path.join(here, "mod.rs")
        else:
            return base, tuple(segments[i:])
    return base, ()


def expand_use(tree):
    """`a::{self, c::{d, e as f}}` -> [(["a"], "a"), (["a", "c", "d"], "d"), (["a", "c", "e"], "f")]."""
    tree = re.sub(r"\s+", " ", tree).strip()

    def split(s):
        depth, cur, out = 0, "", []
        for ch in s:
            if ch == "," and depth == 0:
                out.append(cur)
                cur = ""
                continue
            depth += ch == "{"
            depth -= ch == "}"
            cur += ch
        if cur.strip():
            out.append(cur)
        return out

    def walk(prefix, s):
        s = s.strip()
        if "{" in s:
            head, _, rest = s.partition("{")
            for part in split(rest[: rest.rindex("}")]):
                yield from walk(prefix + head.replace(" ", ""), part)
            return
        path, _, alias = s.partition(" as ")
        segs = [x for x in (prefix + path.replace(" ", "")).split("::") if x]
        if segs and segs[-1] == "self":
            segs = segs[:-1]
        if segs:
            yield segs, (alias.strip() or segs[-1])

    return list(walk("", tree))


class Module:
    """One file's names: its `use` bindings, globs, re-exports and defined items."""

    def __init__(self, path):
        self.path = path
        self.crate, self.mod = module_path(path)
        text = PUB_IN.sub("pub", code_text(path))
        self.imports, self.globs, self.reexports, self.pub_globs = {}, [], {}, []
        self.use_paths = []
        for m in USE.finditer(text):
            public = bool(m.group(1))
            for segs, name in expand_use(m.group(2)):
                if segs[-1] == "*":
                    (self.pub_globs if public else self.globs).append(segs[:-1])
                    self.use_paths.append(segs)
                    continue
                self.imports[name] = segs
                if public:
                    self.reexports[name] = segs
                self.use_paths.append(segs)
        self.body = USE.sub("", text)
        self.defined = set(ITEM.findall(self.body)) | set(MACRO.findall(self.body))
        # A `#[macro_export]` macro whose body calls `$crate::log` belongs to the log module.
        self.macro_home = {}
        for m in MACRO.finditer(self.body):
            depth, i = 1, m.end()
            while depth and i < len(self.body):
                depth += {"{": 1, "}": -1}.get(self.body[i], 0)
                i += 1
            if "$crate::log::" in self.body[m.end() : i]:
                self.macro_home[m.group(1)] = "log"


class Resolver:
    def __init__(self, files):
        self.modules = {p: Module(p) for p in files}
        self.memo = {}

    def module(self, crate, segs):
        path, left = walk_modules(crate, tuple(segs))
        return (self.modules.get(path), list(left))

    def has_child(self, mod, name):
        return not walk_modules(mod.crate, tuple(mod.mod + [name]))[1]

    def absolute(self, mod, segs, depth=0):
        """A path as written in `mod`, made crate-absolute: (crate, segments), or None if external."""
        key = (mod.path, tuple(segs))
        if key not in self.memo:
            self.memo[key] = None  # a cycle of aliases resolves to nothing
            self.memo[key] = self._absolute(mod, list(segs), depth)
        return self.memo[key]

    def _absolute(self, mod, segs, depth):
        if depth > 8 or not segs:
            return None
        head = segs[0]
        if head == "crate":
            return mod.crate, segs[1:]
        if head in ("super", "self"):
            base = list(mod.mod)
            rest = list(segs)
            while rest and rest[0] in ("super", "self"):
                if rest.pop(0) == "super" and base:
                    base.pop()
            return mod.crate, base + rest
        if head == "shared" and mod.crate != "shared":
            return "shared", segs[1:]
        if self.has_child(mod, head):
            return mod.crate, mod.mod + segs
        if head in mod.imports and mod.imports[head] != segs:
            target = self.absolute(mod, mod.imports[head], depth + 1)
            return (target[0], target[1] + segs[1:]) if target else None
        for glob in mod.globs + mod.pub_globs:
            target = self.absolute(mod, glob, depth + 1)
            if not target:
                continue
            g, left = self.module(*target)
            if g is None or left:
                continue
            if self.has_child(g, head) or head in g.defined or head in g.imports:
                return self.absolute(g, segs, depth + 1) if head in g.imports else (target[0], target[1] + segs)
        return None

    def definition(self, crate, segs, depth=0):
        """Follows `pub use` re-exports to the file that defines `segs`: (file, item), or None."""
        mod, left = self.module(crate, segs)
        if mod is None or depth > 8:
            return None
        if not left:
            return mod.path, (segs[-1] if segs else "")
        item = left[0]
        if item in mod.macro_home and (home := self.module(mod.crate, [mod.macro_home[item]])[0]):
            return home.path, item
        if item in mod.defined:
            return mod.path, item
        # A private `use` in a parent is visible to its children too (`crate::send_frame_logged`).
        if item in mod.imports:
            target = self.absolute(mod, mod.imports[item])
            return self.definition(target[0], target[1] + left[1:], depth + 1) if target else None
        for glob in mod.pub_globs + mod.globs:
            target = self.absolute(mod, glob)
            if target:
                found = self.definition(target[0], target[1] + left, depth + 1)
                if found:
                    return found
        return mod.path, item

    def references(self, path):
        """(defining file, item) for every path in `path`'s production code that leaves the file."""
        mod = self.modules[path]
        raw = [(segs, True) for segs in mod.use_paths]
        raw.extend(([m.group(1)] + m.group(2).split("::")[1:], False) for m in BODY_PATH.finditer(mod.body))
        out = []
        for segs, from_use in raw:
            glob = segs[-1] == "*"
            target = self.absolute(mod, segs[:-1] if glob else segs)
            if not target:
                continue
            # `use a::b` binding a module is only a prefix; the body paths through it are the uses.
            if from_use and not glob and not self.module(*target)[1]:
                continue
            found = self.definition(*target)
            if found and found[0] != path:
                out.append((found[0], f"{found[1]}::* (glob)" if glob else found[1]))
        return out


def code_lines(path):
    return sum(1 for line in production_text(path) if line.strip() and not line.strip().startswith("//"))


def main():
    out_path = sys.argv[1] if len(sys.argv) > 1 else os.path.join(ROOT, "docs/development/architecture.html")
    cfg = tomllib.load(open(os.path.join(ROOT, "tools/archmap.toml"), "rb"))
    groups = cfg["group"]
    group_ids = {g["id"] for g in groups}
    boxes = cfg["box"]
    checks = []

    placed = [g for row in cfg["layout"]["rows"] for col in row for g in col]
    for g in group_ids:
        if placed.count(g) != 1:
            checks.append(("fail", f"Group {g} appears {placed.count(g)} times in [layout] rows, not once"))
    for g in placed:
        if g not in group_ids:
            checks.append(("fail", f"[layout] names unknown group {g}"))

    prefixes = []
    for i, box in enumerate(boxes):
        if box["group"] not in group_ids:
            sys.exit(f"archmap.toml: box {box['name']!r} names unknown group {box['group']!r}")
        for p in box["paths"]:
            if not os.path.exists(os.path.join(ROOT, p)):
                checks.append(("fail", f"Box {box['name']} names a missing path {p}"))
            prefixes.append((p.rstrip("/"), i))
    prefixes.sort(key=lambda x: -len(x[0]))

    def owner(path):
        r = rel(path)
        for p, i in prefixes:
            if r == p or r.startswith(p + "/"):
                return i
        return None

    files = module_files()
    unowned = []
    box_files = defaultdict(list)
    for path in files:
        i = owner(path)
        if i is None:
            unowned.append(rel(path))
        else:
            box_files[i].append(path)
    if unowned:
        checks.append(("fail", f"{len(unowned)} production files belong to no box: " + ", ".join(unowned[:12])))
    else:
        checks.append(("pass", f"All {len(files)} production files belong to a box"))

    resolver = Resolver(files)
    edges = defaultdict(lambda: {"items": defaultdict(int), "files": set()})
    for path in files:
        src = owner(path)
        if src is None:
            continue
        for target, item in resolver.references(path):
            dst = owner(target)
            if dst is None or dst == src:
                continue
            e = edges[(src, dst)]
            e["items"][item] += 1
            e["files"].add(rel(path))

    # Cycles: strongly connected components over boxes.
    adj = defaultdict(set)
    for s, d in edges:
        adj[s].add(d)
    index, low, on, stack, sccs, counter = {}, {}, set(), [], [], [0]

    def strong(v):
        index[v] = low[v] = counter[0]
        counter[0] += 1
        stack.append(v)
        on.add(v)
        for w in adj[v]:
            if w not in index:
                strong(w)
                low[v] = min(low[v], low[w])
            elif w in on:
                low[v] = min(low[v], index[w])
        if low[v] == index[v]:
            comp = []
            while True:
                w = stack.pop()
                on.discard(w)
                comp.append(w)
                if w == v:
                    break
            sccs.append(comp)

    sys.setrecursionlimit(10000)
    for v in range(len(boxes)):
        if v not in index:
            strong(v)
    comp_of = {v: ci for ci, comp in enumerate(sccs) for v in comp}
    cycles = [sorted(c) for c in sccs if len(c) > 1]
    # Mutual pairs: the concrete two-way edges a reader can act on.
    mutual = sorted({tuple(sorted(k)) for k in edges if (k[1], k[0]) in edges})

    # Longest chain in the condensation, counted in boxes.
    memo = {}

    def depth(c):
        if c not in memo:
            memo[c] = 1 + max(
                (depth(comp_of[w]) for v in sccs[c] for w in adj[v] if comp_of[w] != c), default=0
            )
        return memo[c]

    longest = max((depth(c) for c in range(len(sccs))), default=0)
    limit = cfg.get("max_mutual_pairs")
    if limit is not None:
        state = "pass" if len(mutual) <= limit else "fail"
        checks.append((state, f"{len(mutual)} two-way box pairs (limit {limit} in archmap.toml)"))

    # Flows: each anchor must still name a function in its file.
    flows = []
    for flow in cfg.get("flow", []):
        steps = []
        for step in flow["step"]:
            file, _, fn = step["anchor"].partition("::")
            full = os.path.join(ROOT, file)
            line = None
            if os.path.isfile(full):
                for n, text in enumerate(production_text(full), 1):
                    if re.search(rf"\bfn\s+{re.escape(fn)}\b", text):
                        line = n
                        break
            if line is None:
                checks.append(("fail", f"Flow {flow['title']!r}: {step['anchor']} not found"))
            box = owner(full) if os.path.isfile(full) else None
            steps.append({"title": step["title"], "note": step.get("note", ""), "file": file, "fn": fn,
                          "line": line, "box": box})
        flows.append({"title": flow["title"], "steps": steps})
    if not any(c[0] == "fail" and c[1].startswith("Flow") for c in checks):
        checks.append(("pass", f"All {sum(len(f['steps']) for f in flows)} flow anchors resolve"))

    # The wire: frame variants per direction, with their first doc line.
    frame_src = open(os.path.join(ROOT, "shared/src/frame.rs"), encoding="utf-8").read()
    frame_lines = frame_src.split("\n")

    def first_sentence(doc):
        text = re.sub(r"\[(`[^`]+`)\](\([^)]*\))?", r"\1", " ".join(doc))
        # The page heads each list with its direction already.
        text = re.sub(r"^(Supervisor|Renderer) -> (Renderer|Supervisor): ", "", text)
        text = text.split(". ")[0].rstrip(".")
        return text[:1].upper() + text[1:]

    def type_doc(name):
        """The doc comment above `pub struct name` or `pub enum name`, attributes skipped."""
        for i, line in enumerate(frame_lines):
            if re.match(rf"pub (struct|enum) {name}\b", line):
                doc = []
                for prev in reversed(frame_lines[:i]):
                    if prev.startswith("///"):
                        doc.insert(0, prev[3:].strip())
                    elif not prev.startswith("#"):
                        break
                return doc
        return []

    wire = {}
    for enum in ("SupervisorFrame", "RendererFrame"):
        m = re.search(rf"pub enum {enum} \{{(.*?)\n\}}", frame_src, re.S)
        variants, doc = [], []
        for line in (m.group(1) if m else "").split("\n"):
            s = line.strip()
            if s.startswith("///"):
                doc.append(s[3:].strip())
            elif s.startswith("#"):
                continue
            elif (v := re.match(r"(\w+)\s*[({,]", s)) and line.startswith("    ") and not line.startswith("     "):
                # An undocumented `Variant(Payload)` takes the payload type's doc.
                if not doc and (p := re.match(r"\w+\((\w+)\)", s)):
                    doc = type_doc(p.group(1))
                variants.append({"name": v.group(1), "doc": first_sentence(doc)})
                doc = []
            elif not s:
                doc = []
        wire[enum] = variants

    commit = subprocess.run(["git", "-C", ROOT, "rev-parse", "--short=8", "HEAD"], capture_output=True,
                            text=True).stdout.strip()
    date = subprocess.run(["git", "-C", ROOT, "log", "-1", "--format=%cs"], capture_output=True,
                          text=True).stdout.strip()
    dirty = bool(subprocess.run(["git", "-C", ROOT, "status", "--porcelain", "--", *CRATES.values(), "tools/archmap.toml"],
                                capture_output=True, text=True).stdout.strip())

    data = {
        "commit": commit,
        "date": date,
        "dirty": dirty,
        "groups": groups,
        "layout": cfg["layout"]["rows"],
        "boxes": [
            {
                "name": b["name"],
                "group": b["group"],
                "note": b.get("note", ""),
                "lines": sum(code_lines(p) for p in box_files[i]),
                "files": len(box_files[i]),
                "paths": b["paths"],
            }
            for i, b in enumerate(boxes)
        ],
        "edges": [
            {
                "from": s,
                "to": d,
                "files": sorted(e["files"]),
                "items": sorted(e["items"], key=lambda k: (-e["items"][k], k)),
                "mutual": (d, s) in edges,
            }
            for (s, d), e in sorted(edges.items())
        ],
        "stats": {
            "boxes": len(boxes),
            "files": len(files),
            "edges": len(edges),
            "mutual": len(mutual),
            "cycle_boxes": sum(len(c) for c in cycles),
            "longest": longest,
            "lines": sum(code_lines(p) for p in files),
        },
        "cycles": cycles,
        "flows": flows,
        "wire": wire,
        "checks": [{"state": s, "text": t} for s, t in checks],
    }
    template = open(os.path.join(ROOT, "tools/archmap.html"), encoding="utf-8").read()
    page = template.replace("/*DATA*/null", json.dumps(data).replace("</", "<\\/"))
    os.makedirs(os.path.dirname(out_path), exist_ok=True)
    with open(out_path, "w", encoding="utf-8") as f:
        f.write(page)
    failed = [t for s, t in checks if s == "fail"]
    for t in failed:
        print(f"archmap: {t}", file=sys.stderr)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
