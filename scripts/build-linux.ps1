param(
    [ValidateSet('server', 'relay', 'all')][string]$Package = 'all',
    [string]$Distribution = 'Ubuntu'
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path $PSScriptRoot -Parent
$linuxRoot = & wsl.exe -d $Distribution -- wslpath -a $projectRoot
if ($LASTEXITCODE -ne 0) { throw 'WSL with Rust, GCC and tmux is required for Linux builds.' }
& wsl.exe -d $Distribution --cd $linuxRoot.Trim() -- bash ./scripts/build-linux.sh $Package
if ($LASTEXITCODE -ne 0) { throw 'Linux release build failed.' }
