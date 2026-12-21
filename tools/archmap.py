#!/usr/bin/env python3
"""Architecture map: reads the three crates and `tools/archmap.toml`, writes one self-contained page.

Everything on the map comes from the code except the groups, box names and flows in the TOML.
Boxes own files by longest path prefix. An edge is a reference in production code (a file stops
counting at its `#[cfg(test)] mod`) that rust-analyzer resolves to an item defined in another box;
`rust-analyzer lsif` does the resolving, cached under `target/archmap/` by a hash of the sources.
External crates, module paths and test-only modules are left out. Churn is the commits that touched
a box in the last 90 days. Exits 1, after writing the page, when a check fails: a production file no
box owns, a group missing from the layout, a flow anchor that no longer names a function, or too
many two-way pairs.

Usage: archmap.py [OUTPUT.html]   (default docs/development/architecture.html)
"""

import hashlib
import json
import os
import re
import subprocess
import sys
import tomllib
from collections import defaultdict

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
CRATES = {"supervisor": "supervisor/src", "renderer": "renderer/src", "shared": "shared/src"}
TEST_MOD = re.compile(r"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+(\w+)\s*([;{])")
CFG_TEST = re.compile(r"^\s*#\[cfg\(test\)\]")
MACRO = re.compile(r"macro_rules!\s*(\w+)\s*\{")
MOD_DECL = re.compile(r"\bmod\s+\w+")
TYPE_DECL = re.compile(r"\b(?:struct|enum|union)\s+(\w+)")
CHURN_DAYS = 90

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


def source_key():
    """A hash of every Rust source and Cargo file the index reads."""
    h = hashlib.sha256()
    paths = [os.path.join(ROOT, "Cargo.lock")]
    for crate, src in CRATES.items():
        paths.append(os.path.join(ROOT, crate, "Cargo.toml"))
        for dirpath, dirnames, filenames in os.walk(os.path.join(ROOT, crate)):
            dirnames.sort()
            paths += [os.path.join(dirpath, n) for n in sorted(filenames) if n.endswith(".rs")]
    for path in paths:
        if os.path.isfile(path):
            h.update(rel(path).encode())
            h.update(open(path, "rb").read())
    return h.hexdigest()[:16]


def log_macros():
    """`shared` macros whose body calls `$crate::log`: their references belong to the log module."""
    text = open(os.path.join(ROOT, "shared/src/lib.rs"), encoding="utf-8").read()
    names = set()
    for m in MACRO.finditer(text):
        depth, i = 1, m.end()
        while depth and i < len(text):
            depth += {"{": 1, "}": -1}.get(text[i], 0)
            i += 1
        if "$crate::log::" in text[m.end() : i]:
            names.add(m.group(1))
    return names


def lsif_refs(files):
    """[from file, to file, symbol] for each production reference that crosses files, from rust-analyzer."""
    cache_dir = os.path.join(ROOT, "target/archmap")
    cache = os.path.join(cache_dir, f"refs-{source_key()}.json")
    if os.path.isfile(cache):
        return json.load(open(cache))
    cmd = ["rust-analyzer", "lsif", ROOT]
    wrapper = subprocess.run(["git", "-C", ROOT, "config", "mantle.buildWrapper"], capture_output=True,
                             text=True).stdout.strip()
    if wrapper:
        cmd.insert(0, wrapper)
    print("archmap: indexing with rust-analyzer (about a minute)", file=sys.stderr)
    try:
        proc = subprocess.Popen(cmd, cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    except FileNotFoundError:
        sys.exit("archmap: rust-analyzer not found; install it with `rustup component add rust-analyzer`")
    prefix = "file://" + ROOT + "/"
    docs, start, end, doc_of, nxt, definition, items = {}, {}, {}, {}, {}, {}, defaultdict(list)
    for line in proc.stdout:
        o = json.loads(line)
        label = o["label"]
        if label == "range":
            start[o["id"]] = (o["start"]["line"], o["start"]["character"])
            end[o["id"]] = (o["end"]["line"], o["end"]["character"])
        elif label == "contains":
            for v in o["inVs"]:
                doc_of[v] = o["outV"]
        elif label == "next":
            nxt[o["outV"]] = o["inV"]
        elif label == "textDocument/definition":
            definition[o["outV"]] = o["inV"]
        elif label == "item" and "property" not in o:
            items[o["outV"]] += [(o["document"], v) for v in o["inVs"]]
        elif label == "document":
            docs[o["id"]] = o["uri"].removeprefix(prefix)
    if proc.wait() != 0:
        sys.exit(f"archmap: rust-analyzer lsif exited with {proc.returncode}")

    production = {rel(p) for p in files}
    lines, cutoff = {}, {}
    for r in production:
        lines[r] = open(os.path.join(ROOT, r), encoding="utf-8").read().split("\n")
        cutoff[r] = len(production_text(os.path.join(ROOT, r)))
    logs = log_macros()
    refs = []
    for rng, doc in doc_of.items():
        src = docs.get(doc)
        if src not in production or rng not in start or start[rng][0] >= cutoff[src]:
            continue
        for def_doc, target in items.get(definition.get(nxt.get(rng)), ()):
            dst = docs.get(def_doc)
            if dst not in production or dst == src or target == rng:
                continue
            (line, col), (end_line, end_col) = start[target], end[target]
            text = lines[dst][line]
            # A whole-file range or a `mod x` line is a module path segment, not an item.
            if line >= cutoff[dst] or end_line != line or MOD_DECL.search(text):
                continue
            name = text[col:end_col]
            if text.lstrip().startswith("#[derive("):
                # A derived trait's method resolves to the derive; name the type it sits on.
                name = next((m.group(1) for after in lines[dst][line + 1 :] if (m := TYPE_DECL.search(after))), name)
            if dst == "shared/src/lib.rs" and name in logs:
                dst = "shared/src/log.rs"
            refs.append([src, dst, name])
    os.makedirs(cache_dir, exist_ok=True)
    for old in os.listdir(cache_dir):
        if old.startswith("refs-"):
            os.remove(os.path.join(cache_dir, old))
    json.dump(refs, open(cache, "w"))
    return refs


def churn(owner):
    """Commits per box over the last `CHURN_DAYS` days; a commit counts once per box it touched."""
    out = subprocess.run(["git", "-C", ROOT, "log", f"--since={CHURN_DAYS} days ago", "--name-only",
                          "--format=%x00", "--", *CRATES.values()], capture_output=True, text=True).stdout
    counts = defaultdict(int)
    for commit in out.split("\0"):
        touched = {owner(os.path.join(ROOT, f)) for f in commit.split("\n") if f.endswith(".rs")}
        for i in touched - {None}:
            counts[i] += 1
    return counts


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

    edges = defaultdict(lambda: {"items": defaultdict(int), "files": set()})
    for src_file, dst_file, item in lsif_refs(files):
        src, dst = owner(os.path.join(ROOT, src_file)), owner(os.path.join(ROOT, dst_file))
        if src is None or dst is None or src == dst:
            continue
        e = edges[(src, dst)]
        e["items"][item] += 1
        e["files"].add(src_file)
    commits = churn(owner)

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
                "churn": commits[i],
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
                "refs": sum(e["items"].values()),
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
            "churn_days": CHURN_DAYS,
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
