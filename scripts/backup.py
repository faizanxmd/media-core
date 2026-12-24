#!/usr/bin/env python3
"""Back up household V2 state. Archives contain secrets. Keep them private.

Run python3 scripts/backup.py.
Restore a trusted archive into an empty directory. data/ is the state directory
and config/ is the wrapper's configuration directory. Keep the engine stopped
while replacing state and check device revocations since the backup.
"""

import argparse
from contextlib import closing
from datetime import date
import os
from pathlib import Path
import sqlite3
import sys
import tarfile
from tempfile import TemporaryDirectory


def snapshot(source, target):
    with closing(sqlite3.connect(source.resolve().as_uri() + "?mode=ro", uri=True)) as db:
        db.execute("VACUUM INTO ?", (str(target),))
    with closing(sqlite3.connect(target)) as db:
        if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
            raise ValueError("library integrity check failed")
        # An empty SQLite file also passes integrity_check.
        db.execute("SELECT profile_id, edition_id FROM watch_state LIMIT 1")


def add_files(tar, root, prefix, patterns):
    for pattern in patterns:
        for path in root.glob(pattern):
            if path.is_symlink() or not path.is_file():
                raise ValueError(f"expected a regular file for {pattern}")
            tar.add(path, f"{prefix}/{path.relative_to(root)}", recursive=False)


def backup(state, config, destination):
    destination.mkdir(parents=True, exist_ok=True)
    archive = destination / f"v2-{date.today()}.tgz"
    with TemporaryDirectory(dir=destination) as tmp:
        database = Path(tmp) / "library.db"
        snapshot(state / "v2/library.db", database)
        staged = Path(tmp) / archive.name
        with tarfile.open(staged, "w:gz") as tar:
            tar.add(database, "data/v2/library.db")
            add_files(tar, state, "data", [
                "profiles.json", "settings.json", "watch.json", "watch-*.json",
                "intros.json", "state.json", "tmdb/matches.json", "v2/journal.json", "v2/release-prefs.json",
                "devices.json", "tmdb.key", "torbox.key", "deepseek.key",
            ])
            add_files(tar, config, "config", [
                "devices.json", "engine.env", "tmdb.key", "cli.token",
                # Without the key that signed them, installed apps can't be updated.
                "app.jks", "app.jks.pass",
            ])
        staged.replace(archive)
    return archive


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--state", type=Path, default=Path.home() / ".local/share/media-core")
    parser.add_argument("--config", type=Path, default=Path.home() / ".config/media-core")
    parser.add_argument("--to", type=Path, default=os.environ.get("MEDIA_CORE_BACKUP_DIR"),
                        help="folder for the archives, best on another disk "
                             "(default: MEDIA_CORE_BACKUP_DIR, else backups/state in the state directory)")
    args = parser.parse_args()
    os.umask(0o077)
    try:
        archive = backup(args.state, args.config, args.to or args.state / "backups/state")
    except (OSError, sqlite3.Error, ValueError, tarfile.TarError) as error:
        sys.exit(f"Local backup failed: {error}")
    print(f"Local backup saved: {archive.name}")


if __name__ == "__main__":
    main()
