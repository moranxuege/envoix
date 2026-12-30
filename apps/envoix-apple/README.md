# Envoix Apple app

The macOS and iOS SwiftUI clients are thin projections of the canonical
Manifest v2 Rust core exposed through the generated `EnvoixCore` UniFFI package.

## Prerequisites

- Xcode 16+
- `cargo-swift`
- `xcodegen`
- Rust targets `aarch64-apple-ios` and `aarch64-apple-ios-sim` for iOS builds

## Build

Use the repository wrappers so the shared build-cache guard owns Cargo and
DerivedData concurrency:

```bash
scripts/build-apple-core.sh
cd apps/envoix-apple
xcodegen generate
open Envoix.xcodeproj
```

`scripts/build-apple-core.sh` generates the ignored
`crates/envoix-ffi/EnvoixCore/` package and all Swift/C bindings from the Rust
declarations. Select `Envoix` for macOS or `Envoix-iOS` for an iPhone/simulator.

The iOS app and Share Extension require App Group
`group.com.envoix.app.shared`. A physical iPhone also needs the normal local
network, camera, signing, and Share Extension entitlements.

### macOS application runtime

The signed macOS application opens one in-process Rust runtime shared by all
windows. It does not register a login item or listen on a local control socket.
Quit stops network work. Queued sends remain in the existing store under
Application Support/com.envoix.app/agent-v1.

For an upgrade, quit the previous build and disable its login item if enabled.
A running legacy owner keeps its lock. After it stops, choose **Retry** on the
connection screen. A failed device-list refresh keeps the last successful
list. A successful transfer-status refresh cannot clear the device warning.
The signed app reuses the original data-protection Keychain group
`6638TTB2SF.com.envoix.engine.credentials` and service
`com.envoix.application-vault.v1`. No credential export or rewriting is needed.
If access fails, check the signing profile and unlock the Mac before retrying.
Do not delete the old state directory or Keychain items.

Use `scripts/apple-dev.sh macos-debug-signed` for a Keychain-enabled build.
Ad-hoc builds omit the group. `scripts/apple-dev.sh macos-test` uses an
isolated entry point and an in-memory test vault. Starting this test host skips
the normal window, menu bar, queue cleanup and session restoration.
Run `scripts/apple-dev.sh macos-keychain-test` to query the same access group
from a signed test host using a fresh random account and no return data.
This checks permissions without reading, writing or removing any pairing.
Use `scripts/apple-dev.sh macos-helper-test` for isolated legacy host tests.
For distribution, set `ENVOIX_MACOS_APP_PROFILE` to the Developer ID profile
for `com.envoix.app`, plus `ENVOIX_MACOS_DEVELOPER_ID` and
`ENVOIX_MACOS_NOTARY_PROFILE`, then run `scripts/apple-dev.sh macos-release`.
The signing check verifies the main app's access group and rejects a bundled
legacy login item.

## Saved devices on iOS

Each process shares one owner across scenes. When the device store is busy,
unavailable, or written in an unsupported format, the connection screen offers
**Retry**. Temporary rooms and browser sharing remain available. Retrying uses
the same directory and vault without resetting the index, creating a second
identity, or closing the current temporary room.

## Transfer model

- Files, folders, Photos, and Share Extension representations all become roots
  in one canonical transfer job.
- Local enumeration and validation begin immediately after selection. Hashing
  can continue on the streaming path without a separate preflight gate.
- Send is the only seal boundary. After it is tapped, the immutable Manifest v2
  offer is sent over Room, mDNS, manual endpoint, or direct invite routing.
- The incoming authenticated inventory is visible before payload. Ordinary
  offers continue automatically; exceptionally large offers require explicit
  approval.
- Receive exposes `Save directly` and `Verify, then copy` before the session is
  accepted. The latter explicitly pays the extra time and peak-space cost.
- The UI distinguishes transferring, verifying, saving, waiting for receiver
  save, finalizing delivery, and delivered. Delivered is never inferred from
  byte transfer alone.
- Completed received roots are read-only in the transfer UI and can be
  previewed, opened in Finder/Files, or shared through platform actions.

Settings select `Never`, `Always`, or `Smart` compression. The policy is fixed
when the job is sealed. `Never` sends raw data and `Always` uses Zstandard.
With Smart block support on both endpoints, the extension supplies the first
hint. Blocks under 4 KiB stay raw. The sender can sample up to 64 KiB from a
large block already in memory and combines compression time with actual
transport writes. Changing codecs requires a predicted gain above 15%, and
blocks that would grow stay raw. Reconnects start a fresh cost estimate.
Older peers retain the original per-file choice.

### Queue and temporary storage

On iOS, adding Files to a saved device's queue snapshots the complete selection
when it fits both the 100 MiB task limit and the 1 GiB snapshot budget. Larger
tasks keep references and their file permissions. Photos and extension drafts
already have private representations and do not need a second copy.

Only the saved-device outbox schedules a send after a relaunch. A temporary
room requires fresh authentication. The app never reconstructs credentials
or opens file paths from obsolete active-session records. It retires known
version 1 markers and defers cleanup for unreadable or unfamiliar state.

Replacing or canceling a prepared selection releases the job's private files.
After an interrupted cleanup, startup reclaims unowned sender records, staging,
snapshots and checkpoints created before launch. It skips other processes'
live work on macOS and leaves original selections and received files alone.

## Files and Photos

On iOS, Files can select multiple files, Folder can select one or more directory
roots, and Photos can select multiple assets. The Share Extension stabilizes provider
representations in the shared App Group; the main app imports them into the
same canonical job. Inaccessible descendants remain visible as source issues,
with reauthorization, accessible-only, and remove-root actions.

macOS supports mixed multi-file/folder selection and drag/drop through the same
job preparation API. Security-scoped source and destination access is retained
for the lifetime of the active job.

Paired peers are presented as devices on macOS. A device's
**Send** button opens the native multi-item picker, while dropping files or
folders onto that device submits those roots to the runtime. The runtime
validates and seals the sources before `CreateTransfer` succeeds. The app also
advertises a Finder service named **Send with Envoix**. It imports all selected
Finder URLs and brings the main window forward; choosing a paired device
then queues that selection. Invoking the Finder service by itself never starts
network transfer.

## Invitations

Both Send and Receive create an `envoix://invite/v2/<payload>` QR and can copy
that complete invite link. The naked internal InviteV2 Room Code is not a
public join credential. Foreground Room Control separately accepts
`envoix://room/<dddddd-xxxx-xxxx>` links and current no-`R` Room codes. Deep
links route to the invitation's authenticated joiner role; scans and clipboard
input inside a Send or Receive flow accept only a complete InviteV2 link.
Legacy invitation formats are rejected.

Pending InviteV2 credentials are process-memory-only. Apple relaunch records do
not persist full payloads, Room Codes, or tickets, so an invitation that was
still pairing must be created or entered again after process exit. Persistent
remembered-peer credentials remain deferred to Issue 58.

## Generated interface

The Rust declarations in `crates/envoix-ffi/src` are the source of truth.
Generated Swift, C header, module map, binary framework, and Swift package are
build products and are intentionally not tracked. Regenerate `EnvoixCore` after
changing the FFI surface before opening the Xcode project.
