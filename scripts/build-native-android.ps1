param([string]$NdkDirectory = '', [string]$OutputDirectory = '')
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path $PSScriptRoot -Parent
if (!$NdkDirectory) {
    $sdk = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { $env:ANDROID_SDK_ROOT }
    if (!$sdk) { throw 'Set ANDROID_HOME or provide -NdkDirectory.' }
    $NdkDirectory = Join-Path $sdk 'ndk\28.2.13676358'
}
$toolchain = Join-Path $NdkDirectory 'toolchains\llvm\prebuilt\windows-x86_64\bin'
if (!(Test-Path -LiteralPath $toolchain)) { throw "Android NDK 28.2 is required: $toolchain" }
if (!$OutputDirectory) { $OutputDirectory = Join-Path $projectRoot 'app\build\rustJniLibs' }
$targets = @(
    @('aarch64-linux-android', 'aarch64-linux-android', 'arm64-v8a'),
    @('armv7-linux-androideabi', 'armv7a-linux-androideabi', 'armeabi-v7a'),
    @('x86_64-linux-android', 'x86_64-linux-android', 'x86_64'),
    @('i686-linux-android', 'i686-linux-android', 'x86')
)
Push-Location $projectRoot
try {
    foreach ($entry in $targets) {
        $target = $entry[0]; $clang = Join-Path $toolchain ($entry[1] + '26-clang.cmd')
        $linkerVar = 'CARGO_TARGET_' + $target.ToUpperInvariant().Replace('-', '_') + '_LINKER'
        $ccVar = 'CC_' + $target.Replace('-', '_'); $arVar = 'AR_' + $target.Replace('-', '_')
        $saved = @{}
        foreach ($name in @($linkerVar, $ccVar, $arVar)) { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
        try {
            [Environment]::SetEnvironmentVariable($linkerVar, $clang)
            [Environment]::SetEnvironmentVariable($ccVar, $clang)
            [Environment]::SetEnvironmentVariable($arVar, (Join-Path $toolchain 'llvm-ar.exe'))
            & cargo build --locked --release -p outpost-native --target $target
            if ($LASTEXITCODE -ne 0) { throw "Rust Android build failed for $target" }
            $destination = Join-Path $OutputDirectory $entry[2]
            New-Item -ItemType Directory -Force -Path $destination | Out-Null
            Copy-Item -LiteralPath (Join-Path $projectRoot "target\$target\release\liboutpost_native.so") -Destination $destination -Force
        } finally { foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) } }
    }
} finally { Pop-Location }
