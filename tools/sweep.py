#!/usr/bin/env python3
"""Delete compiled units no current build uses: `just sweep [days]`.

Cargo never deletes the units a Rust or dependency update leaves behind, and `cargo-sweep` does not
know the `build/<package>/<hash>/` layout. This asks cargo which units the usual builds use, then
deletes the others last written more than `days` ago. A failed build deletes nothing.
"""

import json
import os
import shutil
import subprocess
import sys
import time

BUILDS = [
    ["test", "--no-run"],
    ["build"],
    ["build", "--profile", "swap"],
    ["clippy", "--all-targets", "--", "-D", "warnings"],
]
PROFILES = ("debug", "swap")


def unit(path, target):
    """`debug/build/<package>/<hash>` for a file inside that unit, else `None`."""
    parts = os.path.relpath(path, target).split(os.sep)
    return os.path.join(*parts[:4]) if len(parts) > 4 and parts[1] == "build" else None


def files(path):
    return [os.lstat(os.path.join(root, name)) for root, _, names in os.walk(path) for name in names]


def used(target):
    live = set()
    for build in BUILDS:
        args = build[:1] + ["--workspace", "--message-format=json"] + build[1:]
        out = subprocess.run(["cargo", *args], check=True, stdout=subprocess.PIPE, text=True).stdout
        for line in out.splitlines():
            message = json.loads(line) if line.startswith("{") else {}
            paths = message.get("filenames", [])
            if message.get("out_dir"):
                paths = [*paths, os.path.join(message["out_dir"], "x")]
            live.update(filter(None, (unit(path, target) for path in paths)))
    return live


def main():
    cutoff = time.time() - float(sys.argv[1] if len(sys.argv) > 1 else 2) * 86400
    metadata = subprocess.run(
        ["cargo", "metadata", "--no-deps", "--format-version=1"], check=True, stdout=subprocess.PIPE
    )
    target = json.loads(metadata.stdout)["target_directory"]
    live = used(target)
    if not live or not all(os.path.isdir(os.path.join(target, name)) for name in live):
        sys.exit("cargo's build folder layout changed; nothing deleted. Update tools/sweep.py")

    stale = []
    for profile in PROFILES:
        build = os.path.join(target, profile, "build")
        for package in os.listdir(build):
            units = list(os.scandir(os.path.join(build, package)))
            # Cargo's previous layout, `build/<package>-<hash>/`, holds files where this one holds units.
            if any(entry.is_file() for entry in units):
                stale.append(os.path.join(build, package))
                continue
            stale += [e.path for e in units if os.path.join(profile, "build", package, e.name) not in live]
        incremental = os.path.join(target, profile, "incremental")
        stale += [entry.path for entry in os.scandir(incremental)]

    count = size = 0
    for path in stale:
        stats = files(path)
        if max((stat.st_mtime for stat in stats), default=0) < cutoff:
            count, size = count + 1, size + sum(stat.st_blocks * 512 for stat in stats)
            shutil.rmtree(path)
    print(f"kept {len(live)} units in use, deleted {count} old ones ({size / 2**30:.1f} GiB)")


main()
