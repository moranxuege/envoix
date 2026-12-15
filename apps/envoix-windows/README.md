# Envoix for Windows

`envoix-windows` hosts the Rust transfer runtime inside the egui application.
The UI sends typed requests to a dedicated worker thread. While the window
is open the worker drives network tasks even when there are no UI commands.
Quitting cancels those tasks and releases the state directory. The next
launch opens the same store, DPAPI credentials and Inbox preferences.

The GUI does not install or launch a service. For an existing installation,
stop the standalone Agent with `envoix agent stop` before opening the GUI.
The old scheduled task remains installed until explicitly removed. If another
process owns the store, the UI reports the conflict and offers a retry.
Existing `%LOCALAPPDATA%\Envoix\config\agent.json` settings are honored.

## Development

Run checks through the repository build-cache guard:

```powershell
bash scripts/with-build-cache-guard.sh cargo.exe clippy --locked `
  -p envoix-windows --all-targets -- -D warnings
bash scripts/with-build-cache-guard.sh cargo.exe test --locked `
  -p envoix-windows
bash scripts/with-build-cache-guard.sh cargo.exe build --locked --release `
  -p envoix-windows
```

The GUI can run on its own without sibling CLI or Agent executables.

The interface loads an installed Microsoft YaHei or SimSun font as a CJK
fallback. It never writes invitation material, verification codes, or raw
credentials to logs.

## Verification

### Visual snapshot without stealing the desktop

The renderer can capture its own framebuffer and exit. This is deliberately
separate from an operating-system screenshot so a full-screen application
cannot obscure the evidence:

```powershell
$env:ENVOIX_UI_SCREENSHOT = "$PWD\envoix-devices.bmp"
$env:ENVOIX_UI_PAGE = "devices" # devices, activity, inbox, or settings
.\target\release\envoix-windows.exe
Remove-Item Env:ENVOIX_UI_SCREENSHOT
Remove-Item Env:ENVOIX_UI_PAGE
```

Screenshot mode starts without taking focus and ignores pointer input. Do not
publish a snapshot that contains a private device label or Inbox filename.

### Foreground file-picker and delivery proof

The foreground gesture is a separate gate from rendering and Agent transfer
tests. Use a non-sensitive fixture and retain these observations together:

1. Record the sender fixture size and SHA-256.
2. In the GUI, choose a paired device, open the native picker, select the
   fixture, and confirm its name appears in the Room before pressing Send.
3. Record the returned transfer ID and wait for Activity to say `已送达`.
   Queued or 100% uploaded is not sufficient.
4. On the receiver, reveal the saved Inbox root and compare its size and
   SHA-256 with the sender fixture.
5. Queue another transfer with the peer offline and exit the application.
   Verify no Agent was launched. Bring the peer online and check that nothing
   arrives until the application reopens. Check the original transfer ID and
   verify the delivered hash.

### Authenticode and SmartScreen

Signing requires a Windows code-signing identity; the Apple development Team
does not provide one. A release-signing rehearsal must use the CA or signing
service's RFC 3161 timestamp URL and then pass both native checks:

```powershell
signtool sign /fd SHA256 /td SHA256 /tr <timestamp-url> /sha1 <thumbprint> `
  .\Envoix-Windows-x86_64.exe
signtool verify /pa /all /v .\Envoix-Windows-x86_64.exe
Get-AuthenticodeSignature .\Envoix-Windows-x86_64.exe | Format-List *
```

`Get-AuthenticodeSignature` must report `Valid`, the signer subject must match
the intended publisher, and the timestamp must remain valid with the signing
certificate offline. SmartScreen is a separate reputation gate: download the
exact release asset over HTTPS in a clean Windows VM or Windows Sandbox so it
has Mark-of-the-Web, verify its published SHA-256, and record the publisher and
SmartScreen result. A locally copied or self-signed executable does not prove
public-download reputation.

Primary references: [Microsoft SignTool][signtool],
[Get-AuthenticodeSignature][authenticode], and
[Microsoft Defender SmartScreen][smartscreen].

[signtool]: https://learn.microsoft.com/windows/win32/seccrypto/signtool
[authenticode]: https://learn.microsoft.com/powershell/module/microsoft.powershell.security/get-authenticodesignature
[smartscreen]: https://learn.microsoft.com/windows/security/operating-system-security/virus-and-threat-protection/microsoft-defender-smartscreen/
