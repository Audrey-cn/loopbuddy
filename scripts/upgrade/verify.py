"""Verify downloads before any installer runs. Invoke as python -m scripts.upgrade.verify."""
import json
import os
from pathlib import Path
import re

from scripts.release_assets import CONFIG, TARGETS, checksum, exact_files, platform_files


def verify(before, old_name, pinned_digest):
    version = json.loads(CONFIG.read_text(encoding="utf-8"))["version"]
    if not all(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", v) for v in (before, version)):
        raise ValueError("Expected two release versions")
    if tuple(map(int, version.split("."))) <= tuple(map(int, before.split("."))):
        raise ValueError("Candidate must be newer than baseline")

    old, dist = Path("old"), Path("dist")
    exact_files(old, {old_name})
    if checksum(old / old_name) != pinned_digest:
        raise ValueError(f"Baseline SHA-256 mismatch for {old_name}")

    names = {"latest.json"}
    for target in TARGETS:
        names.update(platform_files(target, version)[0])
    exact_files(dist, {*names, "SHA256SUMS.txt"})
    expected = "".join(f"{checksum(dist / name)}  {name}\n" for name in sorted(names))
    if (dist / "SHA256SUMS.txt").read_text(encoding="ascii") != expected:
        raise ValueError("Candidate files do not match SHA256SUMS.txt")

    candidate = old_name.replace(f"_{before}_", f"_{version}_", 1)
    if candidate == old_name or candidate not in names:
        raise ValueError(f"No matching candidate for {old_name}")
    print(f"PASS pinned {old_name} and {len(names)} release checksums including {candidate}")
    return old / old_name, dist / candidate, version


if __name__ == "__main__":
    previous, current, after = verify(os.environ["OLD_VERSION"], os.environ["OLD_ASSET"], os.environ["OLD_SHA256"])
    with open(os.environ["GITHUB_ENV"], "a", encoding="utf-8") as output:
        print(f"OLD_INSTALLER={previous}", f"NEW_INSTALLER={current}", f"NEW_VERSION={after}", sep="\n", file=output)
