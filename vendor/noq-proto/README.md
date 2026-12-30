# Envoix patch for noq-proto 1.1.0

The manifest, sources, benchmark and licenses come from the published
[noq-proto 1.1.0 crate](https://crates.io/crates/noq-proto/1.1.0)
at [92a164e](https://github.com/n0-computer/noq/tree/92a164ec475243eaa37304e3aecbb7c98f8df967/noq-proto).
The SHA-256 of the original crate archive is
`334c3c9833f7b2c573cceb9896ddc7aaeb58c8807cbb63211b24d1fe88bf866e`.

Envoix modifies only the keepalive timer in `src/connection/mod.rs`
and its send call in `src/connection/packet_builder.rs`.
When one endpoint probes first, the peer can return QUIC acknowledgments
on the selected path. Repeated inbound probes used to postpone the peer's
own backup probes until the first endpoint closed its otherwise working
backup for lack of inbound activity.

An incoming packet on a backup now preserves an already armed local probe.
Sending on the same path still reschedules it. Connection keepalives, path
validation, path idle timeouts and the wire format are unchanged.

To remove this patch, verify `mixed_endpoint_migrates_from_wifi_aware_to_ip_on_same_connection`
with asymmetric probe intervals against the upstream crate and remove the
Cargo override once both endpoints retain the backup and switch over.
