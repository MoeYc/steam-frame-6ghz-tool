"""Prepare the locked GPUI shaders for a macOS-to-Windows build."""

from hashlib import sha256
from importlib.util import find_spec
from pathlib import Path
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile

if sys.version_info < (3, 12):
    sys.exit("macOS packaging requires Python 3.12 or newer.")
if find_spec("venv") is None or find_spec("ensurepip") is None:
    sys.exit("macOS packaging requires Python with venv and ensurepip support.")

import tomllib

GPUI = "gpui-pre-windows-0.3.6"
SHADER_DIGEST = "c9d6de618c7d44c775840d1d5a2ee0e8988e1d581e5142de7b9abb3b96596125"
ARCHIVES = (
    (
        "https://dl.winehq.org/vkd3d/source/vkd3d-2.1.tar.xz",
        "7510146aff2adfb4ae07ab890701a607e5ff7c66e57100cfc9f630ec92eeda6a",
        "vkd3d-2.1",
    ),
    (
        "https://codeload.github.com/KhronosGroup/Vulkan-Headers/tar.gz/refs/tags/v1.4.321",
        "7c1874f9186d9e7d5245e279cdccaa77a66ed8f52871b428630aeb771dc7623c",
        "Vulkan-Headers-1.4.321",
    ),
    (
        "https://codeload.github.com/KhronosGroup/SPIRV-Headers/tar.gz/fb7d5ab23313c09950e95d55d88366a2ce6f40c6",
        "167d1c447a48fb8e5ab515a7da8064ac33d7be4fa7ede458c4c06a27668e5e1d",
        "SPIRV-Headers-fb7d5ab23313c09950e95d55d88366a2ce6f40c6",
    ),
)
# Entry points and order match the archived GPUI 0.3.6 renderer.
MODULES = (
    "emoji_rasterization", "monochrome_sprite", "path_rasterization", "path_sprite",
    "polychrome_sprite", "quad", "shadow", "subpixel_sprite", "underline",
)
STAGES = (("fragment", "ps_4_1"), ("vertex", "vs_4_1"))
COPY_PRECOMPILED = '''fn main() {
    if let Some(shaders) = std::env::var_os("GPUI_PRECOMPILED_SHADERS_RS") {
        let shaders = std::path::PathBuf::from(shaders);
        let out = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
        println!("cargo:rerun-if-env-changed=GPUI_PRECOMPILED_SHADERS_RS");
        println!("cargo:rerun-if-changed={}", shaders.display());
        std::fs::copy(shaders, out.join("shaders_bytes.rs"))
            .expect("copy precompiled GPUI shaders");
        return;
    }'''


def digest(path):
    return sha256(path.read_bytes()).hexdigest()


def write_if_changed(path, data):
    if path.is_file() and not path.is_symlink() and path.read_bytes() == data:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=path.parent) as directory:
        staged = Path(directory) / path.name
        staged.write_bytes(data)
        staged.replace(path)


def tool_version(command):
    if not command or not shutil.which(command):
        return ()
    output = subprocess.check_output([command, "--version"], text=True, stderr=subprocess.DEVNULL)
    match = re.search(r"(\d+)\.(\d+)", output.splitlines()[0])
    return tuple(map(int, match.groups())) if match else ()


def shader_tools():
    missing = [tool for tool in ("curl", "flex", "m4", "perl", "pkg-config") if not shutil.which(tool)]
    if tool_version("gmake") < (4, 3):
        missing.append("GNU Make 4.3+ (brew install make)")
    bison = os.environ.get("BISON", "bison")
    if tool_version(bison) < (3, 8) and shutil.which("brew"):
        prefix = subprocess.check_output(["brew", "--prefix", "bison"], text=True).strip()
        bison = str(Path(prefix) / "bin/bison")
    if tool_version(bison) < (3, 8):
        missing.append("GNU Bison 3.8+ (brew install bison)")
    if "perl" not in missing and subprocess.run(
        ["perl", "-MJSON::PP", "-e", "1"], stderr=subprocess.DEVNULL
    ).returncode:
        missing.append("Perl with the JSON::PP module")
    if missing:
        raise RuntimeError("First build needs: " + ", ".join(missing))
    return bison


