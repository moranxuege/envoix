# Envoix v0.3 as-built security model

Status: active release review; open release blockers are listed below.

Reviewed baseline: 2026-09-08

This document describes the implementation on the personal repository’s `dev` branch. It replaces the
2026-07-19 security-review work draft as the source for current claims. It does
not claim that an untagged development build is ready for public distribution.

## Assets and trust boundaries

The protected assets are file contents, invitation and Relationship secrets,
device trust decisions, durable Engine state, delivery evidence, diagnostic
reports, signing credentials, and release artifacts.

Envoix crosses the following trust boundaries.

1. Presentation to the application Engine
2. Application Engine to a platform vault and filesystem adapter
3. CLI to a standalone per-user Agent
4. Endpoint to the broker and relay
5. Browser to a temporary LAN download listener
6. Source repository to CI, signing services and distribution artifacts

The broker and relay are not trusted with file contents or authentication
secrets. They do observe connection timing, endpoint identifiers, Room
locators, traffic volume, and direct addresses visible to their transports.
Display names are untrusted metadata and never device identity.

## Attacker model

The release considers:

- a remote client that guesses Room locators, floods joins, sends malformed
  frames, or exhausts bounded server state;
- a nearby client that advertises forged BLE, mDNS, NFC, or Wi-Fi Aware data;
- an authenticated but malicious peer that offers hostile paths, oversized
  manifests, excessive content, or corrupted blocks;
- a different local OS user attempting to control a desktop Agent;
- a server, relay, network, log, or backup operator observing metadata;
- a dependency, CI action, signing credential, or release artifact being
  replaced;
- accidental corruption, crash interruption, lost permission, and stale v0.2
  state.

A process already running as the same OS user as Envoix, a compromised kernel,
and malicious firmware or storage hardware are outside the application
boundary. Envoix minimizes same-user exposure but cannot treat that account as
an adversarial sandbox.

## Implemented controls

### Pairing and remembered Relationships

- Complete InviteV2 payloads carry a random 256-bit ticket. Human Room Codes
  use six public decimal locator digits plus eight uniformly sampled lowercase
  Base36 secret characters (about 41.4 hidden bits).
- Invitations have canonical parsing, role and capability validation, a
  five-minute expiry, context commitments, and explicit replay/legacy errors.
- Control and data authentication use separate HKDF-derived SPAKE2 inputs.
  HMAC confirmation binds roles, methods, nonces, transcript, invitation
  context, and the live QUIC TLS exporter.
- Remember is created only after mutual authenticated consent. Each generation
  derives separate locator, control, data, and presence values; one previous
  generation is retained only for bounded crash recovery.
- BLE carries only a secret-free verification locator. NFC, QR, clipboard, and
  deep-link carriers are untrusted transports for the strictly parsed
  invitation, not independent authenticators.

The detailed transcript is specified in [Pairing authentication](../auth.md).

### Temporary browser downloads

An explicit browser share serves selected files over unencrypted HTTP.
The URL and its QR code contain the same random 128-bit bearer secret.
Anyone who obtains it and can reach the listener can download the files.
Use a trusted LAN. An observer on the network may read the link and content.
Never log the URL. Browser access creates no authenticated Room, device
trust or delivery proof.

