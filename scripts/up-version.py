import errno
import os
from pathlib import Path
import re
import stat
import sys


BUMP_FIELDS = {"major": 0, "minor": 1, "patch": 2}
VERSION = rb"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)"
MANIFEST = Path("Cargo.toml")
LOCKFILE = Path("Cargo.lock")
STATE = Path(".up-version")
JOURNAL = STATE / "pending"


def lock_update(lock):
    try:
        if os.name == "nt":
            import msvcrt

            lock.seek(0)
            msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
        else:
            import fcntl

            fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError as error:
        if error.errno in (errno.EACCES, errno.EAGAIN):
            sys.exit("A version update is already in progress.")
        raise


def read_versions():
    manifest = MANIFEST.read_bytes()
    lockfile = LOCKFILE.read_bytes()
    package = re.search(rb"(?ms)^\[package\]\r?\n(.*?)(?=^\[|\Z)", manifest)
    if not package:
        sys.exit("Cargo.toml is missing its [package] table.")

    version_field = re.compile(rb'(?m)^version\s*=\s*"([^"\r\n]+)"[ \t]*\r?$')
    fields = list(version_field.finditer(manifest, *package.span(1)))
    locked = list(re.finditer(
        rb'(?m)^\[\[package\]\]\r?\nname = "steam-frame-6ghz-tool"\r?\nversion = "([^"\r\n]+)"',
        lockfile,
    ))
    if len(fields) != 1 or len(locked) != 1:
        sys.exit("The project must have one version field in each of Cargo.toml and Cargo.lock.")
    return [(MANIFEST, manifest, fields[0]), (LOCKFILE, lockfile, locked[0])]


def bump_version(current, bump):
    if not re.fullmatch(VERSION, current):
        sys.exit("The current version must be in x.y.z format.")
    parts = list(map(int, current.split(b".")))
    index = BUMP_FIELDS[bump]
    parts[index:] = [parts[index] + 1] + [0] * (2 - index)
    if any(part >= 2**64 for part in parts):
        sys.exit("The new version is out of range.")
    return ".".join(map(str, parts)).encode("ascii")


def stage(path, content, suffix=".next"):
    pending = STATE / (path.name + suffix)
    pending.unlink(missing_ok=True)
    pending.write_bytes(content)
    if path in (MANIFEST, LOCKFILE):
        pending.chmod(stat.S_IMODE(path.stat().st_mode))
    return pending


def finish_update(files, current, updated):
    if any(field[1] not in (current, updated) for _, _, field in files):
        sys.exit("Versions changed since the pending update. Restore the recorded versions before retrying.")
    replacements = []
    for path, contents, field in files:
        if field[1] == current:
            start, end = field.span(1)
            pending = stage(path, contents[:start] + updated + contents[end:])
            backup = stage(path, contents, ".previous")
            replacements.append((path, pending, backup))

    installed = []
    try:
        for path, pending, backup in replacements:
            os.replace(pending, path)
            installed.append((path, backup))
    except OSError:
        for path, backup in reversed(installed):
            os.replace(backup, path)
        raise

    for path, _, _ in files:
        (STATE / (path.name + ".previous")).unlink(missing_ok=True)
    JOURNAL.unlink()
    print(f"{current.decode('ascii')} -> {updated.decode('ascii')}")


def update(bump):
    files = read_versions()
    if JOURNAL.exists():
        # Repeating the interrupted command completes the recorded bump once.
        pending = JOURNAL.read_bytes().splitlines()
        if len(pending) != 2 or pending[0] not in (b"major", b"minor", b"patch"):
            sys.exit("The pending version update record is invalid.")
        previous_bump = pending[0].decode("ascii")
        current = pending[1]
        updated = bump_version(current, previous_bump)
        finish_update(files, current, updated)
        if previous_bump == bump:
            return
        files = read_versions()

    current = files[0][2][1]
    if files[1][2][1] != current:
        sys.exit("The project must have matching versions in Cargo.toml and Cargo.lock.")
    updated = bump_version(current, bump)
    # Publish the intent atomically before replacing either version file.
    record = bump.encode("ascii") + b"\n" + current + b"\n"
    os.replace(stage(JOURNAL, record), JOURNAL)
    finish_update(files, current, updated)


def main():
    if len(sys.argv) != 2 or sys.argv[1] not in BUMP_FIELDS:
        print("Usage: just up-version major|minor|patch", file=sys.stderr)
        sys.exit(2)
    os.chdir(Path(__file__).resolve().parent.parent)
    STATE.mkdir(exist_ok=True)
    # Keep the lock file in place so all invocations lock the same file.
    with (STATE / "lock").open("a+b") as lock:
        lock_update(lock)
        update(sys.argv[1])


if __name__ == "__main__":
    main()
