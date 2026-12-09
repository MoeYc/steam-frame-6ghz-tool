$ErrorActionPreference = 'Stop'
$env:VCPKGRS_NO_LIBSSH2 = '1'
$env:OPENSSL_NO_VENDOR = '0'

Push-Location (Join-Path $PSScriptRoot '../..')
try {
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $package = ($metadata | ConvertFrom-Json).packages | Where-Object name -eq 'steam-frame-6ghz-tool'

    $target = 'x86_64-pc-windows-msvc'
    cargo build --locked --release --target $target --target-dir target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $dist = New-Item -ItemType Directory -Force -Path 'dist'
    $destination = Join-Path $dist.FullName "steam-frame-6ghz-tool-v$($package.version).exe"
    $staging = Join-Path $dist.FullName ('.' + [guid]::NewGuid().ToString() + '.tmp')
    try {
        Copy-Item -LiteralPath "target/$target/release/steam-frame-6ghz-tool.exe" -Destination $staging
        Move-Item -LiteralPath $staging -Destination $destination -Force
    } finally {
        if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging }
    }
    Write-Output $destination
} finally {
    Pop-Location
}
