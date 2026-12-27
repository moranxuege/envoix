# AccessKit winit adapter for Envoix

The Rust sources are unchanged from the Apache-2.0 licensed
[accesskit_winit 0.32.2](https://crates.io/crates/accesskit_winit/0.32.2)
by the AccessKit contributors. The crate archive SHA-256 is
`1fe9a94394896352cc4660ca2288bd4ef883d83238853c038b44070c8f134313`.
The [upstream license](https://github.com/AccessKit/accesskit/blob/1bbcf100942bac96c2c3a4a91cb67b0b20201a24/LICENSE-APACHE)
comes from the commit recorded in that archive.

Only the Windows GUI enables eframe and the AccessKit winit adapter.
Its upstream defaults also resolve the Unix D-Bus stack, which requires
zbus 5 and cannot take the fix for
[RUSTSEC-2026-0724](https://rustsec.org/advisories/RUSTSEC-2026-0724.html).
The packaged manifest leaves `accesskit_unix` and its `async-io` runtime
opt-in, retaining the standard Windows adapter. Examples, development
dependencies and unrelated package files are omitted.

Remove the workspace patch once egui-winit can select platform features
directly or upstream resolves a patched zbus. Recheck the Windows
`accesskit_windows` dependency and run the full lockfile audit on updates.
