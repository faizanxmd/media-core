#!/usr/bin/env python3
"""Every Rust test, as `cargo test` runs them, but the test programs run side by side.

They are built together first. The rehearsal times itself, so it runs last, alone.
Usage: scripts/test.py [--without-rehearsal] [part of a test's name]"""
import json
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

args = sys.argv[1:]
rehearse = "--without-rehearsal" not in args
if not rehearse:
    args.remove("--without-rehearsal")

build = subprocess.run(["cargo", "test", "--no-run", "--message-format=json-render-diagnostics"],
                       stdout=subprocess.PIPE, text=True)
if build.returncode:
    sys.exit(build.returncode)
programs = []
for message in map(json.loads, build.stdout.splitlines()):
    if message["reason"] == "compiler-artifact" and message.get("executable") and message["profile"]["test"]:
        programs.append((message["target"]["name"], message["executable"], Path(message["manifest_path"]).parent))


def run(program):
    name, path, folder = program
    start = time.monotonic()
    done = subprocess.run([path, *args], cwd=folder, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    lines = done.stdout.strip().splitlines()
    if done.returncode:
        print(done.stdout, flush=True)
    print(f"{'ok    ' if done.returncode == 0 else 'FAILED'} {name} ({time.monotonic() - start:.0f} s): "
          f"{lines[-1] if lines else 'said nothing'}", flush=True)
    return done.returncode == 0


together = [p for p in programs if "rehearsal" not in p[2].parts]
alone = [p for p in programs if "rehearsal" in p[2].parts and rehearse]
with ThreadPoolExecutor(3) as at_once:
    good = list(at_once.map(run, together))
good += [run(p) for p in alone]
sys.exit(0 if programs and all(good) else 1)