def build_compiler(work, bison):
    paths = []
    for url, expected, root in ARCHIVES:
        archive = work / f"{root}.archive"
        subprocess.run(
            ["curl", "--fail", "--silent", "--show-error", "--location",
             "--retry", "2", "--connect-timeout", "15", "--max-time", "120",
             "--output", str(archive), url],
            check=True,
        )
        if digest(archive) != expected:
            raise RuntimeError(f"Source checksum mismatch: {url}")
        with tarfile.open(archive) as source:
            source.extractall(work, filter="data")
        paths.append(work / root)

    source, vulkan, spirv = paths
    # vkd3d only calls decode_json. Use Perl's bundled JSON::PP implementation.
    (work / "JSON.pm").write_text(
        "package JSON; use Exporter 'import'; use JSON::PP 'decode_json'; "
        "our @EXPORT = qw(decode_json); 1;\n",
        encoding="ascii",
    )
    env = dict(os.environ)
    env.update(
        BISON=bison,
        CPPFLAGS=f'-I{vulkan / "include"} -I{spirv / "include"}',
        CFLAGS="-O2 -Wno-ignored-attributes -Wno-unknown-attributes",
        PERL5LIB=str(work),
        SONAME_LIBVULKAN="libMoltenVK.dylib",
    )
    commands = (
        ["./configure", "--disable-maintainer-mode", "--disable-demos", "--disable-tests",
         "--disable-shared", "--with-ncurses=no", "--with-opengl=no", "--with-xcb=no",
         "--with-spirv-tools=no"],
        ["gmake", "include/private/vkd3d_version.h", "include/private/spirv_grammar.h"],
        ["gmake", "-j", str(min(os.cpu_count() or 1, 8)), "vkd3d-compiler"],
    )
    with (work / "vkd3d.log").open("w+", encoding="utf-8") as log:
        try:
            for command in commands:
                subprocess.run(command, cwd=source, env=env, stdout=log, stderr=log, check=True)
        except subprocess.CalledProcessError:
            log.seek(0)
            print("\n".join(log.read().splitlines()[-25:]), file=sys.stderr)
            raise
    return source / "vkd3d-compiler"


def generate_shaders(work, crate, compiler):
    inputs = ("shaders.hlsl", "color_text_raster.hlsl", "alpha_correction.hlsl")
    for name in inputs:
        (work / name).write_bytes(crate.extractfile(f"{GPUI}/src/{name}").read())
    output = ["// GPUI 0.3.6 shader bytecode compiled with vkd3d 2.1.\n"]
    for module in MODULES:
        shader = "color_text_raster.hlsl" if module == "emoji_rasterization" else "shaders.hlsl"
        for stage, profile in STAGES:
            name = f"{module.upper()}_{stage.upper()}_BYTES"
            result = subprocess.check_output(
                [str(compiler), "-x", "hlsl", "-b", "dxbc-tpf", "-p", profile,
                 "-e", f"{module}_{stage}", shader],
                cwd=work,
            )
            if not result.startswith(b"DXBC"):
                raise RuntimeError(f"{name} did not compile to DXBC.")
            output.append(f"const {name}: &[u8] = &[\n")
            for start in range(0, len(result), 16):
                line = ", ".join(f"0x{byte:02x}" for byte in result[start:start + 16])
                output.append(f"    {line},\n")
            output.append("];\n\n")
    return "".join(output).encode("ascii")


def main(cache, check_only):
    with Path("Cargo.lock").open("rb") as lockfile:
        packages = {package["name"]: package for package in tomllib.load(lockfile)["package"]}
    gpui = packages["gpui-pre-windows"]
    if gpui["version"] != "0.3.6" or packages["openssl-src"]["version"] != "300.6.1+3.6.3":
        raise RuntimeError("Update the pinned GPUI and OpenSSL packaging inputs for this Cargo.lock.")

    shaders = cache / f"{GPUI}-shaders.rs"
    cached = shaders.is_file() and not shaders.is_symlink() and digest(shaders) == SHADER_DIGEST
    bison = None if cached else shader_tools()
    if check_only:
        print(f"GPUI shaders: {'verified cache hit' if cached else 'will compile on first build'}")
        return

    registry = Path(os.environ["CARGO_HOME"]) / "registry"
    [archive] = (registry / "cache").glob(f"*/{GPUI}.crate")
    [build_script] = (registry / "src").glob(f"*/{GPUI}/build.rs")
    if digest(archive) != gpui["checksum"]:
        raise RuntimeError("The downloaded GPUI crate does not match Cargo.lock.")

    with tarfile.open(archive) as crate:
        if not cached:
            print("Compiling the pinned vkd3d and GPUI shaders on macOS.", file=sys.stderr)
            with tempfile.TemporaryDirectory(prefix="steam-frame-shaders-") as directory:
                work = Path(directory)
                compiler = build_compiler(work, bison)
                generated = generate_shaders(work, crate, compiler)
                actual = sha256(generated).hexdigest()
                if actual != SHADER_DIGEST:
                    raise RuntimeError(f"Generated shader checksum mismatch: {actual}")
                write_if_changed(shaders, generated)
        else:
            print("Using verified GPUI shader cache.", file=sys.stderr)

        original = crate.extractfile(f"{GPUI}/build.rs").read().decode()
        if original.count("fn main() {") != 1:
            raise RuntimeError("Unexpected GPUI build script.")
        patched = original.replace("fn main() {", COPY_PRECOMPILED, 1)
        write_if_changed(build_script, patched.encode())

    with Path("Cargo.toml").open("rb") as manifest:
        print(tomllib.load(manifest)["package"]["version"])


if __name__ == "__main__":
    try:
        main(Path(sys.argv[1]), "--check" in sys.argv)
    except (OSError, ValueError, KeyError, RuntimeError, subprocess.CalledProcessError) as error:
        sys.exit(f"macOS packaging: {error}")
