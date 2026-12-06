param([string]$Configuration = 'Release')
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path $PSScriptRoot -Parent
$previousRustFlags = $env:RUSTFLAGS
Push-Location $projectRoot
try {
    # Keep the portable desktop package independent of a VC++ redistributable install.
    $env:RUSTFLAGS = "$previousRustFlags -C target-feature=+crt-static".Trim()
    $arguments = @('build', '--locked', '-p', 'outpost-native', '--target', 'x86_64-pc-windows-msvc')
    if ($Configuration -eq 'Release') { $arguments += '--release' }
    & cargo @arguments
    if ($LASTEXITCODE -ne 0) { throw 'Rust native Windows bridge build failed.' }
} finally { $env:RUSTFLAGS = $previousRustFlags; Pop-Location }
