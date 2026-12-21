# SIP TAPI

[Deutsch](README.de.md)

A Rust softphone for SIP over WSS, TLS, TCP or UDP. On Windows, the included TAPI service provider exposes a phone line to applications such as Cobra. On Ubuntu, the same softphone runs from a terminal. Calls use the computer's default microphone and speakers.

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

The client handles one active call. You can dial, answer and hang up from the console or the TAPI application. For incoming calls, the provider passes along caller ID when the SIP server supplies it. The TAPI application decides how to match that number to a contact. The SIP and media code originated in [Streetblock/sip-voice-rs](https://github.com/Streetblock/sip-voice-rs/tree/3fe748715922bdd242133772aac87aa71b501947).

## Configure a SIP account

| Transport | Example configuration | Requirements |
| --- | --- | --- |
| SIP/WSS | [config.example.json](config.example.json) | A provider or PBX that supports WebRTC with ICE and DTLS-SRTP |
| SIP/TLS | [config.g722-tls.example.json](config.g722-tls.example.json) | A reachable TLS proxy and SDES-SRTP, with G.722 for the example below |
| SIP/TLS with DNS discovery | [config.telekom.example.json](config.telekom.example.json) | A provider that publishes TLS SRV records. This example uses a German Telekom fixed line with line authentication. |
| SIP/UDP or SIP/TCP | [config.dg.example.json](config.dg.example.json) | Explicitly enabled unencrypted SIP and RTP for a compatible provider or PBX |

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

Select your headset as the default input and output device before calling. The console accepts `dial NUMBER`, `answer`, `hangup` and `quit`. Dial strings use three to twenty digits with an optional leading `+`. Once connected, type `dtmf 123#` or a bare `#` and press Enter to send DTMF. Supported digits are `0`–`9`, `*` and `#`. The peer must negotiate RTP `telephone-event` at a clock rate supported by the selected voice codec.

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

The `classic-sip` feature limits tracing to WARN and ERROR. At INFO and below, the SIP library can include complete messages and sensitive data in logs. [Sipgate device configuration](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/konfigurationsanleitungen/konfiguration-von-endgeraeten)

### Check a SIP account and receive calls

The CLI supports three separate checks. Pick one mode per run.

| Mode | What happens |
| --- | --- |
| `--check-tls` | Connects to the TLS server and verifies its certificate. No SIP request is sent. |
| `--register-only` | Registers using the selected transport and immediately unregisters this client's contact. Both requests must return 200 OK. This does not test audio. |
| `--receive-only` | Checks the default audio output and waits for you to answer incoming calls. Microphone capture, dialing and CTI are disabled. |

With `--sip-tls DOMAIN --dns-srv`, the client looks up `_sips._tcp.DOMAIN`, tries targets by priority and weight, and verifies the certificate against the original domain. Omit `--sip-tls-port` in this mode. If the provider authenticates your internet line, `--line-auth` explicitly uses an empty password and ignores saved credentials. These options work independently.

For example, on a regular German [Telekom IP fixed line](https://www.telekom.de/hilfe/internet-telefonie/telefonie/voice-over-ip-sip-client), connect via that line's LAN or Wi-Fi. Build once, then choose a command. The sample script takes `tls`, `test` or `empfang` (receive calls).

```bash
cargo build --locked --release --features headset,classic-sip --bin sip-tapi
bash examples/telekom.sh tls
bash examples/telekom.sh test
bash examples/telekom.sh empfang
```

You can also start the receiver directly from the project directory.

```bash
target/release/sip-tapi --config config.telekom.example.json --sip-tls tel.t-online.de --dns-srv --line-auth --receive-only
```

With `{e164}` in `sip.address`, the CLI prompts for your international number before registration and leaves the file unchanged. After `SIP registered`, call the number from a second phone. Type `answer` and press Enter. To send a single key when prompted, use `dtmf 1`. Type `hangup` to end the call and `quit` to unregister. The client does not record audio.

### Deutsche Glasfaser and other providers using SIP/UDP or SIP/TCP

**Signaling and voice are unencrypted in these profiles.** The client cannot verify the proxy identity. WSS and TLS never fall back to plaintext.

The [Deutsche Glasfaser example](config.dg.example.json) uses `dg.voip.dg-w.de`. Check the registrar for your contract. For direct registration, use the SIP credentials the router uses for that number. Select the ported number under “Meine Telefonie” → “Meine Rufnummern” in [MeinDG](https://www.deutsche-glasfaser.de/sip-daten). Registering a second device can disrupt calls to the router. A local extension on a PBX uses its own credentials and local registrar.

After building with `headset,classic-sip`, use the [launcher](examples/dg.sh) to register and remove this client's contact (`test`) or wait for an incoming call (`empfang`). The launcher defaults to UDP. Pass `tcp` as the second argument to select TCP.

```bash
bash examples/dg.sh test
bash examples/dg.sh empfang
bash examples/dg.sh test tcp
```

Enter your SIP password at the hidden prompt, your national phone number including area code and leading zero without spaces, then your SIP username. The launcher passes the password in `SIP_PASSWORD`. The client replaces `{national}` and `{sip_username}` in memory. Call from another phone to test reception. After `quit`, check that your router still receives calls. [DG router manual](https://www.deutsche-glasfaser.de/fileadmin/content/pdf/downloads/anleitungen/handbuch_eigener_router.pdf#page=8) · [Auerswald account settings](https://www.auerswald.de/de/support/faq/)

For a different provider, combine `--sip-udp HOST` or `--sip-tcp HOST` with `--allow-plaintext`. The default port is `5060`. Choose `--sip-port PORT` to override it or `--dns-srv` to discover `_sip._udp` or `_sip._tcp` records. The UDP client accepts SIP only from its selected proxy. RTP/AVP with G.722 or PCMA requires reachable UDP media endpoints. NAT or a separate inbound proxy can prevent reception even after a successful registration.

## Windows and TAPI

Build the Windows x64 setup ZIP as described below, extract it, and open **Setup.cmd** in the Windows account that will use the phone. For a provider account, follow the bundled quick-start guide to find the SIP credentials for your VoIP device. For SIP/WSS on your own PBX, enter its `wss://` endpoint when setup prompts for a Sipgate SIP ID or a WSS URL. Then provide your SIP address, optional authentication user and optional registrar.

For manual setup, put `Setup-SipTapi.ps1`, `StreetblockSip.exe`, `sip-tapi.exe`, `tapi-probe.exe` and `StreetblockSipTapi.tsp` in the same folder and run the following command as the user who will use the client.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\Setup-SipTapi.ps1
```

Setup requests elevation to register the TAPI provider. The SIP profile is saved to `%LOCALAPPDATA%\Streetblock\SipTapi\config.local.json`. It stores the SIP password in Windows Credential Manager. An explicitly set `SIP_PASSWORD` takes precedence. [Windows Credential Manager API](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credwritew)

**Streetblock SIP** starts the client in the background. **Streetblock SIP beenden** stops it and unregisters the SIP account. `Setup.cmd` enables startup at Windows sign-in. For manual setup, pass `-Autostart` to enable it. Run setup again to change the SIP password. The log lives at `%LOCALAPPDATA%\Streetblock\SipTapi\sip-tapi.log`. After a temporary connection failure, the background client retries with a delay of up to one minute.

To test outbound TAPI with a Sipgate account, start the background client and run the following commands in PowerShell. `10005` is Sipgate's echo test number.

```powershell
& "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe" list
& "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe" dial 10005
```

### Build and install manually

Build the Rust client for `x86_64-pc-windows-msvc` and the TAPI provider with CMake, the Visual Studio Build Tools and the Windows SDK.

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc --features headset,classic-sip --bin sip-tapi
cmake -S windows -B build/tapi -A x64
cmake --build build/tapi --config Release
```

To build the setup ZIP, place `windows/Setup.cmd`, `windows/Setup-SipTapi.ps1`, `windows/START-HIER.txt`, `windows/config.sipgate.example.json` and `target/x86_64-pc-windows-msvc/release/sip-tapi.exe` in one folder. Add `StreetblockSip.exe`, `StreetblockSipTapi.tsp` and `tapi-probe.exe` from `build/tapi/Release` and zip its contents.

To register the provider by hand, run these commands from the repository root in an elevated PowerShell. Save the provider ID for uninstallation.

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

The loopbacks run a local SIP/WSS server and a local SIP/TLS registrar with temporary certificates and synthetic audio. They exercise G.722, PCMA and DTMF. A separate TCP-to-UDP call tests Digest registration, retransmission after packet loss, plain RTP and deregistration. They can run without a provider account or a headset.

## License

You can use the project code under either the [MIT License](LICENSE-MIT) or [Apache License 2.0](LICENSE-APACHE). The vendored DTLS code carries its own [license files](vendor/dtls/).
