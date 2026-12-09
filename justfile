set windows-shell := ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"]

[macos]
build:
    bash scripts/packaging/build-macos.sh

[windows]
build:
    & ./scripts/packaging/build-windows.ps1

up-version $version_bump:
    bash scripts/up-version.sh
