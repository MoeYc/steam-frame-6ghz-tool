#!/bin/bash
set -euo pipefail

packaging_dir=$(cd "$(dirname "$0")" && pwd)
cd "$packaging_dir/../.."
target=x86_64-pc-windows-msvc
toolchain=1.98.0
cache=${STEAM_FRAME_MACOS_CACHE_DIR:-"$PWD/target/packaging/macos"}

if [[ $(uname -s) != Darwin ]]; then
    printf 'This build script requires macOS.\n' >&2
    exit 1
fi
missing=()
for command in cargo-xwin python3 rustup xcrun x86_64-w64-mingw32-windres x86_64-w64-mingw32-gcc; do
    if ! command -v "$command" >/dev/null; then
        missing+=("$command")
    fi
done
if (("${#missing[@]}")); then
    printf 'Missing build tools: %s. See the macOS requirements in DEVELOPMENT.md.\n' "${missing[*]}" >&2
    exit 1
fi
if ! clang=$(xcrun --find clang 2>/dev/null) || ! xcrun --sdk macosx --show-sdk-path >/dev/null 2>&1; then
    printf 'Install or select the Xcode command line tools with xcode-select.\n' >&2
    exit 1
fi
if ! cargo-xwin xwin --version >/dev/null 2>&1; then
    printf 'cargo-xwin is installed but cannot run. See the macOS requirements in DEVELOPMENT.md.\n' >&2
    exit 1
fi
python3 "$packaging_dir/prepare-macos.py" "$cache" --check
if [[ "${1:-}" == --check ]]; then
    printf 'macOS build tools are available. The build provisions Rust %s with the Windows target and llvm-tools, the Windows SDK, and pinned OpenSSL as needed.\n' "$toolchain"
    exit 0
fi

mkdir -p "$cache/bin"
cache=$(cd "$cache" && pwd)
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
ln -sf "$clang" "$cache/bin/clang-cl"
ln -sf "$llvm_bin/rust-lld" "$cache/bin/lld-link"
ln -sf "$llvm_bin/llvm-ar" "$cache/bin/llvm-lib"
ln -sf "$llvm_bin/llvm-ar" "$cache/bin/llvm-dlltool"
export PATH="$cache/bin:$toolchain_bin:$llvm_bin:$PATH"
export CARGO_HOME="$cache/cargo" CARGO_TARGET_DIR="$cache/target" CONAN_HOME="$cache/conan"
export RC_x86_64_pc_windows_msvc="$packaging_dir/msvc-windres.sh"
export GPUI_PRECOMPILED_SHADERS_RS="$cache/gpui-pre-windows-0.3.6-shaders.rs"
export VCPKGRS_NO_LIBSSH2=1 OPENSSL_NO_VENDOR=1 OPENSSL_STATIC=1

cargo fetch --locked --target "$target"
version=$(python3 "$packaging_dir/prepare-macos.py" "$cache")

# Windows x64 MSVC OpenSSL 3.6.3, matching openssl-src in Cargo.lock.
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
export CARGO_PROFILE_RELEASE_DEBUG=line-tables-only CARGO_PROFILE_RELEASE_STRIP=none
if revision=$(git rev-parse --verify HEAD 2>/dev/null); then
    export STEAM_FRAME_BUILD_COMMIT="$revision"
fi

"$cargo_xwin" xwin build --locked --release --target "$target"
mkdir -p dist
destination="dist/steam-frame-6ghz-defensive-dragon-v$version.exe"
symbols="dist/symbols-v$version"
mkdir -p "$symbols"
cp "$CARGO_TARGET_DIR/$target/release/steam_frame_6ghz_tool.pdb" "$symbols/"
staging=$(mktemp "dist/.steam-frame-6ghz-tool.XXXXXXXX")
trap 'rm -f "$staging"' EXIT
cp "$CARGO_TARGET_DIR/$target/release/steam-frame-6ghz-tool.exe" "$staging"
chmod 755 "$staging"
mv -f "$staging" "$destination"
printf '%s\n' "$destination"
