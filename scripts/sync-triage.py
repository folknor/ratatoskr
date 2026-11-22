#!/usr/bin/env python3
"""Summarize the latest sync-harness run of every script from brokkr artefacts.

Reads `.brokkr/ratatoskr/sync/<script>/run-N/harness/runtime-outcome.json`,
picks the highest N per script, and prints the failing ones with the first
line of their error. Run from the repository root.

brokkr keeps artefacts only for failing runs, so old failures linger after a
script starts passing. Pass a window in minutes (default 60) to consider only
runs written that recently.
"""
import json
import pathlib
import re
import sys
import time

window_minutes = float(sys.argv[1]) if len(sys.argv) > 1 else 60.0
cutoff = time.time() - window_minutes * 60
root = pathlib.Path(".brokkr/ratatoskr/sync")
failed = []
passed = 0
for script in sorted(p for p in root.iterdir() if p.is_dir()):
    runs = [r for r in script.iterdir() if re.fullmatch(r"run-\d+", r.name)]
    if not runs:
        continue
    latest = max(runs, key=lambda r: int(r.name.split("-")[1]))
    if latest.stat().st_mtime < cutoff:
        continue
    outcome = latest / "harness" / "runtime-outcome.json"
    if not outcome.exists():
        failed.append((script.name, latest.name, "no runtime-outcome.json"))
        continue
    data = json.loads(outcome.read_text())
    if data.get("success"):
        passed += 1
        continue
    error = (data.get("error") or "").splitlines()
    first = error[0] if error else "(no error text)"
    first = re.sub(r"^/\S*/sync-harness/", "", first)
    failed.append((script.name, latest.name, first))

print(f"recent failures: {len(failed)} (recent passing artefacts: {passed})")
for name, run, error in failed:
    print(f"{name} [{run}]: {error}")
