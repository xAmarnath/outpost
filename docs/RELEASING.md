# Build and release

## Prerequisites

- Rust 1.89+ with rustfmt and Clippy; the migration was validated with 1.100.0. Use the committed Cargo.lock.
- Windows: Visual Studio C++ build tools, Windows SDK, .NET 10 SDK and PowerShell.
- Linux x64: GCC/build-essential, Git, bash, tmux and ripgrep. The native binaries use glibc; build on the oldest distribution you support. Docker uses Debian Bookworm.
- Android: JDK 17/21, SDK 36, build tools 36, NDK 28.2.13676358 and these Rust targets:

```sh
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android i686-linux-android
```

- Python 3 for archives/notices. Go is only needed for the optional compatibility test and as a workspace development tool.

## Build

Run the [test suite](TESTING.md) first. On Windows:

```powershell
python scripts/rust-notices.py
.\gradlew.bat assembleDebug assembleRelease lintDebug testDebugUnitTest
powershell -ExecutionPolicy Bypass -File scripts/build-windows.ps1
powershell -ExecutionPolicy Bypass -File scripts/build-server.ps1
powershell -ExecutionPolicy Bypass -File scripts/build-relay.ps1
python scripts/package-release.py
```

The Linux wrappers use WSL Ubuntu with its own Rust toolchain and GCC. Pass `-Distribution` to select another installed distribution. On Linux, use `bash scripts/build-linux.sh` to build both services. Set `CARGO_TARGET_DIR` to choose its build cache. Android Gradle and desktop MSBuild compile their Rust bridge automatically.

Preserve `.signing/outpost-release.jks` and `.signing/password` for compatible APK updates. Without these, release assembly produces an unsigned APK; CI never has the private key. Verify the signed APK with `apksigner verify --verbose` and native-library alignment with `zipalign -c -P 16 -v 4`. Do not ship an unsigned build as `outpost.apk`.

Exit the desktop before replacing its running binaries, or pass `-OutputDirectory dist/windows-next`. Keep `outpost_native.dll` beside `Outpost.exe`. The ZIP contains the .NET runtime and statically links the Rust MSVC runtime. Windows consoles end when hosting stops; detached Linux tmux sessions survive a backend restart.

## Artifacts

| File in `dist/release/` | Contents |
|---|---|
| `outpost.apk` | Signed Android release, including all four JNI ABIs |
| `outpost-windows.zip` | Native Windows x64 UI, Rust host and bridge |
| `outpost-server.tar.gz` | Cargo workspace, vendored transport patch, Docker deployment and docs |
| `outpost-server-linux-amd64.tar.gz` | Native Linux x64 server and setup notes |
| `outpost-relay-linux-amd64.tar.gz` | Linux relay, systemd installer and proxy guide |
| `SHA256SUMS` | Asset hashes |
| `RELEASE_NOTES.md` | Release description |

Packaging explicitly selects source and artifacts, excluding keys, secrets and build caches. Full native-client source is in the repository's GitHub source archive. Build scripts do not push commits or publish a GitHub release.

Update clients and hosts together: 0.5 settings writes require a revision. Preserve existing Android data/signing key, DPAPI host config, SSH keys, relay token/hosts.json, and workspace `.wfy`. Back these up independently of release artifacts. See [validation](VALIDATION.md) before publishing.