The listener binds one private IPv4 address or a loopback address for
local use. It limits concurrent clients to 12. New requests expire after
15 minutes, including time asleep. Active downloads may finish after
expiry. Stopping the share closes active connections. See the
[sharing instructions](../../README.md#download-in-a-browser) for each platform.

### Broker abuse and resource control

- A creator is the only parked side. A joiner without a compatible creator is
  rejected instead of consuming a waiter slot.
- Short Rooms have a six-attempt cumulative budget, a token bucket, a fixed
  lifetime, and a tombstone. EndpointId, observed IP, subnet, per-Room, and
  global concurrency limits are independent and bounded.
- Handshake, Join, relay, idle-frame, slow-frame, and close deadlines are
  explicit. Frames are bounded before decoding and retry guidance is capped.
- Relay addresses are not mistaken for source IPs. Limit state has an entry cap
  and idle TTL. Metrics use fixed counters rather than attacker-controlled
  labels.

The tunable values and semantics are in
[Room abuse protection](../room-abuse-protection.md).

### Transfer and filesystem safety

- Manifest v2 bounds encoded size, roots, entries, path depth, component bytes,
  block size, and control frames. Arithmetic is checked and malformed input
  receives typed failure.
- Incoming offers above the automatic threshold or half of allocatable Inbox
  space require explicit approval. Payload processing does not begin before the
  authenticated offer is accepted.
- Relative paths reject traversal and unsafe components. Local publication uses
  owned staging, symlink checks, platform no-replace operations, keep-both name
  allocation, durable checkpoints, and verified BLAKE3 content digests.
- Payload completion alone is not delivery. The sender reports Delivered only
  after verifying the receiver's persistent delivery proof.
- Lifecycle cleanup never includes the Inbox. Corrupt or unsupported Engine
  state fails explicitly rather than being silently replaced.

### Secret ownership and local control

- Ordinary Engine JSON stores only bounded vault references. Secret buffers are
  non-serializable, zeroized where practical, and redact their debug output.
- The signed macOS app owns the original data-protection Keychain group.
  Its runtime checks the entitlement before opening the desktop store.
  Keychain operations disable interactive authentication. A locked vault
  can be retried after unlocking. The Apple remembered-peer store leaves
  unchanged credentials in place on reconnect. If writing its device index
  fails after a credential change, it attempts to restore the prior value.
- Android uses a non-exportable Keystore wrapping key and Windows uses
  current-user DPAPI. WSL uses a documented owner-only file fallback.
- Unix Agent sockets are owner-only and verify the peer UID. Windows Named
  Pipes use an owner-SID DACL, reject remote clients, and verify each client
  process SID before command decoding.
- Local commands and responses are versioned and bounded. Unsupported Agent
  protocol versions and Engine schema versions fail closed.

### Diagnostics and privacy

- Production defaults contain no diagnostic server. Native remote upload is
  available only in Debug/developer mode, requires a process-injected bearer
  token, and starts only from an explicit user action.
- Apple and Android accept only HTTPS diagnostic URLs and never fall back to
  HTTP. The server refuses a non-loopback diagnostic listener without its own
  TLS certificate and key; loopback HTTP is for local development or a TLS
  reverse proxy only.
- Upload and report retrieval use separate bearer policies and fail closed when
  unset. Socket-source upload and view token buckets are independent, emit 429
  with `Retry-After`, and keep only bounded, expiring limiter state.
- Bodies, rooms, sides, room logs, per-room clients, and total in-memory bytes
  are bounded. Default report retention is one hour after last activity and is
  memory-only.
- Core secret types, source and destination paths, invitations, verification
  codes, credentials, and transfer capabilities have redaction tests.
  Diagnostic reports can still contain filenames, device labels, timing, and
  failure context; the explicit upload action is the consent boundary.
- `--unsafe-open-log-view` is a development-only escape hatch. A public
  deployment must not use it. Forwarding headers are not trusted; when a
  loopback reverse proxy is used, that proxy must apply client-source limits.

### Release supply chain

- Rust, Android, Apple, cargo-audit, cargo-cyclonedx, XcodeGen, and CI action
  versions are pinned. Every external GitHub Action reference is a full commit
  SHA and is checked by the release contract.
- CI rejects RustSec vulnerabilities and unsound advisories. The accepted
  warning paths and exit criteria are in
  [Dependency security](dependency-security.md).
- `cargo-deny 0.20.2` rejects Rust dependencies without a reviewed SPDX
  license choice and rejects unknown registry or Git sources. The current lock
  graph contains only crates.io registry dependencies plus workspace/vendored
  paths; it contains no Git dependency.
- Android CI regenerates the direct runtime CycloneDX 1.6 SBOM and fails when a
  component lacks an audited Apache-2.0 or BSD-3-Clause choice. Unknown license
  names and previously unaudited SPDX expressions fail closed.
- Gitleaks runs on pushed Git history with a full checkout and with findings
  artifacts/comments disabled. The repository also has GitHub secret scanning
  and push protection enabled. Historical false positives are accepted only by
  exact finding fingerprint in `.gitleaksignore`, never by directory or rule.
- The desktop/broker packaging workflow produces sorted SHA-256 checksums, a
  source revision manifest, CycloneDX 1.5 SBOMs for CLI, Agent, and broker,
  build provenance from each platform build job, and signed SBOM attestations.
  The broker is compiled in an immutable Rust 1.96.0/Bullseye container and
  rejected if its ELF interpreter or maximum required glibc exceeds policy.
- Android production signing is process-injected and all-or-none. Tag builds
  fail without the protected keystore inputs and independently pinned public
  certificate digest; APK/AAB provenance and Android plus embedded-Rust SBOM
  attestations are created only after identity and package validation.
- Bundle validation rejects missing, extra, empty, implausibly small, or
  platform-format-mismatched binaries and verifies each SBOM component and
  version before anything can enter the publishing job.

## Residual risk and release blockers

| ID | Severity | Status | Required closure |
| --- | --- | --- | --- |
| V03-SEC-01 | high for stable public distribution | open; Android production signing verified | Full rehearsal 34207922558 verifies approved Android signing. September 5 macOS notarization covers an older source only; notarize the exact final app. iOS export/TestFlight evidence and Windows publisher signing remain outstanding. Preview downloads explicitly label unsigned/CLI limitations; never publish a debug, test-key, or unlabeled unsigned app as stable v0.3.0. |
| V03-SEC-02 | high for support claims | open | Complete the physical iPhone, iPad, Android, Windows, macOS, and Linux/WSL reference matrix, including revoke, reconnect, resume, and legacy-state rejection. |
| V03-SEC-03 | medium | accepted for RC, recheck at tag | The Rust `spake2` backend is not independently audited. InviteV2 adds transcript and exporter binding but does not replace a cryptographic audit. Keep the experimental statement in user-facing technical documentation. |
| V03-SEC-04 | low/medium | accepted with restriction | Human Room Codes have about 41.4 hidden bits, not the 256 bits of a complete InviteV2 ticket. The five-minute lifetime, six-attempt budget, tombstone, and source limits are mandatory; prefer QR/NFC/full invitation for unattended or high-risk use. |
| V03-SEC-05 | low/medium | accepted for WSL | The WSL fallback vault is protected by owner-only filesystem permissions, not hardware-backed storage. A multi-user or weakly administered WSL host needs an external secret store. |
| V03-SEC-06 | low | preview warning reviewed; recheck before stable tag | Fresh audit has zero vulnerabilities/unsound warnings. `paste 1.0.15` is unmaintained; `spin 0.10.0` and `der 0.8.0` are yanked. Upstream attributes the der yank to minimal-versions CI. Review/update der and refresh all dependency evidence before stable tagging. |
| V03-SEC-07 | availability/privacy | operational restriction | A relay or broker can deny service and observe metadata. End-to-end authentication protects content and peer admission, not availability or traffic-analysis resistance. |

No open high-severity item in this table is accepted for the v0.3.0 public tag.
The release process must retain evidence that V03-SEC-01 and V03-SEC-02 are
closed, and refresh dependency evidence immediately before tagging.

## Reporting and review maintenance

Security reports should identify the affected version, platform, trust
boundary, reproducible input, and whether file contents or credential material
were exposed. Do not attach a live invitation, Room Code, bearer token,
credential blob, signing file, or private diagnostic report to a public issue.

Any change to invitation grammar, authentication transcripts, vault ownership,
Agent peer validation, destination publication, diagnostic transport, server
limits, signing, or release provenance requires updating this document and a
negative test at the owning boundary.
