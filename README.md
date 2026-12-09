# SIP TAPI

Ein Rust-Softphone für SIP über WebSocket Secure (WSS). Unter Windows stellt ein eigener TAPI-Service-Provider der angebundenen Anwendung eine Telefonleitung bereit. Das Gespräch läuft über Mikrofon und Lautsprecher des Rechners. Ubuntu unterstützt denselben SIP-Client mit Konsolensteuerung.

```text
Cobra oder andere TAPI-Anwendung
           │ Windows TAPI
           ▼
StreetblockSipTapi.tsp
           │ lokale Named Pipe
           ▼
sip-tapi ───── SIP/WSS ───── SIP-Server
    │          WebRTC / DTLS-SRTP
    └── Standardmikrofon und Standardlautsprecher
```

Wählen, Klingeln, Annehmen und Auflegen sind für eine Leitung mit einem aktiven Gespräch vorgesehen. Bei einem eingehenden Ruf liefert der Provider die Rufnummer an die TAPI-Anwendung, sofern der SIP-Server sie übermittelt. Die Anwendung entscheidet, ob sie dazu einen Kontakt öffnet. Der Client nimmt Gespräche manuell an und zeichnet keine Audiodaten auf. Die SIP- und Medienimplementierung stammt aus [Streetblock/sip-voice-rs](https://github.com/Streetblock/sip-voice-rs/tree/3fe748715922bdd242133772aac87aa71b501947).

## SIP-Konto konfigurieren

Kopiere `config.example.json` nach `config.local.json`. Trage den WSS-Endpunkt und die SIP-Adresse des für den Rechner vorgesehenen Kontos ein. Setze bei Bedarf den abweichenden Authentifizierungsnamen in `sip.auth_user`. Der Endpunkt muss SIP über WSS und WebRTC-Medien mit ICE und DTLS-SRTP unterstützen. Eine gewöhnliche SIP-Adresse mit UDP-Port genügt für diese Verbindung nicht.

Mit `sip.ca_pem` kann eine zusätzliche Zertifizierungsstelle hinterlegt werden. Mit `sip.system_tls: true` wird der Zertifikatsspeicher des Systems verwendet. Wenn euer Endpunkt STUN oder TURN erfordert, trage die Server in `ice_servers` ein. Die Zugangsdaten liest der Client aus den Umgebungsvariablen `SIP_PASSWORD` und bei authentifiziertem TURN aus `SIP_TURN_PASSWORD`.

`audio_codecs` legt die Reihenfolge der angebotenen Sprachcodecs fest. Standardmäßig bietet der Client Opus vor PCMU und PCMA an. Mit `"audio_codec": "PCMU"` kannst du wie bisher einen einzelnen Codec fest einstellen. Der Client zeigt den ausgehandelten Codec beim Verbindungsaufbau an.

Füge `G722` für einen Breitband-Fallback hinzu, etwa mit `"audio_codecs": ["OPUS", "G722", "PCMU", "PCMA"]`. Mit `"audio_codec": "G722"` kannst du G.722 gezielt testen.

Opus verwendet 16 kHz Mono-PCM bei 48 kHz RTP-Takt. G.722 verwendet 16 kHz Mono-PCM bei 8 kHz RTP-Takt. PCMU und PCMA verwenden jeweils 8 kHz für PCM und RTP. Der Client sendet in 20-ms-Paketen und kann Opus-Pakete bis zu 120 ms empfangen. Bei ausgehenden Anrufen verwendet er den ersten unterstützten Sprachcodec aus der SDP-Antwort. Die Gegenstelle muss dabei die angebotenen RTP-Payload-Typen für Sprache beibehalten.

## Unter Ubuntu

Vorausgesetzt sind aktuelles Rust sowie ein C-Compiler und die Entwicklungsbibliotheken für ALSA und OpenSSL.

```bash
sudo apt install build-essential pkg-config libasound2-dev libssl-dev
cp config.example.json config.local.json
read -rsp 'SIP-Passwort: ' SIP_PASSWORD
printf '\n'
export SIP_PASSWORD
cargo run --locked --features headset --bin sip-tapi -- --config config.local.json
unset SIP_PASSWORD
```

Die Konsole akzeptiert `dial NUMMER`, `answer`, `hangup` und `quit`. Rufnummern können aus drei bis zwanzig Ziffern mit einem optionalen führenden Plus bestehen. Das Headset muss vor dem Gespräch als Standardgerät für Ein- und Ausgabe ausgewählt sein.

Während eines verbundenen Gesprächs kannst du `0` bis `9`, `*` und `#` als DTMF senden. Gib zum Beispiel `#` oder `dtmf 123#` ein und drücke Enter. Die Gegenstelle muss `telephone-event` mit einem zum Sprachcodec passenden RTP-Takt aushandeln.

Für einen einzelnen Anruf bei einem WSS-Anbieter mit Gastzugang kann der Client direkt mit `--guest SIP_URI` gestartet werden. Beispiel für eine eigene lokale Testgegenstelle:

```bash
cargo run --locked --features headset --bin sip-tapi -- --config config.local.json --guest sip:echo@example.invalid
```

In diesem Modus verbindet sich der Client ohne SIP-Anmeldung mit der konfigurierten WSS-Gegenstelle und beendet sich nach dem Anruf.

### Klassisches SIP/TLS mit SRTP ausprobieren

Das optionale Profil verwendet SIP/TLS zum Outbound-Proxy und SDES-SRTP für Audio. Es bietet die konfigurierten Codecs G.722 und PCMA in der eingestellten Reihenfolge an. Standardmäßig ist PCMA aktiv. Für HD mit PCMA als Fallback setze `"audio_codecs": ["G722", "PCMA"]`. Mit `"audio_codec": "G722"` legst du G.722 als einzigen Sprachcodec fest. Der Client verwendet denselben SIP-Login, dieselbe Konsolensteuerung und dieselbe TAPI-Anbindung.

```bash
cargo run --locked --features headset,classic-sip --bin sip-tapi -- --config config.local.json --sip-tls sip.sipgate.de
```

Der TLS-Standardport ist `5061`. Ein anderer Port lässt sich mit `--sip-tls-port` setzen. Das Profil verwendet die lokale IP der TLS-Verbindung im SDP und sendet Medien an die ausgehandelten UDP-Endpunkte. SIP/WSS bleibt die Standardeinstellung. [SIP-Konfiguration bei Sipgate](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/konfigurationsanleitungen/konfiguration-von-endgeraeten)

Im Sipgate-Pilot unter Windows hinter NAT funktionierte die ausgehende Cobra-Klickwahl. Beim Rückruf zeigte Cobra die Rufnummer an, übertrug A-law-Audio in beide Richtungen und gab die Leitung nach dem Auflegen wieder frei. Im Echotest `10005` begann die Wiedergabe des Testsatzes direkt nach der Raute.

Das Feature begrenzt `tracing` auf INFO und höher. Die verwendete SIP-Bibliothek kann bei DEBUG und TRACE ganze SIP-Nachrichten einschließlich der SDES-Schlüssel ausgeben.

## Unter Windows

Für die Einrichtung auf einem Windows-x64-Rechner gehören `Setup-SipTapi.ps1`, `sip-tapi.exe`, `tapi-probe.exe` und `StreetblockSipTapi.tsp` in denselben Ordner. Öffne dort als der Benutzer, der später telefoniert, eine normale PowerShell und starte den Einrichter.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\Setup-SipTapi.ps1
```

Der Einrichter fordert Admin-Rechte für die Registrierung des TAPI-Providers an. Die Sipgate-Daten fragt er im Benutzerkonto ab. Die Konfiguration liegt unter `%LOCALAPPDATA%\Streetblock\SipTapi\config.local.json`. Der Client speichert das SIP-Passwort als generischen Eintrag in der Windows-Anmeldeinformationsverwaltung und lädt es beim Start. Eine explizit gesetzte Umgebungsvariable `SIP_PASSWORD` hat Vorrang. [Windows-Anmeldeinformationen](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credwritew)

Starte den Client über **Streetblock SIP** im Startmenü. Führe für den Start bei der Windows-Anmeldung den Einrichter mit `-Autostart` aus. Beende bei einem Update zuerst einen bereits laufenden `sip-tapi`-Client. Das SIP-Passwort änderst du durch erneutes Ausführen des Einrichters.

Für einen ersten ausgehenden TAPI-Test starte den Client und führe in einer zweiten PowerShell Folgendes aus.

```powershell
& "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe" list
& "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe" dial 10005
```

### Build und manuelle Einrichtung

Baue den Client mit Rust für `x86_64-pc-windows-msvc` und den Provider mit CMake, Visual Studio Build Tools und Windows SDK. Client, Provider und Cobra laufen beim Pilotversuch in derselben Windows-Installation.

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --features headset --bin sip-tapi
cmake -S windows -B build/tapi -A x64
cmake --build build/tapi --config Release
```

Für ein Einrichtungs-Paket kopiere `windows/Setup-SipTapi.ps1`, `target/x86_64-pc-windows-msvc/debug/sip-tapi.exe` und die beiden TAPI-Dateien aus `build/tapi/Release` in einen gemeinsamen Ordner.

Führe in einer administrativen PowerShell aus dem Repository die Installation aus. Notiere die vom Werkzeug ausgegebene Provider-ID für die Deinstallation.

```powershell
Copy-Item build/tapi/Release/StreetblockSipTapi.tsp "$env:WINDIR\System32\StreetblockSipTapi.tsp"
.\build\tapi\Release\tapi-probe.exe install
.\build\tapi\Release\tapi-probe.exe list
```

Starte den Client in der Windows-Sitzung, die auch das Headset nutzt. Trage zuvor die Daten in `config.local.json` ein.

```powershell
$env:SIP_PASSWORD = [System.Net.NetworkCredential]::new('', (Read-Host 'SIP-Passwort' -AsSecureString)).Password
try {
    .\target\x86_64-pc-windows-msvc\debug\sip-tapi.exe --config config.local.json
} finally {
    Remove-Item Env:SIP_PASSWORD
}
```

Mit `.\build\tapi\Release\tapi-probe.exe watch` kannst du in einem zweiten Fenster die Leitungsereignisse prüfen. `tapi-probe.exe dial <Testnummer>` startet einen Anruf über TAPI. Wähle anschließend in Cobras Telefonieeinstellungen die installierte Streetblock-SIP-Leitung aus und prüfe Klickwahl sowie die Zuordnung eines eingehenden Anrufs. Die Auswahl des Anbieters und die Kontaktanzeige müssen mit der eingesetzten Cobra-Version geprüft werden.

Zur Deinstallation den Client und die TAPI-Anwendung beenden und `tapi-probe.exe uninstall <Provider-ID>` als Administrator ausführen. Anschließend kann die Datei `StreetblockSipTapi.tsp` aus `System32` entfernt werden.

Der Pilot ist für einen Windows-Rechner mit einem vertrauenswürdigen Nutzer vorgesehen. Die Named Pipe ist rechnerlokal und gibt dem Nutzer des Clients sowie den lokalen Dienstkonten `NetworkService` und `LocalSystem` Zugriff. Der Provider verwendet einen festen Pipe-Namen. Für einen freigegebenen Mehrbenutzer- oder Terminalserver muss die Identität des Pipe-Servers zusätzlich geprüft und die Leitung pro Sitzung zugeordnet werden.

## Telefonmenü ohne Headset

Das Beispiel nimmt eingehende Anrufe an und spielt eine Begrüßung. `1` startet die zweite Ansage und unterbricht dabei eine laufende Ansage. `#` legt auch während der Wiedergabe auf. Ohne Menüauswahl endet der Anruf zehn Sekunden nach der letzten Ansage. Für die Ansagen erwartet das Beispiel Mono-WAV mit 16-Bit-PCM und 8 bis 48 kHz.

```bash
cargo run --locked --example ivr -- --config config.local.json --welcome-wav begruessung.wav --option-one-wav option-eins.wav
```

Das Beispiel liest das Passwort aus `SIP_PASSWORD`. Für SIP/TLS ergänze vor `--` das Feature `--features classic-sip` und nach `--` den Parameter `--sip-tls HOST`. Mit `--timeout-seconds` lässt sich die Wartezeit einstellen. Das Beispiel nimmt Anrufe für das konfigurierte Konto an, bis du es mit `Strg+C` beendest.

Mit `--allow-caller` kannst du die Annahme auf bestimmte Rufnummern beschränken. Wiederhole die Option, um mehrere Regeln zu kombinieren. Die Angabe erfolgt ohne Leerzeichen.

| Regel | Erlaubte Rufnummern |
| --- | --- |
| `+12025550142` | Genau diese Rufnummer |
| `+12025550100..+12025550109` | Der Bereich einschließlich beider Grenzen |
| `02161555010X` | Jede Nummer mit einer Ziffer anstelle von `X` |
| `02161*` | Jede Nummer mit `02161` und mindestens einer weiteren Ziffer |
| `+49*` | Rufnummern, die der Anbieter im internationalen Format mit deutscher Landesvorwahl meldet |

```bash
cargo run --locked --example ivr -- --config config.local.json --welcome-wav begruessung.wav --option-one-wav option-eins.wav --allow-caller +12025550142 --allow-caller '+49*'
```

Die Grenzen eines Bereichs müssen gleich viele Ziffern haben und dasselbe Nummernformat benutzen. `+` und `00` gelten bei internationalen Nummern als gleichwertig. Nationale Nummern gibst du so an, wie dein SIP-Anbieter sie liefert, einschließlich der führenden Null. Bei aktivem Filter lehnt das IVR Anrufe ohne passende Rufnummer mit SIP 603 ab. Der Filter wertet die vom Anbieter gemeldete Rufnummer aus. Für eine Authentifizierung braucht es einen eigenen Mechanismus.

## Lokale Tests

```bash
cargo test --locked --features headset
```

Die Loopback-Tests verwenden einen lokalen SIP/WSS-Server und temporäre Zertifikate. Sie benötigen kein SIP-Konto. Die Tests für den Audiopfad arbeiten mit synthetischen Samples.

Mit `cargo test --locked --features classic-sip` laufen zusätzlich G.722- und PCMA-Anrufe über lokales SIP/TLS und SRTP.
