# Testing Outpost

Run from the repository root with Git, ripgrep and Rust installed. Linux terminal tests require bash and tmux; Windows terminal tests use PowerShell and ConPTY (Windows 10 1809+). All filesystem/Git fixtures use temporary workspaces. No paid provider account is needed for the regular suite.

```sh
cargo fmt --all -- --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
```

The tests cover path/device aliases, symlink and FIFO rejection, concurrent file publication, stale-save conflicts, settings revisions, recovery collisions, branch policies, history/stashes, real terminal I/O and reconnect, bounded output, assistant resume/deduplication/cancellation, pairing, SSH authentication, signed registration/replay rejection, nested SSH over WebSocket and relay reconnect.

The optional independent Go SSH peer verifies compatibility with the previous implementation. Follow [its instructions](../crates/outpost-transport/tests/compat/README.md). This test is ignored by default and run explicitly in CI.

After packaging, run `python scripts/smoke-server.py dist/windows/outpost-server.exe` on Windows or `python3 scripts/smoke-server.py dist/outpost-server-linux-amd64` on Linux. This starts a temporary workspace and checks authentication, the executable's healthcheck command and graceful shutdown.

## Native clients

Install the prerequisites in [RELEASING.md](RELEASING.md), then run:

```powershell
.\gradlew.bat assembleDebug assembleRelease lintDebug testDebugUnitTest
powershell -ExecutionPolicy Bypass -File scripts/build-windows.ps1 -OutputDirectory dist/windows-check
```

The Android unit tests exercise ordered snapshot persistence and flush behavior. The APK builds compile the four Rust JNI libraries. Desktop publish builds the Rust C ABI library and includes it beside the executable. CI builds Android releases unsigned; local release signing uses the existing private key.

## Manual acceptance

Use a disposable repository for edits and Git operations. Verify direct SSH and relay pairing, host-key mismatch rejection, editor draft recovery across app restart/worktree changes, concurrent settings conflict feedback, and terminal input/resize/reconnect on a physical phone. Check both debug and minified release APKs. Sign in with the hosting user's own GitHub/Codex/Claude accounts to test live provider conversations and PR workflows. Restart the relay and host while connected and check status/recovery.

[VALIDATION.md](VALIDATION.md) records what was actually run. Automated tests cannot establish that every bug is absent or replace physical-device, real-VPS and provider-backed testing.
