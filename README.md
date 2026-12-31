# Envoix

Envoix is a native, authenticated device-to-device transfer application for
files, folders, Photos, and Share-provider content. Native transfers use one
canonical Manifest v2 job from local preparation through receiver save and
delivery proof.

v0.3.0 is an active architecture-reset release. Its scope, compatibility
policy, engineering rules, and milestone gates are documented in the
[v0.3 architecture index](docs/v0.3/README.md). The v0.2.2 download page
remains the current public release until those gates are complete.

**[Download Envoix / 下载 Envoix](https://envoix.cc)**

## Core behavior

- One immutable sealed job can contain multiple files and folders, including
  empty directories and multiple roots.
- Source enumeration and validation start locally when items are selected.
  Hashing may finish opportunistically while payload reading begins, so a slow
  preflight never blocks connection startup. No offer is sent before the
  explicit Send action seals the job.
- The receiver can inspect the authenticated inventory before payload and must
  choose its save method before accepting it.
- A sender remains in “waiting for receiver to save” after payload transfer.
  Delivered is reported only after the receiver has saved the verified roots
  and returned a persistent delivery proof.
- Interrupted jobs resume from durable per-entry checkpoints. A completed
  delivery proof can be replayed without retransmitting payload.
- Existing destination names use keep-both allocation. The receiver's final
  saved names are part of the result set and delivery proof.
- In Copy After Verify mode, the receiver keeps the private payload through
  the save and the durable result write. It then removes verified staging
  files and empty job folders. Changed files and unlisted items stay in place.
  Recovery may recheck a private copy if its original file handle is gone.

Manifest v1 and the former single-file protocol are not supported.

## Testing nearby discovery

On Android, iOS and macOS, enable **Developer mode** in Settings. Switch
**Bluetooth discovery (BLE)** and **Local network discovery (mDNS)** off
independently to isolate nearby discovery and invitation delivery. A change
restarts active discovery, clearing old results and pending nearby invitations.
Turning off developer mode restores both sources while retaining your choices
for the next test.

The discovery switches leave system radios, QR and manual invitations,
remembered connections and transfer routing alone. Android currently offers
publisher and subscriber probes in developer settings, with no automatic
Wi-Fi Aware provider in the nearby list.

On supported iOS 26 devices, enable **Wi-Fi Aware only for file data** to
test a transfer to a specific paired Wi-Fi Aware peer. The authenticated
Room still needs internet access. The file endpoint binds only the Wi-Fi Aware
transport. A failed link stops the attempt, including during connection setup.
The setting is off by default and has no effect on other peers or relay-only
requests.

## Download in a browser

Choose **Share in a browser** on the Android, iOS or macOS connection
screen or in the Windows sidebar (通过浏览器分享).
Select files or folders and the private IPv4 address reachable from
the receiving device. Tap **Create download link** to show a QR code and URL.
Keep the sheet open. Stopping the share, dismissing the sheet or putting the
mobile app in the background cancels all downloads. Reopening the app never
restarts a link. Browser selections are independent of queued Room sends.

Android stages the selected provider files in a temporary app cache without
taking a lasting URI grant. Allow enough free space for those copies. Apple
uses the selected file URLs. On iOS a Photos import stays in the sheet's own
directory, separate from files waiting in the Share extension. Closing the
sheet releases temporary files and leaves originals alone. Both mobile apps remove
abandoned browser drafts at the next launch after a forced exit.

For the CLI, choose the sending device's private IPv4 address and keep the
command open. To preview on the same device, use `127.0.0.1`.

```sh
envoix share --bind 192.168.1.8 --port 8080 report.pdf photos/
```

Scan the terminal QR code or open the printed URL on a device that can reach
that address. Omit `--port` for a free port. The link admits new downloads for
15 minutes. Downloads already in progress can finish. Ctrl+C closes the
listener and stops all downloads immediately. No Agent or cloud upload is
involved.

**Anyone with the link can read the selected files.** HTTP is unencrypted.
Use a trusted local network with device-to-device traffic enabled.
Keep the URL private and do not forward the port. Use the native transfer
flow for authenticated peers, private content and delivery proofs.

The page lists nested files and supports independent byte ranges on each
file. For folders or multiple files, **Download all as ZIP** includes every
page and preserves empty subfolders. Select at least one regular file.
Envoix streams the ZIP without compression or a temporary archive. It makes
names portable and adds numbered suffixes to avoid collisions. A ZIP download
restarts from the beginning after interruption. For resume, use individual
file links. Keep the originals unchanged and the share open until completion.
`--json` prints one `web_share_ready` event containing the temporary URL, so
treat that output as private.

## CLI

### Persistent desktop Agent

The Agent gives Linux/WSL and Windows a durable Inbox and Outbox while the CLI
remains its local controller:

#### Linux/WSL

```bash
scripts/with-build-cache-guard.sh cargo build -p envoix-agent -p envoix-cli

# Install both binaries and start a systemd user service. This keeps the Inbox
# in the repository for the current development workflow.
target/debug/envoix agent install --inbox "$PWD/inbox" --device-name WSL

# In another shell, create an ordinary Room plus a one-time verification code.
~/.local/bin/envoix agent status
~/.local/bin/envoix agent pair --name MacBook

# On the Mac, enter the printed Room code, then enter the six-digit code when
# Envoix asks to verify WSL. The signed macOS app reconnects and saves the
# credential in the original Keychain group. No transfer is required to finish pairing.
~/.local/bin/envoix devices list
~/.local/bin/envoix devices forget MacBook --yes
~/.local/bin/envoix transfers create --device MacBook ./photo.jpg ./folder
~/.local/bin/envoix transfers list
~/.local/bin/envoix transfers show '<transfer-id>'
~/.local/bin/envoix inbox list
~/.local/bin/envoix inbox latest
~/.local/bin/envoix inbox set-directory /absolute/path
~/.local/bin/envoix agent diagnostics

# Replace both installed binaries from a newly built pair. This preserves
# settings and Agent data when the Engine schema is compatible.
target/debug/envoix agent update --agent-binary target/debug/envoix-agent
```

Use `envoix agent stop`, `start`, and `restart` to manage the installed service.
`envoix agent uninstall` removes the service and installed binaries while
preserving settings, Engine state, credentials, and Inbox files. The explicit
`uninstall --delete-state --yes` form also removes allowlisted Engine state and
credentials, but still never removes received Inbox files. The installer
enables systemd user-service autostart but does not edit `/etc/wsl.conf`; if
systemd is unavailable, its error includes the equivalent foreground command.

The v0.3 test cycle intentionally breaks v0.2 ProductStore and Engine schema
v1 state. If startup reports `unsupported legacy state`, reset Agent-owned
state with `target/debug/envoix agent uninstall --delete-state --yes`, install
the new binary pair again, and re-pair devices. This removes Relationships,
credentials, and transfer history; the allowlisted cleanup still preserves
the configured Inbox and unknown files.

#### Windows 10/11

Start the graphical client on its own. It opens the existing store and
stops transfers on quit. If a previously installed Agent owns the store,
stop it before opening the GUI.

```powershell
.\Envoix-Windows-x86_64.exe
```

To run the optional standalone Agent instead, use PowerShell:

```powershell
.\envoix-cli-windows-x86_64.exe agent install `
  --agent-binary .\envoix-agent-windows-x86_64.exe `
  --device-name Windows
& "$env:LOCALAPPDATA\Envoix\bin\envoix.exe" agent status
& "$env:LOCALAPPDATA\Envoix\bin\envoix.exe" agent restart
```

The GUI provides paired-device Room cards, file/folder selection, transfer
activity with delivery-state distinctions, pending-offer approval, Inbox
reveal, pairing, revocation, and in-process diagnostics. The GUI and the
optional standalone Agent cannot own the same store concurrently.

The installer copies the CLI/Agent pair under `%LOCALAPPDATA%\Envoix\bin`, keeps settings
under `%LOCALAPPDATA%\Envoix\config`, and registers `Envoix Agent <user-SID>` as
a current-user Task Scheduler task. It runs only with an interactive user token
at limited privilege, starts at logon, and retries failures without storing a
password. The same update and uninstall commands and Inbox-preservation policy
shown above apply on Windows.

`devices forget <ID-or-label> --yes` revokes that remembered credential and
stops future reconnects without deleting completed Inbox files or history.
On desktop, failed sends to that device keep their error history and lose the
retry action. Envoix releases their private copies and resume data. Other
devices keep their own queued copies and retry options.
`transfers create` seals the selected roots into durable content and queues one
Transfer. The desktop runtime resolves a device name before scanning files.
Renaming the device keeps the original recipient. Revoking trust during
preparation prevents queuing, even if a new device takes the same name.
If the remembered Room is connected, the peer immediately receives the normal
file offer. Otherwise the runtime dispatches it after reconnect. A process
restart preserves queued and in-flight state.

Queued desktop sends and Apple Files selections in remembered rooms use a
single snapshot per task when the combined file size is at most 100 MiB
and the outbox has room within its 1 GiB payload budget per job store.
Larger tasks, a full cache or a failed copy leave the entire task using
original file references. Keep those originals available and unchanged.
Delivery, rejection and cancellation release desktop snapshots. Queued,
paused and retryable desktop sends expire seven days after enqueue,
measured from the sealed job file's modification time. Envoix checks on
startup, hourly while running and before dispatch. Active transfers are
exempt. No cleanup process runs after quit. Expired pending sends appear
as canceled. Expired retryable failures are removed. If the sealed record
is missing, the private copy's directory timestamp provides the fallback
deadline. When both are missing from an accessible queue the job expires
immediately. An unavailable queue directory defers cleanup.

The Apple and Android remembered-room queues show the local removal time.
Waiting entries and those needing attention expire seven days after they
were first queued. A retry keeps the same deadline. An offer or transfer
already in progress can finish. After a full exit the next launch handles
overdue entries. Cleanup keeps the original files and any private copies
still owned by another transfer. An outstanding offer or a running transfer
blocks removal of the whole room. The app checks these conditions before
discarding any queued files.

The Apple queue shows whether a task has a copy or still needs the
originals. A snapshot needs no bookmarks. Photos, clipboard and Share
extension imports already have a private copy. They stay in their own
staging area and skip the snapshot pass. The 24-hour draft cleanup applies
to unclaimed imports. A queued copy stays available until its last transfer
releases it. At launch the app reclaims abandoned drafts and snapshots after
checking the queue. If the queue cannot be read, manual cache cleanup stops.

Android reads each source through its temporary picker grant and resumes
from the staged copy. It requests a persistent grant only for a custom
destination folder. Provider staging is separate from the snapshot budget.
On cold launch Android checks abandoned source copies against the room
queue and resumable sessions. An unreadable index defers cleanup. Recovery
leaves original documents, incoming files and destination receipts alone.
Queue inspection needs no idle service. Finishing or canceling a send
releases its staged copy once the last native reader and queue owner let go.

Android opens without a notification prompt. To see transfer notifications,
choose **Settings → Manage transfer notifications**. Opening a picker keeps
remembered connections available while you select files. Closing the last
window releases that connection request even if the picker never returns.

On macOS, the signed application owns the runtime and reuses the original
Keychain group. Quitting stops transfers and keeps queued sends. See the
[upgrade notes](apps/envoix-apple/README.md#macos-application-runtime).

Remembered peers appear as devices. Choose **Send**, or drag files
and folders directly onto a device; Envoix opens the normal review screen and
still requires the explicit final **Send** action. An installed app also adds
**Finder > Services > Send with Envoix** for selected files and folders.
**Paste File or Image** remains available for Finder items, existing paths, and
clipboard images. Clipboard images are materialized in Envoix's durable source
cache before entering the same Manifest v2 and remembered-room queue used by
ordinary files.

See [the Agent MVP design](docs/design/agent-mvp.md) for trust, persistence,
network-path behavior, and the WSL networking modes.

### QR/direct invite

```bash
# Receiver
cargo run -p envoix-cli -- receive --enable-mdns --output ./received

# Sender: paste the invite printed by the receiver
cargo run -p envoix-cli -- send --invite '<invite>' ./photo.jpg ./folder
```

### LAN mDNS with a shared token

```bash
# Receiver
cargo run -p envoix-cli -- receive --enable-mdns \
  --token shared-token-123 --output ./received

# Sender
cargo run -p envoix-cli -- send --enable-mdns \
  --token shared-token-123 ./photo.jpg ./folder
```

### Manual endpoint

```bash
# Receiver prints its peer descriptor
cargo run -p envoix-cli -- receive \
  --token shared-token-123 --output ./received

# Sender uses that descriptor
cargo run -p envoix-cli -- send \
  --peer '<endpoint-id>@<address>' \
  --token shared-token-123 ./photo.jpg ./folder
```

The sender accepts additional positional files/folders as roots of the same
job. `--compression never|always|smart` selects the sealed compression policy.
With two compatible peers, Smart adapts each block to compression ratio, CPU
time and observed transfer speed. Older peers keep a fixed encoding per file.
The receiver defaults to direct save; `--save-mode copy-after-verify` explicitly
accepts an additional verified copy and its peak-space cost. Exceptionally
large offers require `--approve-large-transfer`.

Runtime TOML configuration is transport-only:

```toml
data_stream_window = "32MB"

[candidates]
allow = ["192.168.0.0/16"]
deny = ["100.64.0.0/10"]
```

## Repository layout

- `crates/envoix-protocol`: authentication envelope and Manifest v2 frames.
- `crates/envoix-transfer`: canonical job preparation, sequential data plane,
  destination planning, checkpoints, compression, and delivery authority.
- `crates/envoix-session`: authenticated iroh, Room, mDNS, and resume sessions.
- `crates/envoix-ffi`: UniFFI surface for Apple and shared native semantics.
- `crates/envoix-client::product`: remembered-device, Inbox, and local Agent
  command contract.
- `crates/envoix-runtime`: desktop Engine, Inbox and Outbox. The Windows app
  and macOS bindings open it directly for the lifetime of the application.
- `apps/envoix-agent`: optional standalone host for CLI users on Windows,
  Linux and WSL. Owns argument parsing, process signals and service readiness.
- `apps/envoix-windows`: graphical client of the in-process runtime.
- `crates/envoix-ffi/src/android_jni`: exceptional Android runtime and platform save JNI gate inside the typed native core.
- `apps/envoix-apple`, `android`, `apps/envoix-cli`: native front ends.

See [the Manifest v2 contract](docs/design/manifest-v2-goal0-contract.md) for
the protocol and persistence boundaries, and [authentication](docs/auth.md) for
the SPAKE2/channel-binding model. [Rendezvous deployment](docs/rendezvous-deployment.md)
covers running your own broker.

## Debug build marker

Before distributing a new device build, keep these labels identical so testers
can identify the installed build:

- Apple: `apps/envoix-apple/Sources/Support.swift`
- Android: `android/app/src/main/java/dev/envoix/app/DebugBuild.kt`

UDP GSO remains disabled on Android for emulator and device compatibility.

Run `ANDROID_SERIAL=emulator-5554 scripts/android-instrument-smoke.sh` on
a running test emulator. Substitute its serial and match the build ABI to
the image. The script installs the debug app and test APK, checks startup,
then runs the typed binding, queue, remembered device and NFC codec suites.
It requires a positive passing test count. Set `ENVOIX_ANDROID_TEST_CLASS`
to run a specific class or method. Set `ENVOIX_SKIP_BUILD=1` only when both
debug APKs have already been built.
