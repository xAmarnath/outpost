# Rust migration plan

## Primary goal

Keep Outpost's Android and Windows interfaces and existing user data working while replacing the workspace server, relay, and shared domain logic with tested Rust components. Deliver a maintainable source tree, reproducible builds, accurate documentation, and clean commits on `xAmarnath/outpost`.

The native Kotlin/Compose and C#/WinForms interfaces are retained by explicit user choice. The migration must not replace encrypted inner SSH with a plaintext relay, discard existing identities, or silently remove features.

## Phase 0: Document existing contracts

**How this serves the primary goal:** Existing installations can upgrade without losing access or work.

- Read the native clients, server, relay, architecture, pairing, and release documentation.
- Record HTTP routes and JSON casing, SSH requests, pairing derivation, persistence, terminal ownership, and assistant request deduplication.
- Baseline: original Go server and relay pass `go test ./...` and `go vet ./...`, but contain no tests. Windows Rust 1.100, Android Rust targets, and NDK 28 are installed. No physical Android device is connected.
- Reference implementations remain in Git at `68eca28` under `server/` and `relay/`. Their production Go sources were removed after Rust route parity, service integration and legacy-peer compatibility checks passed.
- Verify third-party Rust APIs against downloaded crate sources/examples before use; never guess signatures.

## Phase 1: Establish the Rust workspace and compatibility tests

**How this serves the primary goal:** Shared contracts and regression tests prevent incompatible replacements.

- Create Cargo workspace crates for shared domain logic, workspace server, and transport/relay, with locked dependencies.
- Preserve WFY environment settings and public API shapes for native-client compatibility.
- Test pairing vectors, path validation, revisions, settings validation, authentication, and error handling.
- Use capability-based filesystem access; canonicalization followed by ordinary opens is not an equivalent replacement for `os.Root`.
- Verify formatting, unit tests, and warnings before committing the foundation.

## Phase 2: Replace services and integrate native clients

**How this serves the primary goal:** Users retain editing, Git, terminals, assistant conversations, and remote access.

- Port every workspace API, recovery workflow, branch policy, bounded subprocess execution, terminal session, and assistant lifecycle.
- Port nested SSH/WebSocket transport, persistent host identities, signed discovery registration, encrypted pairing, connection bounds, cancellation, and relay registry persistence.
- Move reusable pairing/domain logic into Rust and call it from native clients through narrow interfaces; keep platform keystore, DPAPI, UI, and lifecycle adapters native.
- Fix evidenced native defects: shutdown timeout cleanup, stale settings writes, worktree editor state, draft durability, and relay error preservation.
- Preserve installed CLI configuration and enforce bounded output, work, and shutdown.
- Verify disposable-repository workflows, concurrent saves, traversal/symlink rejection, terminal reconnect, assistant dedup/cancel, pairing interoperability, and relay outages.
- Do not delete the reference implementations until their replacement passes parity checks.

## Phase 3: Build, review, document, and push

**How this serves the primary goal:** The delivered project can be built, understood, and maintained.

- Update packaging, Docker/systemd setup, native build integration, CI, README, architecture, testing, and release instructions.
- Remove superseded Go implementations after the replacement is verified.
- Run Cargo tests, formatting and Clippy, native Windows build, Android build/lint, API and transport integration tests, and available Linux checks.
- Review changes with the graph tools where coverage exists; use focused source review where it does not.
- Commit independently reviewable changes only after their checks pass; push `rewrite/rust` to the confirmed `xamarnath` remote.
- Record actual checks and limitations. Device/VPS/account-backed workflows require real environments; never report an unperformed check as passed or claim exhaustive absence of bugs.
