import os
from pathlib import Path
import re
import sys
import tempfile

bump_fields = {"major": 0, "minor": 1, "patch": 2}
if len(sys.argv) != 2 or sys.argv[1] not in bump_fields:
    print("Usage: just up-version major|minor|patch", file=sys.stderr)
    sys.exit(2)
os.chdir(Path(__file__).resolve().parent.parent)

manifest_path = Path("Cargo.toml")
lockfile_path = Path("Cargo.lock")
guard = Path("target/.up-version")
guard.parent.mkdir(exist_ok=True)
try:
    guard.mkdir()
except FileExistsError:
    sys.exit("A version update is already in progress.")

try:
    manifest = manifest_path.read_bytes()
    lockfile = lockfile_path.read_bytes()
    package = re.search(rb"(?ms)^\[package\]\r?\n(.*?)(?=^\[|\Z)", manifest)
    if not package:
        sys.exit("Cargo.toml is missing its [package] table.")

    field = list(re.finditer(rb'(?m)^version\s*=\s*"([^"\r\n]+)"[ \t]*\r?$', package[1]))
    locked = list(re.finditer(
        rb'(?m)^\[\[package\]\]\r?\nname = "steam-frame-6ghz-tool"\r?\nversion = "([^"\r\n]+)"',
        lockfile,
    ))
    if len(field) != 1 or len(locked) != 1 or field[0][1] != locked[0][1]:
        sys.exit("The project must have matching versions in Cargo.toml and Cargo.lock.")

    current = field[0][1].decode("ascii")
    if not re.fullmatch(r"(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)", current):
        sys.exit("The current version must be in x.y.z format.")
    parts = list(map(int, current.split(".")))
    index = bump_fields[sys.argv[1]]
    parts[index:] = [parts[index] + 1] + [0] * (2 - index)
    if any(part >= 2**64 for part in parts):
        sys.exit("The new version is out of range.")
    updated = ".".join(map(str, parts)).encode("ascii")

    start, end = field[0].span(1)
    manifest = manifest[:package.start(1) + start] + updated + manifest[package.start(1) + end:]
    start, end = locked[0].span(1)
    lockfile = lockfile[:start] + updated + lockfile[end:]

    with tempfile.TemporaryDirectory(dir=".") as directory:
        staging = Path(directory)
        for path, content in ((manifest_path, manifest), (lockfile_path, lockfile)):
            pending = staging / path.name
            pending.write_bytes(content)
            pending.chmod(path.stat().st_mode & 0o777)
        original = staging / "Cargo.toml.original"
        original.write_bytes(manifest_path.read_bytes())
        original.chmod(manifest_path.stat().st_mode & 0o777)
        os.replace(staging / manifest_path.name, manifest_path)
        try:
            os.replace(staging / lockfile_path.name, lockfile_path)
        except OSError:
            os.replace(original, manifest_path)
            raise

    print(f"{current} -> {updated.decode('ascii')}")
finally:
    guard.rmdir()
