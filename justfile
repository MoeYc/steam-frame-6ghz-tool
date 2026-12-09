set windows-shell := ["powershell.exe", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command"]

[macos]
build:
    bash scripts/packaging/build-macos.sh

[windows]
build:
    & ./scripts/packaging/build-windows.ps1

[macos]
check-build:
    bash scripts/packaging/build-macos.sh --check

[windows]
check-build:
    & ./scripts/packaging/build-windows.ps1 -CheckOnly

up-version $version_bump:
    bash scripts/up-version.sh
