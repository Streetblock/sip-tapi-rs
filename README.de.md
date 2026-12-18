# SIP TAPI

[English](README.md)

Ein Rust-Softphone für SIP über WebSocket Secure (WSS) oder SIP/TLS. Unter Windows stellt ein TAPI-Service-Provider der angebundenen Anwendung eine Telefonleitung bereit. Das Gespräch läuft über Mikrofon und Lautsprecher des Rechners. Ubuntu unterstützt denselben SIP-Client mit Konsolensteuerung.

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

Konsole und Windows-TAPI verwalten zwei Gespräche auf einer Leitung. Sie unterstützen Anklopfen, Halten, Makeln und Vermitteln mit oder ohne Rückfrage. Eine lokale Dreierkonferenz verbindet dich über ein einziges Headset mit beiden Gegenstellen. Die TAPI-Anwendung erhält die Rufnummer zur Kontaktzuordnung, sofern der SIP-Server sie übermittelt. Der Client nimmt Gespräche manuell an und zeichnet keine Audiodaten auf. Die SIP- und Medienimplementierung stammt aus [Streetblock/sip-voice-rs](https://github.com/Streetblock/sip-voice-rs/tree/3fe748715922bdd242133772aac87aa71b501947).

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

### Zwei Gespräche in der Konsole

Wähle das Headset vor dem ersten Gespräch als Standardgerät für Ein- und Ausgabe aus. Wähle mit `dial NUMMER` eine Rufnummer mit drei bis zwanzig Ziffern und optionalem führendem Plus. Mit `quit` beendest du alle Gespräche und meldest den Client ab.

| Befehl | Wirkung |
| --- | --- |
| `calls` | Gesprächs-ID, Zustand und Rufnummer für beide Gespräche anzeigen. |
| `answer [ID]` | Einen klingelnden Anruf annehmen. Bei einem zweiten Anruf hält der Client zuerst das laufende Gespräch. |
| `hold [ID]` | Das verbundene Gespräch halten. Mikrofon, Wiedergabe und Tastentöne für dieses Gespräch pausieren. |
| `resume [ID]` | Ein gehaltenes Gespräch zurückholen, wenn das Headset frei ist. |
| `swap [ID]` | Zum gehaltenen Gespräch wechseln. Die ID bezeichnet das Ziel. |
| `conference [ID1 ID2]` | Das aktive und das gehaltene Gespräch mit dir zu einer Dreierkonferenz verbinden. |
| `split ID` | Die Konferenz auflösen und die genannte Person halten. Du sprichst mit der anderen Person weiter. |
| `hangup all` | Beide Gespräche einer laufenden Konferenz beenden. |
| `blind NUMMER [ID]` | Direkt an eine Rufnummer der registrierten SIP-Domäne vermitteln. Ohne ID gilt das verbundene Gespräch. |
| `complete ORIGINAL_ID RÜCKFRAGE_ID` | Beide Gesprächspartner nach Rückfrage miteinander verbinden. Ein Gespräch muss verbunden und das andere gehalten sein. |
| `hangup [ID]` | Das ausgewählte Gespräch beenden oder einen klingelnden Anruf ablehnen. Ohne ID hat das aktive Gespräch Vorrang. |

Die eckigen Klammern kennzeichnen optionale IDs. Ist die Auswahl mehrdeutig, gib die ID aus `calls` an. Ein zweiter Anruf erscheint als `Offering` mit einem Signal im Terminal. Ein dritter Anruf erhält SIP 486. Ein wartender Anrufer hört das laufende Gespräch nicht.

**Rückfrage ausprobieren.** Rufe eine Testnebenstelle an. Sobald `Connected` erscheint, wähle mit `dial` eine zweite Nebenstelle. Das erste Gespräch wechselt zu `Held`. Wechsle nach der Annahme mit `swap` zwischen beiden. Nach `hangup` bleibt das andere Gespräch gehalten, bis du `resume` eingibst. Scheitert der Aufbau der Rückfrage, versucht der Client das automatisch gehaltene Gespräch wiederherzustellen. Ein zuvor manuell gehaltenes Gespräch bleibt gehalten.

**Dreierkonferenz starten.** Wähle wie bei der Rückfrage zwei Gesprächspartner. Zeigt `calls` einmal `Connected` und einmal `Held`, gib `conference` ein. Sobald beide als `Conferenced` erscheinen, hört jeder die beiden anderen. Mit `split 7` hältst du die Person mit der ID 7. Mit `hangup 7` beendest du nur dieses Gespräch. Legt eine Person auf, läuft das andere Gespräch als Einzelgespräch weiter. Zum Senden von DTMF zuerst die Konferenz auflösen.

Der Rechner mischt die Audiosignale lokal. Er bleibt während der Konferenz eingeschaltet und mit beiden Gegenstellen verbunden. Das SIP-Konto muss zwei Gespräche und Halten/Fortsetzen per Re-INVITE unterstützen. Ein Konferenzraum beim Anbieter und SIP REFER sind dafür entbehrlich.

**Nach Rückfrage vermitteln.** Sobald die zweite Person abhebt, prüfe die IDs mit `calls`. Hat das ursprüngliche Gespräch die ID 7 und die Rückfrage die ID 9, gib `complete 7 9` ein. Warte auf `Transfer confirmed`. Scheitert die Vermittlung, zeigt `calls`, welche Gespräche du zurückholen kannst.

Zum Makeln muss die Anlage bei beiden SIP-Profilen zwei parallele Gespräche zulassen und Halten per SIP-Re-INVITE unterstützen. Der Client handelt die Medienrichtung neu aus (`inactive` zum Halten, `sendrecv` zum Fortsetzen). Transport, Schlüssel und Codec müssen erhalten bleiben. Vermitteln erfordert SIP REFER und eine abschließende Erfolgsmeldung per NOTIFY. Für die Vermittlung mit Rückfrage muss die Anlage zusätzlich Replaces unterstützen.

Während eines verbundenen Gesprächs kannst du `0` bis `9`, `*` und `#` als DTMF senden. Gib zum Beispiel `#` oder `dtmf 123#` ein und drücke Enter. Die Gegenstelle muss `telephone-event` mit einem zum Sprachcodec passenden RTP-Takt aushandeln.

### Gastanruf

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

Das Feature begrenzt `tracing` auf INFO und höher. Die verwendete SIP-Bibliothek kann bei DEBUG und TRACE ganze SIP-Nachrichten einschließlich der SDES-Schlüssel ausgeben.

## Unter Windows

Baue das Windows-x64-ZIP nach der [Anleitung unten](#build-und-manuelle-einrichtung). Entpacke es vollständig und öffne **Setup.cmd** per Doppelklick im Windows-Konto, das später telefoniert. Die Schnellstartanleitung im Paket zeigt, wo du im Sipgate-Konto die SIP-ID und das SIP-Passwort des VoIP-Geräts findest.

Für die manuelle Einrichtung gehören `Setup-SipTapi.ps1`, `StreetblockSip.exe`, `sip-tapi.exe`, `tapi-probe.exe` und `StreetblockSipTapi.tsp` in denselben Ordner. Öffne dort als der Benutzer, der später telefoniert, eine normale PowerShell und starte den Einrichter.

```powershell
powershell.exe -NoProfile -ExecutionPolicy Bypass -File .\Setup-SipTapi.ps1
```

Der Einrichter fordert Admin-Rechte für die Registrierung oder Aktualisierung des TAPI-Providers an. Die Sipgate-Daten fragt er im Benutzerkonto ab. Die Konfiguration liegt unter `%LOCALAPPDATA%\Streetblock\SipTapi\config.local.json`. Der Client speichert das SIP-Passwort als generischen Eintrag in der Windows-Anmeldeinformationsverwaltung und lädt es beim Start. Eine explizit gesetzte Umgebungsvariable `SIP_PASSWORD` hat Vorrang. [Windows-Anmeldeinformationen](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-credwritew)

**Eine ältere Version aktualisieren.** Beende alle Gespräche, schließe Cobra und andere TAPI-Anwendungen und starte **Setup.cmd** aus dem neuen Paket. Client und Provider brauchen beide die Named Pipe v3. Das Setup vergleicht die Prüfsummen und behält beim Austausch der Datei in System32 die Registrierung bei. Bei einer Dateisperre oder mehrdeutiger Registrierung bricht es ab. Drücke bei den Fragen zu Konto und Passwort jeweils Enter, um Profil und Zugangsdaten zu behalten.

Für einen eigenen SIP/WSS-Anbieter gib bei der Ersteinrichtung dessen `wss://`-Adresse ein. Danach fragt das Setup nach der SIP-Adresse, dem optionalen Authentifizierungsnamen und dem optionalen Registrar. Der Endpunkt muss WebRTC-Medien mit ICE und DTLS-SRTP unterstützen.

**Streetblock SIP** startet den Client im Hintergrund. **Streetblock SIP beenden** meldet ihn bei Sipgate ab. `Setup.cmd` aktiviert den Start bei der Windows-Anmeldung. Bei manueller Einrichtung lässt er sich mit `-Autostart` aktivieren. Das SIP-Passwort änderst du durch erneutes Ausführen des Einrichters. Das Protokoll liegt unter `%LOCALAPPDATA%\Streetblock\SipTapi\sip-tapi.log`.

Nach einem vorübergehenden Verbindungsfehler meldet sich der Hintergrundclient automatisch erneut an. Die Pause zwischen Versuchen wächst bis auf eine Minute. **Streetblock SIP beenden** bricht auch einen ausstehenden Wiederanmeldeversuch ab.

Für einen ersten ausgehenden TAPI-Test mit Sipgate starte den Client und wähle aus einer zweiten PowerShell die Echo-Testnummer `10005`.

```powershell
$probe = "$env:LOCALAPPDATA\Streetblock\SipTapi\tapi-probe.exe"
& $probe list
& $probe dial 10005
```

**Live-Tests.** Die folgenden Befehle starten echte Anrufe und laufen automatisch ab. Beginne mit einer freien Leitung und ersetze `ERSTE` und `ZWEITE` durch eigene Testnebenstellen.

| PowerShell | Erwarteter Ablauf |
| --- | --- |
| `& $probe hold ERSTE` | Gespräch halten, zurückholen und auflegen. |
| `& $probe swap ERSTE ZWEITE` | Erstes Gespräch halten, zweites aufbauen, zurückwechseln und beide beenden. |
| `& $probe blind ERSTE ZWEITE` | Erstes Gespräch direkt zur zweiten Nummer vermitteln. |
| `& $probe consult ERSTE ZWEITE` | Rückfrage aufbauen und sofort nach der Annahme vermitteln. |
| `& $probe conference ERSTE ZWEITE` | Die Konferenz mit einer Rückfrage aufbauen, nach zehn Sekunden die zweite Person halten und beide Gespräche beenden. |
| `& $probe merge ERSTE ZWEITE` | Zwei aufgebaute Gespräche zusammenführen und die gesamte Konferenz nach zehn Sekunden beenden. |

Beide Konferenztests prüfen die Teilnehmerliste von Windows. Testet zu dritt, ob jeder die beiden anderen hört. Für den Test der Audiotrennung löst die Konferenz in Cobra auf und prüft, ob die gehaltene Person das Einzelgespräch nicht mehr hört.

Der Live-Test dieser Funktionen unter Windows und in Cobra steht noch aus. Prüfe, welche Aktionen Cobra anbietet. Rufe während eines Gesprächs von einer zweiten Nebenstelle aus an und teste, ob der Anruf anklopft und die gehaltene Person das aktive Gespräch nicht hört.

### Build und manuelle Einrichtung

Baue den Client mit Rust für `x86_64-pc-windows-msvc` und den Provider mit CMake, Visual Studio Build Tools und Windows SDK. Client, Provider und Cobra laufen beim Pilotversuch in derselben Windows-Installation.

```powershell
cargo build --release --locked --target x86_64-pc-windows-msvc --features headset,classic-sip --bin sip-tapi
cmake -S windows -B build/tapi -A x64
cmake --build build/tapi --config Release
ctest --test-dir build/tapi -C Release --output-on-failure
```

CTest prüft die TSPI-Schnittstelle mit einer separaten Test-DLL und einer isolierten Pipe. Der Test läuft offline ohne Provider-Registrierung und ohne echte Anrufe.

Für Cobra wird die Windows-Telefonie benötigt. Unter Wine 11.23 lief der direkte Provider-Test, aber die TAPI-Funktion zur Registrierung (`lineAddProviderW`) war dort nur ein Platzhalter.

Für ein Einrichtungs-ZIP kopiere `windows/Setup.cmd`, `windows/Setup-SipTapi.ps1`, `windows/START-HIER.txt`, `windows/config.sipgate.example.json`, `target/x86_64-pc-windows-msvc/release/sip-tapi.exe` und `StreetblockSip.exe`, `StreetblockSipTapi.tsp` sowie `tapi-probe.exe` aus `build/tapi/Release` in einen gemeinsamen Ordner. ZIPpe anschließend dessen Inhalt.

Für die **manuelle Erstinstallation** führe die Befehle in einer administrativen PowerShell aus dem Repository aus. Notiere die Provider-ID für die Deinstallation. Nutze für Updates **Setup.cmd**.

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

Mit `cargo test --locked --features headset,classic-sip` laufen zusätzlich G.722- und PCMA-Anrufe über lokales SIP/TLS und SRTP. Die Tests prüfen unter anderem Anklopfen, getrennte Audiowege, Makeln, abgelehnte Rückfragen und SIP-Rückmeldungen beim Vermitteln. Der Konferenztest sendet unterschiedliche Töne über zwei verschlüsselte Verbindungen und prüft für jeden Teilnehmer, welche Töne ankommen. Er deckt auch das Trennen, erneute Verbinden und das Auflegen eines Teilnehmers ab.

## Lizenz

Für den Projektcode kannst du die [MIT-Lizenz](LICENSE-MIT) oder die [Apache License 2.0](LICENSE-APACHE) wählen. Für den eingebundenen DTLS-Code gelten die Lizenztexte im [Vendor-Verzeichnis](vendor/dtls/).
