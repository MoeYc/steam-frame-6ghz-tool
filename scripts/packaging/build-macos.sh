#!/bin/bash
set -euo pipefail

packaging_dir=$(cd "$(dirname "$0")" && pwd)
cd "$packaging_dir/../.."
target=x86_64-pc-windows-msvc
toolchain=1.98.0
cache=${STEAM_FRAME_MACOS_CACHE_DIR:-"$PWD/target/packaging/macos"}
mkdir -p "$cache/bin"
cache=$(cd "$cache" && pwd)

for command in cargo-xwin python3 rustup xcrun x86_64-w64-mingw32-windres; do
    if ! command -v "$command" >/dev/null; then
        printf 'Missing %s. See the macOS build requirements in README.md.\n' "$command" >&2
        exit 1
    fi
done

cargo_xwin=$(command -v cargo-xwin)
if ! cargo_bin=$(rustup which --toolchain "$toolchain" cargo 2>/dev/null) ||
    ! rustup target list --toolchain "$toolchain" --installed | grep -Fxq "$target" ||
    ! rustup component list --toolchain "$toolchain" --installed | grep -q '^llvm-tools-'; then
    rustup toolchain install "$toolchain" --profile minimal --component llvm-tools --target "$target"
    cargo_bin=$(rustup which --toolchain "$toolchain" cargo)
fi
toolchain_bin=$(dirname "$cargo_bin")
host=$("$toolchain_bin/rustc" -vV | sed -n 's/^host: //p')
llvm_bin="$toolchain_bin/../lib/rustlib/$host/bin"
ln -sf "$(xcrun --find clang)" "$cache/bin/clang-cl"
ln -sf "$llvm_bin/rust-lld" "$cache/bin/lld-link"
ln -sf "$llvm_bin/llvm-ar" "$cache/bin/llvm-lib"
ln -sf "$llvm_bin/llvm-ar" "$cache/bin/llvm-dlltool"
export PATH="$cache/bin:$toolchain_bin:$llvm_bin:$PATH"
export CARGO_HOME="$cache/cargo"
export CARGO_TARGET_DIR="$cache/target"
export RC_x86_64_pc_windows_msvc="$packaging_dir/msvc-windres.sh"
export VCPKGRS_NO_LIBSSH2=1 OPENSSL_NO_VENDOR=1 OPENSSL_STATIC=1
export CONAN_HOME="$cache/conan"

version=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c '
import json, sys
packages = json.load(sys.stdin)["packages"]
print(next(package["version"] for package in packages if package["name"] == "steam-frame-6ghz-tool"))
')
cargo fetch --locked --target "$target"

# This package is Windows x64 MSVC OpenSSL 3.6.3, matching openssl-src in Cargo.lock.
openssl_ref='openssl/3.6.3#a81313131c78c6414f25b5fe0a83204b:28abdbfc5f7554635c526cc38d233f2beb62ab28#c84e888303f023494f63012ae4313d90'
conan="$cache/conan-venv/bin/conan"
if [[ ! -x "$conan" ]]; then
    python3 -m venv "$cache/conan-venv"
    "$cache/conan-venv/bin/python" -m pip --disable-pip-version-check install 'conan==2.35.0'
fi
if ! openssl_dir=$("$conan" cache path "$openssl_ref" 2>/dev/null); then
    "$conan" download "$openssl_ref" --remote conancenter
    openssl_dir=$("$conan" cache path "$openssl_ref")
fi
export OPENSSL_DIR="$openssl_dir"

# Only this packaging cache is patched. The upstream crate and lockfile stay pinned.
export GPUI_PRECOMPILED_SHADERS_RS="$cache/shaders_bytes.rs"
python3 - "$packaging_dir" "$CARGO_HOME" "$GPUI_PRECOMPILED_SHADERS_RS" <<'PY'
import os
from pathlib import Path
import re
import sys
import tarfile
import tempfile

packaging, cargo_home, shaders = map(Path, sys.argv[1:])
lockfile = Path("Cargo.lock").read_text(encoding="utf-8")
for name, version in (
    ("gpui-pre-windows", "0.3.6"),
    ("openssl-src", "300.6.1+3.6.3"),
):
    entry = rf'(?m)^\[\[package\]\]\nname = "{name}"\nversion = "{re.escape(version)}"$'
    if not re.search(entry, lockfile):
        sys.exit(f"Refresh the macOS packaging inputs for {name} in Cargo.lock.")

def update_file(path, data):
    if path.is_file() and path.read_bytes() == data:
        return
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as staged:
        staged.write(data)
    os.replace(staged.name, path)

with tarfile.open(packaging / "gpui-pre-windows-0.3.6-shaders.tar.gz", "r:gz") as bundle:
    update_file(shaders, bundle.extractfile("shaders_bytes.rs").read())

[build_script] = (cargo_home / "registry" / "src").glob("*/gpui-pre-windows-0.3.6/build.rs")
source = build_script.read_text(encoding="utf-8")
injection = '''fn main() {
    if let Some(shaders) = std::env::var_os("GPUI_PRECOMPILED_SHADERS_RS") {
        let shaders = std::path::PathBuf::from(shaders);
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        println!("cargo:rerun-if-env-changed=GPUI_PRECOMPILED_SHADERS_RS");
        println!("cargo:rerun-if-changed={}", shaders.display());
        std::fs::copy(shaders, out.join("shaders_bytes.rs"))
            .expect("copy precompiled GPUI shaders");
        return;
    }'''
if injection not in source:
    if source.count("fn main() {") != 1:
        sys.exit("The GPUI build script no longer matches the packaging patch.")
    update_file(build_script, source.replace("fn main() {", injection, 1).encode("utf-8"))
PY

"$cargo_xwin" xwin build --locked --release --target "$target"
mkdir -p dist
destination="dist/steam-frame-6ghz-tool-v$version.exe"
staging=$(mktemp "dist/.steam-frame-6ghz-tool.XXXXXXXX")
trap 'rm -f "$staging"' EXIT
cp "$CARGO_TARGET_DIR/$target/release/steam-frame-6ghz-tool.exe" "$staging"
chmod 755 "$staging"
mv -f "$staging" "$destination"
printf '%s\n' "$destination"
