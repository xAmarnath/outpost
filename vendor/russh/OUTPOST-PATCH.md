# Outpost transport compatibility patch

Source: crates.io `russh` 0.65.4, upstream commit
`4977b1afba8802137ac93f3e2c8bf916c35f437c` (`russh/`).

Original `.crate` SHA-256:
`569d8c45e20c123af2fc5ecb4803fde0a98572449ba4c24ed97741d7b02fedf7`.

The upstream Apache-2.0 license is retained as `LICENSE.txt`.

Outpost requires the existing `outpost-register@v1` global request, signed
over the SSH session ID. Upstream supports sending arbitrary client global
requests but rejects them in its server before application handlers run.

The patch adds:

- `server::Handler::global_request`, defaulting to rejection, dispatched only
  for otherwise unknown global requests. The existing reply flag governs replies.
- Read-only `session_id()` accessors on client and server sessions, exposing
  the original negotiated identifier without changing key exchange or cryptography.

No authentication bypass, packet-format changes, or algorithm changes are made.
Application integration tests exercise valid registration, tampered signatures,
and cross-session replay rejection. Reevaluate this patch when upgrading russh
and remove it when equivalent upstream APIs exist.
