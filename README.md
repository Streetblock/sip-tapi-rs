# SIP TAPI

[Deutsch](README.de.md)

A Rust softphone for SIP over secure WebSockets (WSS) or SIP/TLS. On Windows, the included TAPI service provider exposes a phone line to applications such as Cobra. On Ubuntu, the same softphone runs from a terminal. Calls use the computer's default microphone and speakers.

```text
Cobra or another TAPI application
              |
      StreetblockSipTapi.tsp
              |  local named pipe
              v
          sip-tapi  ----  SIP provider or PBX
              |
       microphone and speakers
```

The console and Windows TAPI support two calls on one registered account, with call waiting, hold, swapping and blind or attended transfer. A local three-way conference connects the headset user and two remote parties. The provider passes incoming caller ID to the TAPI application for contact matching when available. The SIP and media code originated in [Streetblock/sip-voice-rs](https://github.com/Streetblock/sip-voice-rs/tree/3fe748715922bdd242133772aac87aa71b501947).

## Configure a SIP account

| Transport | Example configuration | Requirements |
| --- | --- | --- |
| SIP/WSS | [config.example.json](config.example.json) | A provider or PBX that supports WebRTC with ICE and DTLS-SRTP |
| SIP/TLS | [config.g722-tls.example.json](config.g722-tls.example.json) | A reachable TLS proxy and SDES-SRTP, with G.722 for the example below |

For WSS, copy `config.example.json` to `config.local.json`. Set `sip.wss_url` to your provider's WebSocket endpoint and `sip.address` to your own SIP account URI. Set `sip.auth_user` when the authentication name differs from the SIP user. Set `sip.registrar` to a host URI such as `sip:registrar.example.net` when the registrar differs from the account domain.

Set `sip.system_tls` to `true` to use the system trust store. For an additional CA, point `sip.ca_pem` to a local PEM certificate. Relative paths are resolved from the JSON file. For WSS, configure any required STUN or TURN servers in `ice_servers`. The client reads your SIP password from `SIP_PASSWORD` or Windows Credential Manager. For authenticated TURN use `SIP_TURN_PASSWORD`. Git ignores `*.local.json`.

`audio_codecs` lists the voice codecs in preference order. The WSS default order is `OPUS`, `PCMU`, `PCMA`. To offer one codec, use `audio_codec`. For example, `"audio_codec": "G722"` offers G.722 only. The client reports the selected codec when audio starts.

The client uses 20 ms RTP packets. Opus uses 16 kHz mono PCM and a 48 kHz RTP clock. G.722 uses 16 kHz mono PCM and an 8 kHz RTP clock. PCMU and PCMA use 8 kHz for both. The client can receive Opus packets up to 120 ms.

## Ubuntu

Install a current stable Rust toolchain and the system build dependencies.

```bash
sudo apt install build-essential pkg-config libasound2-dev libssl-dev
git clone https://github.com/Streetblock/sip-tapi-rs.git
cd sip-tapi-rs
```

Prepare `config.local.json` as described above, then start the WSS client.

```bash
read -rsp 'Enter SIP password ' sip_password
printf '\n'
SIP_PASSWORD="$sip_password" cargo run --locked --features headset --bin sip-tapi -- --config config.local.json
unset sip_password
```

### Two calls in the console

Select your headset as the default input and output device before calling. Use `dial NUMBER` with three to twenty digits and an optional leading `+`. Use `quit` to end all calls and unregister.

| Command | Action |
| --- | --- |
| `calls` | List call IDs, states and numbers. |
| `answer [ID]` | Answer a ringing call, placing any connected call on hold first. |
| `hold [ID]` | Hold the connected call and suspend its microphone, playback and DTMF. |
| `resume [ID]` | Retrieve a held call when no other call is connected. |
| `swap [ID]` | Switch to the held call. The ID selects the destination. |
| `conference [ID1 ID2]` | Join the connected and held calls with the local headset user. |
| `split ID` | End the conference and put this participant on hold. Keep talking to the other party. |
| `hangup all` | End both calls in an active conference. |
| `blind NUMBER [ID]` | Transfer a call directly to a number in the registered SIP domain. Defaults to the connected call. |
| `complete ORIGINAL_ID CONSULTATION_ID` | Connect the original party to the consultation party. One call must be connected and the other held. |
| `hangup [ID]` | End a specific call or decline an offer. Defaults to the active call. |

Brackets mark optional IDs. If more than one call matches, supply the ID from `calls`. A waiting call appears as `Offering` with a terminal bell. A third incoming call receives SIP 486.

**Try a consultation.** Call a test extension. Once it is `Connected`, dial a second extension. The first call changes to `Held` before the second starts. After the second party answers, use `swap` to alternate. After `hangup`, use `resume` to retrieve the remaining call. If consultation setup fails, the client tries to restore the automatically held call. A call placed on hold manually stays held.

**Start a three-way conference.** Set up a consultation as above. When `calls` shows one `Connected` and one `Held` call, enter `conference`. Both calls change to `Conferenced` and each person hears the other two. Use `split 7` to hold participant 7, or `hangup 7` to disconnect just that party. If either party hangs up, the remaining call continues privately. Split the conference before sending DTMF.

The computer mixes the audio locally and must remain connected to both parties. The account must allow two calls and hold/resume via SIP re-INVITE. The conference works without a provider conference room or SIP REFER.

**Transfer after consultation.** Once the second party answers, check `calls`. If the original call has ID 7 and the consultation has ID 9, enter `complete 7 9`. Wait for `Transfer confirmed`. If the transfer fails, check `calls` before deciding which call to retrieve.

To switch between calls on either SIP profile, the PBX or provider must allow two calls and direction changes via SIP re-INVITE. The client offers `inactive` to hold and `sendrecv` to resume. The transport, keys and codec must remain unchanged. Transfer requires SIP REFER and a successful final NOTIFY. Attended transfer also requires Replaces.

Once connected, type `dtmf 123#` or a bare `#` and press Enter to send DTMF. Supported digits are `0`–`9`, `*` and `#`. The peer must negotiate RTP `telephone-event` at a clock rate supported by the selected voice codec.

### Guest call

For a WSS service that accepts guest calls, use `--guest SIP_URI`. The client makes one call and exits after it ends.

```bash
cargo run --locked --features headset --bin sip-tapi -- --config config.local.json --guest sip:echo@example.invalid
```

### Test G.722 over SIP/TLS and SRTP

Start by copying [config.g722-tls.example.json](config.g722-tls.example.json).

```bash
cp config.g722-tls.example.json config.g722-tls.local.json
```

In the copy, replace `sip.address` with your test account URI and set `sip.auth_user` or `sip.registrar` if your PBX requires it. This example offers G.722 on its own. Use a second extension on your PBX that can negotiate G.722.

```bash
read -rsp 'Enter SIP password ' sip_password
printf '\n'
SIP_PASSWORD="$sip_password" cargo run --locked --features headset,classic-sip \
  --bin sip-tapi -- --config config.g722-tls.local.json --sip-tls pbx.example.net
unset sip_password
```

Replace `pbx.example.net` after `--sip-tls` with your TLS proxy hostname. The default TLS port is `5061`. To use another port, add `--sip-tls-port PORT`. After `SIP registered` appears, dial your test extension with `dial 1002`. Then call back from that extension, enter `answer`, and check speech both ways. The client reports G.722 when audio starts.

The TLS profile offers G.722 and PCMA as configured. PCMA is available with the default codec settings. To offer G.722 first with PCMA as a fallback, use `"audio_codecs": ["G722", "PCMA"]` in place of `audio_codec`. The profile advertises the local address of the TLS connection in SDP and sends SRTP to the negotiated UDP endpoints. Ensure the PBX and client have a reachable media path.

The `classic-sip` feature limits tracing to INFO and above. The SIP library's DEBUG and TRACE levels can include complete SIP messages with SDES keys. [Sipgate device configuration](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/konfigurationsanleitungen/konfiguration-von-endgeraeten)

## Windows and TAPI

Build the Windows x64 setup ZIP as described below, extract it, and open **Setup.cmd** in the Windows account that will use the phone. For a provider account, follow the bundled quick-start guide to find the SIP credentials for your VoIP device. For SIP/WSS on your own PBX, enter its `wss://` endpoint when setup prompts for a Sipgate SIP ID or a WSS URL. Then provide your SIP address, optional authentication user and optional registrar.

For manual setup, put `Setup-SipTapi.ps1`, `StreetblockSip.exe`, `sip-tapi.exe`, `tapi-probe.exe` and `StreetblockSipTapi.tsp` in the same folder and run the following command as the user who will use the client.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\Setup-SipTapi.ps1
```

Setup requests elevation to register or update the TAPI provider. The SIP profile is saved to `%LOCALAPPDATA%\Streetblock\SipTapi\config.local.json`. It stores the SIP password in Windows Credential Manager. An explicitly set `SIP_PASSWORD` takes precedence. [Windows Credential Manager API](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credwritew)

**Upgrading from an earlier release.** End all calls, close Cobra and other TAPI applications, then run **Setup.cmd** from the new package. The client and provider must both use the v3 named pipe. Setup checks the provider hash and preserves its registration when replacing the file in System32. It stops if the file is locked or the registration is ambiguous. Press Enter at both account and password prompts to keep the existing profile and credentials.

**Streetblock SIP** starts the client in the background. **Streetblock SIP beenden** stops it and unregisters the SIP account. `Setup.cmd` enables startup at Windows sign-in. For manual setup, pass `-Autostart` to enable it. Run setup again to change the SIP password. The log lives at `%LOCALAPPDATA%\Streetblock\SipTapi\sip-tapi.log`. After a temporary connection failure, the background client retries with a delay of up to one minute.

To test outbound TAPI with a Sipgate account, start the background client and run the following commands in PowerShell. `10005` is Sipgate's echo test number.

```powershell
$probe = "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe"
& $probe list
& $probe dial 10005
```

**Live tests.** The following commands place real calls and run automatically. Start with an idle line and replace `FIRST` and `SECOND` with test extensions you control.

| PowerShell | Expected outcome |
| --- | --- |
| `& $probe hold FIRST` | Hold, resume and drop the call. |
| `& $probe swap FIRST SECOND` | Hold the first call, dial the second, switch back and drop both. |
| `& $probe blind FIRST SECOND` | Transfer the first party directly to the second number. |
| `& $probe consult FIRST SECOND` | Dial the second party and complete the transfer as soon as they answer. |
| `& $probe conference FIRST SECOND` | Set up a conference with a consultation. After ten seconds, remove the second participant to hold and end both calls. |
| `& $probe merge FIRST SECOND` | Merge two established calls and drop the conference after ten seconds. |

Both conference tests query TAPI for membership. Listen for both other voices at each endpoint. In Cobra, also test that a participant placed on hold after the split cannot hear the private call.

These features still need live testing on Windows and in Cobra. Check which actions Cobra exposes. During a call, ring the same line from another extension, answer the waiting call and confirm that the held party cannot hear the active conversation.

### Build and install manually

Build the Rust client for `x86_64-pc-windows-msvc` and the TAPI provider with CMake, the Visual Studio Build Tools and the Windows SDK.

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc --features headset,classic-sip --bin sip-tapi
cmake -S windows -B build/tapi -A x64
cmake --build build/tapi --config Release
ctest --test-dir build/tapi -C Release --output-on-failure
```

CTest exercises the TSPI provider offline using an isolated test DLL and pipe. It places no calls and requires no provider registration.

Cobra requires Windows telephony services. The direct provider test ran under Wine 11.23, where provider registration (`lineAddProviderW`) was a stub.

To build the setup ZIP, place `windows/Setup.cmd`, `windows/Setup-SipTapi.ps1`, `windows/START-HIER.txt`, `windows/config.sipgate.example.json` and `target/x86_64-pc-windows-msvc/release/sip-tapi.exe` in one folder. Add `StreetblockSip.exe`, `StreetblockSipTapi.tsp` and `tapi-probe.exe` from `build/tapi/Release` and zip its contents.

For a **first installation** by hand, run these commands from the repository root in an elevated PowerShell. Save the provider ID for uninstallation. Use **Setup.cmd** for upgrades.

```powershell
Copy-Item build/tapi/Release/StreetblockSipTapi.tsp "$env:WINDIR\System32\StreetblockSipTapi.tsp"
.\build\tapi\Release\tapi-probe.exe install
.\build\tapi\Release\tapi-probe.exe list
```

Run the client in the Windows session that uses the headset. Prepare `config.local.json` for WSS or use the SIP/TLS example with `--sip-tls HOST`.

```powershell
$env:SIP_PASSWORD = [System.Net.NetworkCredential]::new('', (Read-Host 'SIP password' -AsSecureString)).Password
try {
    .\target\x86_64-pc-windows-msvc\release\sip-tapi.exe --config config.local.json
} finally {
    Remove-Item Env:SIP_PASSWORD
}
```

Use `.\build\tapi\Release\tapi-probe.exe watch` to inspect line events or `tapi-probe.exe dial <test-number>` to place a call. Select the **Streetblock SIP** line in Cobra or your TAPI application to test click-to-dial and incoming caller ID.

To uninstall, stop the client and the TAPI application and run `tapi-probe.exe uninstall <provider-id>` as an administrator. Then remove `StreetblockSipTapi.tsp` from `System32`.

The TAPI pilot uses one Windows installation and one trusted user. Its local named pipe grants access to the client user, `NetworkService` and `LocalSystem`. A shared multi-user or terminal server would need additional pipe server identity checks and per-session line assignment.

## Local tests

```bash
cargo test --locked --features headset,classic-sip
```

The loopbacks run a local SIP/WSS server and a local SIP/TLS registrar with temporary certificates and synthetic audio. They exercise G.722, PCMA, DTMF, call waiting, audio isolation, swapping, failed consultations and SIP transfer notifications. The conference test sends distinct tones over two encrypted dialogs, verifies what each participant hears, then splits, rejoins and disconnects one party. These tests run without a provider account or a headset.

## License

You can use the project code under either the [MIT License](LICENSE-MIT) or [Apache License 2.0](LICENSE-APACHE). The vendored DTLS code carries its own [license files](vendor/dtls/).
