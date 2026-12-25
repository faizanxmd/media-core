#!/usr/bin/env python3
"""Every Rust test, as `cargo test` runs them, but the test programs run side by side.

They are built together first, and keep their files in memory where there is room, which on a
slow disk is most of the wait. The rehearsal times itself, so it runs last, alone, on the disk.
Usage: scripts/test.py [-p PACKAGE]... [--without PACKAGE]... [part of a test's name]"""
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

args = sys.argv[1:]
packages = []
for option, cargo_option in (("-p", "-p"), ("--without", "--exclude")):
    while option in args:
        at = args.index(option)
        packages += [cargo_option, args[at + 1]]
        del args[at:at + 2]
if "--exclude" in packages:
    packages.append("--workspace")

os.environ["PATH"] = f"{Path.home()}/.cargo/bin:{os.environ['PATH']}"
build = subprocess.run(["cargo", "test", "--no-run", "--message-format=json-render-diagnostics", *packages],
                       stdout=subprocess.PIPE, text=True)
if build.returncode:
    sys.exit(build.returncode)
programs = []
for message in map(json.loads, build.stdout.splitlines()):
    if message["reason"] == "compiler-artifact" and message.get("executable") and message["profile"]["test"]:
        programs.append((message["target"]["name"], message["executable"], Path(message["manifest_path"]).parent))


def memory_folder():
    """Where files live in memory (Linux), if a gigabyte and a half is free there and in all."""
    needed = 3 << 29
    try:
        available = next(int(line.split()[1]) * 1024 for line in open("/proc/meminfo")
                         if line.startswith("MemAvailable"))
        if min(available, shutil.disk_usage("/dev/shm").free) > needed:
            return "/dev/shm"
    except (OSError, StopIteration):
        pass
    return None


def run(program, scratch=None):
    name, path, folder = program
    env = {**os.environ, "TMPDIR": scratch} if scratch else None
    start = time.monotonic()
    done = subprocess.run([path, *args], cwd=folder, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    lines = done.stdout.strip().splitlines()
    if done.returncode:
        print(done.stdout, flush=True)
    print(f"{'ok    ' if done.returncode == 0 else 'FAILED'} {name} ({time.monotonic() - start:.0f} s): "
          f"{lines[-1] if lines else 'said nothing'}", flush=True)
    return done.returncode == 0


together = [p for p in programs if "rehearsal" not in p[2].parts]
# The longest first, so that none of them is left to run by itself at the end.
together.sort(key=lambda p: p[0] not in ("integration", "streamer", "server"))
alone = [p for p in programs if "rehearsal" in p[2].parts]
with (tempfile.TemporaryDirectory(prefix="media-core-tests-", dir=memory_folder()) as scratch,
      ThreadPoolExecutor(3) as at_once):
    good = list(at_once.map(lambda p: run(p, scratch), together))
good += [run(p) for p in alone]
sys.exit(0 if programs and all(good) else 1)
