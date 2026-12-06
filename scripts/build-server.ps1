param([string]$Distribution = 'Ubuntu')
$ErrorActionPreference = 'Stop'
& (Join-Path $PSScriptRoot 'build-linux.ps1') -Package server -Distribution $Distribution
