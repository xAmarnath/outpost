# Outpost 0.5.0 ? Rust services and shared core

The workspace host, embedded SSH endpoint, relay and shared pairing logic now run in Rust. Android keeps Kotlin/Compose and Windows keeps C#/WinForms. Both call the Rust core through native bridges.

## Changes

- Capability-based filesystem operations, atomic saves, content revisions and no-overwrite recovery.
- Settings revisions prevent one client from silently overwriting another client's changes.
- Ordered Android draft/chat persistence, background flush, persisted assistant request IDs and editor reset on worktree changes.
- Bounded terminal replay/output, session limits, process-tree cancellation and explicit shutdown cleanup.
- Durable Codex/Claude CLI conversations with resume, deduplication and cancellation. Prompt pipes close before waiting for CLI completion.
- Existing v1 encrypted pairing, signed SSH registration, host identities and nested SSH transport preserved; independent legacy Go peer coverage.
- Cargo workspace, automated Windows/Linux tests, Android build/lint/unit-test CI, Rust build scripts and updated deployment docs.

## Upgrade

Update Android and Windows host together. Keep the existing APK signing key, Android data, Windows configuration, host/relay SSH identities, relay registry and workspace `.wfy` directory. Old clients must upgrade before saving settings because revision checks are now required. API binding defaults to loopback; the Docker compose file explicitly binds inside the container.

Windows consoles end on host shutdown. Linux tmux jobs survive backend restarts but end with container or machine shutdown. Check `docs/VALIDATION.md` for measured results and remaining device/VPS/provider validation limits.
