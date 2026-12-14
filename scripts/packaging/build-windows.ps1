param([switch]$CheckOnly)

$ErrorActionPreference = 'Stop'
$target = 'x86_64-pc-windows-msvc'
$missing = @()

if (!(Get-Command cargo.exe -ErrorAction SilentlyContinue) -or !(Get-Command rustc.exe -ErrorAction SilentlyContinue)) {
    $missing += 'Rust 1.98 or newer with the x86_64-pc-windows-msvc toolchain'
} else {
    $rust = (rustc --version --verbose) -join [Environment]::NewLine
    $version = [regex]::Match($rust, '(?m)^release: (\d+\.\d+\.\d+)')
    if ($LASTEXITCODE -ne 0 -or !$version.Success -or [version]$version.Groups[1].Value -lt [version]'1.98.0' -or
        $rust -notmatch '(?m)^host: x86_64-pc-windows-msvc\r?$') {
        $missing += 'Rust 1.98 or newer with the x86_64-pc-windows-msvc toolchain'
    }
}

$msvcTools = @('cl.exe', 'link.exe', 'nmake.exe')
$msvcOnPath = @($msvcTools | Where-Object { !(Get-Command $_ -ErrorAction SilentlyContinue) }).Count -eq 0
if (!$msvcOnPath) {
    $vsRoots = @()
    if (${env:ProgramFiles(x86)}) {
        $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio/Installer/vswhere.exe'
        if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
            $vsRoots = & $vswhere -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        }
    }
    $msvcBins = foreach ($root in $vsRoots) {
        Get-ChildItem -Path (Join-Path $root 'VC/Tools/MSVC/*/bin/Hostx64/x64') -Directory -ErrorAction SilentlyContinue
    }
    $hasMsvc = $msvcBins | Where-Object {
        $bin = $_.FullName
        @($msvcTools | Where-Object { !(Test-Path -LiteralPath (Join-Path $bin $_) -PathType Leaf) }).Count -eq 0
    } | Select-Object -First 1
    if (!$hasMsvc) { $missing += 'Visual Studio C++ Build Tools with MSVC x64 and NMake' }
}

$sdkRoot = $env:WindowsSdkDir
if (!$sdkRoot) {
    $sdkRoot = Get-ItemPropertyValue -LiteralPath 'HKLM:/SOFTWARE/Microsoft/Windows Kits/Installed Roots' -Name KitsRoot10 -ErrorAction SilentlyContinue
}
$compiledResources = $false
$fxc = $env:GPUI_FXC_PATH
if (!$fxc -or !(Test-Path -LiteralPath $fxc -PathType Leaf)) {
    $fxc = (Get-Command fxc.exe -ErrorAction SilentlyContinue).Source
}
if ($sdkRoot) {
    $sdkVersions = Get-ChildItem -LiteralPath (Join-Path $sdkRoot 'bin') -Directory -ErrorAction SilentlyContinue |
        Where-Object Name -match '^\d+\.\d+\.\d+\.\d+$' | Sort-Object { [version]$_.Name } -Descending
    foreach ($sdk in $sdkVersions) {
        $bin = Join-Path $sdk.FullName 'x64'
        if ((Test-Path -LiteralPath (Join-Path $bin 'rc.exe') -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $sdkRoot "Lib/$($sdk.Name)/um/x64/kernel32.lib") -PathType Leaf)) {
            $compiledResources = $true
        }
        $sdkFxc = Join-Path $bin 'fxc.exe'
        if (!$fxc -and (Test-Path -LiteralPath $sdkFxc -PathType Leaf)) { $fxc = $sdkFxc }
    }
}
if (!$compiledResources -or !$fxc) { $missing += 'Windows 10/11 SDK with x64 libraries, rc.exe and fxc.exe' }

$perl = $null
$perlCommands = @($env:OPENSSL_SRC_PERL, $env:PERL) +
    @(Get-Command perl.exe -All -ErrorAction SilentlyContinue | ForEach-Object Source)
foreach ($candidate in $perlCommands) {
    if (!$candidate) { continue }
    $command = Get-Command $candidate -CommandType Application -ErrorAction SilentlyContinue
    if (!$command) { continue }
    & $command.Source -e 'exit($^O eq q(MSWin32) ? 0 : 1)'
    if ($LASTEXITCODE -eq 0) {
        $perl = $command.Source
        break
    }
}
if (!$perl) { $missing += 'native Windows Perl (for example Strawberry Perl on PATH)' }
if ($missing.Count) {
    $newline = [Environment]::NewLine
    throw ("Missing Windows build prerequisites:$newline- " + ($missing -join "$newline- "))
}

Write-Output 'Windows build tools are available (Rust MSVC, C++ tools, SDK, and native Perl).'
if ($CheckOnly) { return }

$env:GPUI_FXC_PATH = $fxc
$env:OPENSSL_SRC_PERL = $perl
$env:VCPKGRS_NO_LIBSSH2 = '1'
$env:OPENSSL_NO_VENDOR = '0'
$env:CARGO_PROFILE_RELEASE_DEBUG = 'line-tables-only'
$env:CARGO_PROFILE_RELEASE_STRIP = 'none'

Push-Location (Join-Path $PSScriptRoot '../..')
try {
    $metadata = cargo metadata --locked --no-deps --format-version 1
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $package = ($metadata | ConvertFrom-Json).packages | Where-Object name -eq 'steam-frame-6ghz-tool'

    if (Get-Command git -ErrorAction SilentlyContinue) {
        $revision = git rev-parse --verify HEAD 2>$null
        if ($LASTEXITCODE -eq 0) { $env:STEAM_FRAME_BUILD_COMMIT = $revision }
    }
    cargo build --locked --release --target $target --target-dir target
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

    $dist = New-Item -ItemType Directory -Force -Path 'dist'
    $symbols = New-Item -ItemType Directory -Force -Path (Join-Path $dist.FullName "symbols-v$($package.version)")
    Copy-Item -LiteralPath "target/$target/release/steam_frame_6ghz_tool.pdb" -Destination $symbols.FullName -Force -ErrorAction Stop
    $destination = Join-Path $dist.FullName "steam-frame-6ghz-defensive-dragon-v$($package.version).exe"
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
