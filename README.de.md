# SIP TAPI

[English](README.md)

Ein Rust-Softphone für SIP über WSS, TLS, TCP oder UDP. Unter Windows stellt ein TAPI-Service-Provider der angebundenen Anwendung eine Telefonleitung bereit. Das Gespräch läuft über Mikrofon und Lautsprecher des Rechners. Ubuntu unterstützt denselben SIP-Client mit Konsolensteuerung.

```text
Cobra oder andere TAPI-Anwendung
           │ Windows TAPI
           ▼
StreetblockSipTapi.tsp
           │ lokale Named Pipe
           ▼
sip-tapi ───── SIP ───── SIP-Server
    │          WebRTC, SRTP oder RTP
    └── Standardmikrofon und Standardlautsprecher
```

Wählen, Klingeln, Annehmen und Auflegen sind für eine Leitung mit einem aktiven Gespräch vorgesehen. Bei einem eingehenden Ruf liefert der Provider die Rufnummer an die TAPI-Anwendung, sofern der SIP-Server sie übermittelt. Die Anwendung entscheidet, ob sie dazu einen Kontakt öffnet. Der Client nimmt Gespräche manuell an und zeichnet keine Audiodaten auf. Die SIP- und Medienimplementierung stammt aus [Streetblock/sip-voice-rs](https://github.com/Streetblock/sip-voice-rs/tree/3fe748715922bdd242133772aac87aa71b501947).

## SIP-Konto konfigurieren

Für SIP über WSS kopiere [config.example.json](config.example.json) nach `config.local.json`. Trage unter `sip.wss_url` den WSS-Endpunkt und unter `sip.address` die SIP-Adresse deines Testkontos ein. Setze bei Bedarf einen abweichenden Authentifizierungsnamen in `sip.auth_user` oder einen eigenen Registrar als Host-URI in `sip.registrar`, etwa `sip:registrar.example.net`. Der Endpunkt muss SIP über WSS und WebRTC-Medien mit ICE und DTLS-SRTP unterstützen.

Mit `sip.ca_pem` kannst du eine zusätzliche Zertifizierungsstelle als PEM-Datei angeben. Relative Pfade beziehen sich auf die JSON-Datei. Mit `sip.system_tls: true` verwendet der Client den Zertifikatsspeicher des Systems. Wenn dein WSS-Endpunkt STUN oder TURN erfordert, trage die Server in `ice_servers` ein. Das SIP-Passwort kommt aus `SIP_PASSWORD` oder unter Windows aus der Anmeldeinformationsverwaltung. Für authentifiziertes TURN gibt es `SIP_TURN_PASSWORD`. Git ignoriert die lokale `config.local.json`.

`audio_codecs` legt die Reihenfolge der angebotenen Sprachcodecs fest. Standardmäßig bietet der Client Opus vor PCMU und PCMA an. Mit `"audio_codec": "PCMU"` kannst du wie bisher einen einzelnen Codec fest einstellen. Der Client zeigt den ausgehandelten Codec beim Verbindungsaufbau an.

Füge `G722` für einen Breitband-Fallback hinzu, etwa mit `"audio_codecs": ["OPUS", "G722", "PCMU", "PCMA"]`. Mit `"audio_codec": "G722"` kannst du G.722 gezielt testen.

Opus verwendet 16 kHz Mono-PCM bei 48 kHz RTP-Takt. G.722 verwendet 16 kHz Mono-PCM bei 8 kHz RTP-Takt. PCMU und PCMA verwenden jeweils 8 kHz für PCM und RTP. Der Client sendet in 20-ms-Paketen und kann Opus-Pakete bis zu 120 ms empfangen. Bei ausgehenden Anrufen verwendet er den ersten unterstützten Sprachcodec aus der SDP-Antwort. Die Gegenstelle muss dabei die angebotenen RTP-Payload-Typen für Sprache beibehalten.

## Unter Ubuntu

Vorausgesetzt sind aktuelles Rust sowie ein C-Compiler und die Entwicklungsbibliotheken für ALSA und OpenSSL.

```bash
sudo apt install build-essential pkg-config libasound2-dev libssl-dev
git clone https://github.com/Streetblock/sip-tapi-rs.git
cd sip-tapi-rs
```

Lege `config.local.json` wie oben beschrieben an und starte den WSS-Client.

```bash
read -rsp 'SIP-Passwort eingeben ' sip_password
printf '\n'
SIP_PASSWORD="$sip_password" cargo run --locked --features headset --bin sip-tapi -- --config config.local.json
unset sip_password
```

Die Konsole akzeptiert `dial NUMMER`, `answer`, `hangup` und `quit`. Rufnummern können aus drei bis zwanzig Ziffern mit einem optionalen führenden Plus bestehen. Das Headset muss vor dem Gespräch als Standardgerät für Ein- und Ausgabe ausgewählt sein.

Während eines verbundenen Gesprächs kannst du `0` bis `9`, `*` und `#` als DTMF senden. Gib zum Beispiel `#` oder `dtmf 123#` ein und drücke Enter. Die Gegenstelle muss `telephone-event` mit einem zum Sprachcodec passenden RTP-Takt aushandeln.

Für einen einzelnen Anruf bei einem WSS-Anbieter mit Gastzugang kann der Client direkt mit `--guest SIP_URI` gestartet werden. Beispiel für eine eigene lokale Testgegenstelle:

```bash
cargo run --locked --features headset --bin sip-tapi -- --config config.local.json --guest sip:echo@example.invalid
```

In diesem Modus verbindet sich der Client ohne SIP-Anmeldung mit der konfigurierten WSS-Gegenstelle und beendet sich nach dem Anruf.

### Klassisches SIP/TLS mit SRTP ausprobieren

Das Profil verwendet SIP/TLS zum Outbound-Proxy und SDES-SRTP für Audio. Es unterstützt G.722 und PCMA. Wenn du keine Codec-Präferenz angibst, ist PCMA der kompatible Standard. Für HD mit PCMA als Fallback setze `"audio_codecs": ["G722", "PCMA"]`.

Für einen G.722-Test mit deiner eigenen SIP-Telefonanlage kopiere [config.g722-tls.example.json](config.g722-tls.example.json).

```bash
cp config.g722-tls.example.json config.g722-tls.local.json
```

Ersetze in der Kopie `sip.address` durch die Adresse deines Testkontos. Trage bei Bedarf `sip.auth_user` und `sip.registrar` ein. Die Vorlage bietet mit `"audio_codec": "G722"` genau einen Sprachcodec an. Nutze eine zweite Nebenstelle an deiner Anlage, die ebenfalls G.722 unterstützt.

```bash
read -rsp 'SIP-Passwort eingeben ' sip_password
printf '\n'
SIP_PASSWORD="$sip_password" cargo run --locked --features headset,classic-sip \
  --bin sip-tapi -- --config config.g722-tls.local.json --sip-tls pbx.example.net
unset sip_password
```

Gib bei `--sip-tls` den TLS-Host deiner Anlage ein. Standardport ist `5061`. Mit `--sip-tls-port` kannst du ihn ändern. Sobald `SIP registered` erscheint, wähle mit `dial 1002` eine eigene Testnebenstelle. Ruf anschließend von dieser Nebenstelle zurück, nimm mit `answer` ab und prüfe Sprache in beide Richtungen. Der Client zeigt G.722 beim Gesprächsaufbau an.

Das Profil verwendet die lokale IP der TLS-Verbindung im SDP und sendet SRTP an ausgehandelte UDP-Endpunkte. Der Testaufbau braucht einen erreichbaren Medienpfad. [SIP-Konfiguration bei Sipgate](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/konfigurationsanleitungen/konfiguration-von-endgeraeten)

Im Sipgate-Pilot unter Windows hinter NAT funktionierte die ausgehende Cobra-Klickwahl. Beim Rückruf zeigte Cobra die Rufnummer an, übertrug A-law-Audio in beide Richtungen und gab die Leitung nach dem Auflegen wieder frei. Im Echotest `10005` begann die Wiedergabe des Testsatzes direkt nach der Raute.

Das Feature `classic-sip` begrenzt `tracing` auf WARN und ERROR. Bei INFO und darunter kann die SIP-Bibliothek ganze Nachrichten einschließlich sensibler Daten ausgeben.

### Anschluss und eingehende Anrufe prüfen

Wähle pro Start einen der drei Modi.

| Modus | Ablauf |
| --- | --- |
| `--check-tls` | Prüft TLS-Verbindung und Zertifikat. Der Client sendet keine SIP-Anfrage. |
| `--register-only` | Meldet die Nummer über das gewählte Profil an und entfernt sofort wieder den eigenen Kontakt. Beide Anfragen müssen mit 200 OK bestätigt werden. Audio wird dabei noch nicht geprüft. |
| `--receive-only` | Prüft die Standardausgabe und wartet auf die manuelle Annahme eines Anrufs. Mikrofon, ausgehende Wahl und CTI bleiben aus. |

Mit `--sip-tls DOMAIN --dns-srv` sucht der Client unter `_sips._tcp.DOMAIN` nach Servern, berücksichtigt Priorität und Gewicht und prüft das Zertifikat gegen die ursprüngliche Domain. Der Port kommt aus dem DNS-Eintrag. Lass daher `--sip-tls-port` weg. Bei einer Anmeldung über die eigene Leitung setzt `--line-auth` ausdrücklich ein leeres Passwort und ignoriert gespeicherte Zugangsdaten. Die beiden Optionen sind unabhängig voneinander nutzbar.

Das [Telekom-Beispiel](config.telekom.example.json) verwendet die [SIP-Einstellungen für reguläre Telekom-IP-Festnetzanschlüsse](https://www.telekom.de/hilfe/internet-telefonie/telefonie/voice-over-ip-sip-client). Nutze das LAN oder WLAN des zugehörigen Anschlusses. Für MagentaZuhause Regio oder SIP-Trunks gelten eigene Zugangsdaten. Unter Ubuntu im Projektordner einmal bauen und dann den gewünschten Schritt einzeln ausführen.

```bash
cargo build --locked --release --features headset,classic-sip --bin sip-tapi
bash examples/telekom.sh tls
bash examples/telekom.sh test
bash examples/telekom.sh empfang
```

Der direkte Aufruf für den Empfang lautet unter Linux wie folgt.

```bash
target/release/sip-tapi --config config.telekom.example.json --sip-tls tel.t-online.de --dns-srv --line-auth --receive-only
```

Bei `{e164}` in `sip.address` fragt die Konsole vor der Anmeldung nach der eigenen Rufnummer im internationalen Format mit `+`. Die Datei bleibt unverändert. Sobald `SIP registered` erscheint, vom Handy aus anrufen und mit `answer` und Enter abheben. `dtmf 1` sendet bei Bedarf eine einzelne Taste. Mit `hangup` auflegen und mit `quit` abmelden. Der Client zeichnet keine Audiodaten auf.

### Deutsche Glasfaser und andere Anbieter mit SIP über UDP oder TCP

**Bei diesen Profilen sind Signalisierung und Sprache unverschlüsselt.** Der Client prüft die Identität des Servers nicht. WSS und TLS bleiben verschlüsselt und wechseln bei Fehlern nie automatisch zu UDP oder TCP.

Das [DG-Beispiel](config.dg.example.json) verwendet `dg.voip.dg-w.de`. Prüfe, ob der Registrar zu deinem Vertrag passt. Bei einer direkten Anmeldung verwendest du die SIP-Daten, die auch der Router für diese Nummer nutzt. Wähle in [MeinDG](https://www.deutsche-glasfaser.de/sip-daten) unter „Meine Telefonie“ → „Meine Rufnummern“ die **portierte** Nummer. Eine zweite Anmeldung kann die Erreichbarkeit am Router beeinträchtigen. Für ein lokales IP-Telefon an einer Telefonanlage brauchst du eigene Nebenstellen-Daten und den lokalen Registrar.

Nach dem Build mit `headset,classic-sip` kannst du die [Starthilfe](examples/dg.sh) ausführen. `test` meldet den Client kurz an und entfernt seinen Kontakt. `empfang` wartet auf einen Anruf. Lass den zweiten Parameter weg für UDP oder setze ihn ausdrücklich auf `tcp`.

```bash
bash examples/dg.sh test
bash examples/dg.sh empfang
bash examples/dg.sh test tcp
```

Gib zuerst das SIP-Passwort verdeckt ein, dann die Festnetznummer mit Vorwahl und führender Null ohne Leerzeichen und zuletzt den SIP-Benutzernamen. Das Skript übergibt das Passwort in `SIP_PASSWORD` an den Client. Die Platzhalter `{national}` und `{sip_username}` werden nur im Speicher ersetzt. Teste den Empfang mit einem normalen Anruf vom Handy und prüfe nach `quit`, ob das Telefon am Router wieder klingelt. [DG-Handbuch für eigene Router](https://www.deutsche-glasfaser.de/fileadmin/content/pdf/downloads/anleitungen/handbuch_eigener_router.pdf#page=8) · [Auerswald, DG-Kontoeinstellungen](https://www.auerswald.de/de/support/faq/)

Für andere Anbieter wähle `--sip-udp HOST` oder `--sip-tcp HOST` zusammen mit `--allow-plaintext`. Der Standardport ist `5060`. Verwende optional `--sip-port PORT` oder `--dns-srv` für `_sip._udp` bzw. `_sip._tcp`. Der UDP-Client akzeptiert SIP nur vom gewählten Proxy. Für RTP/AVP mit G.722 oder PCMA müssen die ausgehandelten UDP-Endpunkte erreichbar sein. NAT oder ein abweichender Proxy für eingehende Rufe können den Empfang trotz erfolgreicher Anmeldung verhindern.

## Unter Windows

Baue das Windows-x64-ZIP nach der [Anleitung unten](#build-und-manuelle-einrichtung). Entpacke es vollständig und öffne **Setup.cmd** per Doppelklick im Windows-Konto, das später telefoniert. Die Schnellstartanleitung im Paket zeigt, wo du im Sipgate-Konto die SIP-ID und das SIP-Passwort des VoIP-Geräts findest.

Für die manuelle Einrichtung gehören `Setup-SipTapi.ps1`, `StreetblockSip.exe`, `sip-tapi.exe`, `tapi-probe.exe` und `StreetblockSipTapi.tsp` in denselben Ordner. Öffne dort als der Benutzer, der später telefoniert, eine normale PowerShell und starte den Einrichter.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\Setup-SipTapi.ps1
```

Der Einrichter fordert Admin-Rechte für die Registrierung des TAPI-Providers an. Die Sipgate-Daten fragt er im Benutzerkonto ab. Die Konfiguration liegt unter `%LOCALAPPDATA%\Streetblock\SipTapi\config.local.json`. Der Client speichert das SIP-Passwort als generischen Eintrag in der Windows-Anmeldeinformationsverwaltung und lädt es beim Start. Eine explizit gesetzte Umgebungsvariable `SIP_PASSWORD` hat Vorrang. [Windows-Anmeldeinformationen](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credwritew)

Für einen eigenen SIP/WSS-Anbieter gib bei der Ersteinrichtung dessen `wss://`-Adresse ein. Danach fragt das Setup nach der SIP-Adresse, dem optionalen Authentifizierungsnamen und dem optionalen Registrar. Der Endpunkt muss WebRTC-Medien mit ICE und DTLS-SRTP unterstützen.

**Streetblock SIP** startet den Client im Hintergrund. **Streetblock SIP beenden** meldet ihn bei Sipgate ab. `Setup.cmd` aktiviert den Start bei der Windows-Anmeldung. Bei manueller Einrichtung lässt er sich mit `-Autostart` aktivieren. Das SIP-Passwort änderst du durch erneutes Ausführen des Einrichters. Das Protokoll liegt unter `%LOCALAPPDATA%\Streetblock\SipTapi\sip-tapi.log`.

Nach einem vorübergehenden Verbindungsfehler meldet sich der Hintergrundclient automatisch erneut an. Die Pause zwischen Versuchen wächst bis auf eine Minute. **Streetblock SIP beenden** bricht auch einen ausstehenden Wiederanmeldeversuch ab.

Für einen ersten ausgehenden TAPI-Test mit Sipgate starte den Client und wähle aus einer zweiten PowerShell die Echo-Testnummer `10005`.

```powershell
& "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe" list
& "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe" dial 10005
```

### Build und manuelle Einrichtung

Baue den Client mit Rust für `x86_64-pc-windows-msvc` und den Provider mit CMake, Visual Studio Build Tools und Windows SDK. Client, Provider und Cobra laufen beim Pilotversuch in derselben Windows-Installation.

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc --features headset,classic-sip --bin sip-tapi
cmake -S windows -B build/tapi -A x64
cmake --build build/tapi --config Release
```

Für ein Einrichtungs-ZIP kopiere `windows/Setup.cmd`, `windows/Setup-SipTapi.ps1`, `windows/START-HIER.txt`, `windows/config.sipgate.example.json`, `target/x86_64-pc-windows-msvc/release/sip-tapi.exe` und `StreetblockSip.exe`, `StreetblockSipTapi.tsp` sowie `tapi-probe.exe` aus `build/tapi/Release` in einen gemeinsamen Ordner. ZIPpe anschließend dessen Inhalt.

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
    .\target\x86_64-pc-windows-msvc\release\sip-tapi.exe --config config.local.json
} finally {
    Remove-Item Env:SIP_PASSWORD
}
```

Mit `.\build\tapi\Release\tapi-probe.exe watch` kannst du in einem zweiten Fenster die Leitungsereignisse prüfen. `tapi-probe.exe dial <Testnummer>` startet einen Anruf über TAPI. Wähle anschließend in Cobras Telefonieeinstellungen die installierte Streetblock-SIP-Leitung aus und prüfe Klickwahl sowie die Zuordnung eines eingehenden Anrufs. Die Auswahl des Anbieters und die Kontaktanzeige müssen mit der eingesetzten Cobra-Version geprüft werden.

Zur Deinstallation den Client und die TAPI-Anwendung beenden und `tapi-probe.exe uninstall <Provider-ID>` als Administrator ausführen. Anschließend kann die Datei `StreetblockSipTapi.tsp` aus `System32` entfernt werden.

Der Pilot ist für einen Windows-Rechner mit einem vertrauenswürdigen Nutzer vorgesehen. Die Named Pipe ist rechnerlokal und gibt dem Nutzer des Clients sowie den lokalen Dienstkonten `NetworkService` und `LocalSystem` Zugriff. Der Provider verwendet einen festen Pipe-Namen. Für einen freigegebenen Mehrbenutzer- oder Terminalserver muss die Identität des Pipe-Servers zusätzlich geprüft und die Leitung pro Sitzung zugeordnet werden.

## Lokale Tests

```bash
cargo test --locked --features headset
```

Die Loopback-Tests verwenden einen lokalen SIP/WSS-Server und temporäre Zertifikate. Sie benötigen kein SIP-Konto. Die Tests für den Audiopfad arbeiten mit synthetischen Samples.

Mit `cargo test --locked --features classic-sip` laufen zusätzlich G.722- und PCMA-Anrufe über lokales SIP/TLS mit SRTP sowie ein TCP-zu-UDP-Anruf mit RTP und einem absichtlich verlorenen REGISTER-Paket.

## Lizenz

Für den Projektcode kannst du die [MIT-Lizenz](LICENSE-MIT) oder die [Apache License 2.0](LICENSE-APACHE) wählen. Für den eingebundenen DTLS-Code gelten die Lizenztexte im [Vendor-Verzeichnis](vendor/dtls/).
