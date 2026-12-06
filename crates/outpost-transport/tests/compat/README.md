# Legacy SSH compatibility fixture

This independent Go peer uses the previous clients' `golang.org/x/crypto/ssh`
implementation. It checks password authentication, stable OpenSSH identities,
loopback forwarding, v1 signed registration, reverse forwarding and cross-session
replay rejection against the Rust services. Go is used only for this optional
compatibility check; production builds and the regular Rust tests do not need it.

From this directory:

```sh
go build -o ../../../../target/outpost-go-peer .
```

Then from the repository root:

```sh
OUTPOST_GO_PEER="$PWD/target/outpost-go-peer" cargo test -p outpost-transport legacy_go_peer_compatibility -- --ignored --nocapture
```

On Windows, build `outpost-go-peer.exe` and set `$env:OUTPOST_GO_PEER` to its
absolute path before running the same Cargo command.
