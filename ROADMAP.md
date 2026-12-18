# Roadmap für sip-tapi-rs

Konsole und Windows-TAPI verwenden denselben Gesprächsdienst und Audiopfad. Als Nächstes sollen zwei Gespräche, Halten, Makeln, Vermitteln und Dreierkonferenzen mit der eingesetzten Cobra-Version und der Telefonanlage live geprüft werden.

## Stand und Testabdeckung

| Bereich | Vorhanden und geprüft |
| --- | --- |
| SIP und Medien | Zwei Gespräche pro registriertem Konto, Anklopfen, Halten und Makeln über SIP/WSS oder SIP/TLS. Vermitteln per REFER mit abschließendem NOTIFY, bei Rückfrage zusätzlich mit Replaces. Lokale Tests simulieren erfolgreiche und abgelehnte Vermittlungen. [SIP](src/sip.rs) · [Loopback-Tests](tests/loopback.rs) |
| Codecs | Opus, PCMU und PCMA. G.722 ist ein wählbarer HD-Fallback. Der Sipgate-Echotest an `10005` hat Opus ausgehandelt, und das Echo kam zurück. G.722 wurde bidirektional im lokalen Test geprüft. [Konfiguration](src/config.rs) · [Loopback-Tests](tests/loopback.rs) |
| DTMF | Senden über die Rust-Konsole mit ausgehandeltem `telephone-event`. Lokale Tests prüfen den 8-kHz- und den 48-kHz-RTP-Takt und die Rückkehr zur Sprache. [Medien](src/media.rs) · [Loopback-Tests](tests/loopback.rs) |
| TAPI | Der Provider ordnet zwei Gespräche einer Leitung zu. Der frühere Cobra-Pilot mit Sipgate bestätigte Klickwahl, Rufannahme und Audio in beide Richtungen für ein Gespräch. Die neuen Funktionen haben einen isolierten [TSPI-Test](windows/provider_test.c). Die Live-Abnahme unter Windows und in Cobra steht aus. [Provider](windows/provider.c) · [TAPI-Probe](windows/tapi_probe.c) |
| Audiozugriff | Die Bibliothek stellt getaktete PCM-Ein- und -Ausgänge bereit. Das optionale CPAL-Headset nutzt dieselbe Schnittstelle wie der Test ohne Audiogerät. Der Loopback prüft Audio in beide Richtungen, DTMF bei Stille und einen langsamen PCM-Abonnenten. [Medien](src/media.rs) · [CLI](src/bin/sip-tapi.rs) · [Loopback-Tests](tests/loopback.rs) |

## Prioritäten und Aufwand

Die Reihenfolge richtet sich nach dem Nutzen für Cobra und danach, wie viele Funktionen auf derselben Änderung aufbauen. Der Aufwand ist relativ. **Klein** erweitert eine vorhandene Schnittstelle. **Mittel** führt einen Adapter oder eine begrenzte Änderung im Kern ein. **Groß** ändert Gesprächssteuerung, Audiotakt oder die Zahl gleichzeitig aktiver Gespräche.

| Reihenfolge | Funktion | Nutzen und Entscheidung | Ort und Aufwand |
| --- | --- | --- | --- |
| Nächster Windows-Schritt | Cobra und TAPI im Live-Pilot | Update auf v3, Anklopfen, getrennte Gesprächsanzeige, Halten, Makeln, Vermitteln und beide Wege zur Konferenz prüfen. | Windows-Adapter · mittel |
| Umgesetzt | Gemeinsamer Gesprächsdienst und Wiederverbindung | CLI und TAPI teilen Zustände und Fehler. Der Windows-Starter meldet den Client nach vorübergehendem Ausfall wieder an. | Kern und Windows-Starter |
| Umgesetzt | Getaktete PCM-Ein- und -Ausgänge | Ermöglichen einen Betrieb ohne Audiogerät und bilden die Grundlage für Ansagen, Mithören, Mischung und zuverlässige Tastentöne. | Kern |
| Im Pilot mit einem Gespräch erprobt | Klassisches SIP für native Desktop-Clients | Hoch. SIP/TLS mit SRTP ist als Profil auswählbar. Nach breiterer Erprobung als Desktop-Standard bewerten. | SIP-Transport und Medienadapter · groß |
| 3 | DTMF empfangen und ein festes Telefonmenü | Hoch. Ein kleines IVR erprobt Steuerung, Ansagen und Tasteneingabe als zusammenhängenden Ablauf. | DTMF im Kern · IVR als Adapter · mittel |
| 4 | Mikrofon und Ansagen mischen | Hoch für Einspielungen während eines menschlichen Gesprächs. WAV ist die erste zweite Audioquelle. | Audio-Routing und Mixer · mittel |
| 4 | Mithören, Aufnahme und Transkription | Hoch. Unabhängige Verbraucher nutzen dieselben Audiokanäle. Zuerst lokale WAV-Ausgabe als Referenz, danach ein Transkriptionsadapter. | Audioabgriff im Kern · Ausgabe als Adapter · mittel |
| 5 | Sprachaktivität und Barge-in | Hoch für Sprachdialoge. Eingehende Sprache oder DTMF können eine laufende Ansage unterbrechen. | VAD als Adapter · Abbruch im Audiopfad · mittel |
| 5 | Programmatische Steuerung und MCP | Sinnvoll nach dem IVR. Werkzeug und KI bedienen dieselbe Gesprächs-API. Ein Sprachagent nutzt zusätzlich die Audioports. | Separater Prozess oder Crate · mittel |
| Nach Bedarf | Zusätzliche TAPI-Funktionen | TAPI-DTMF und die Wahl zwischen mehreren Konten anhand des Cobra-Piloten bewerten. | Windows-Adapter · je nach Funktion |
| Lokal getestet | Dreierkonferenz | Zwei SIP-Gespräche mit dem Headset verbinden, trennen und einzeln oder gemeinsam beenden. Die Live-Abnahme in Cobra steht aus. | [Audiomischer](src/media/conference.rs) und [Gesprächssteuerung](src/call_service/conference.rs) |
| Nach Bedarf | Impulswahl (IWV) für analoge Altgeräte | Bei Bedarf an einem Wählscheibentelefon umsetzen. Zuerst prüfen, ob der Analogadapter die Wahl bereits in einen SIP-Anruf übersetzt. | Separater Legacy-Adapter · Aufwand hardwareabhängig |
| Nach Bedarf | Lokale Audiobrücke | Für ein externes IVR oder Anlagen ohne REFER zwei getrennte Sitzungen lokal verbinden. | Kern und eigener Bridge-Adapter · groß |
| Nach Bedarf | RTP-Weiterleitung | Für die direkte Weitergabe zwischen Gesprächen bei kompatiblen Medien und messbarem Gewinn prüfen. | Medien · groß |
| Nach Bedarf | Weitere Codecs und Qualitätsverfahren | Opus, G.711 und G.722 decken die bisherigen Versuche ab. Weitere Codecs, Jitterpuffer, Paketverlustkorrektur und Echounterdrückung nach konkreten Messdaten oder Anforderungen priorisieren. | Codec- oder Medienmodul · klein bis groß |

## Gesprächssteuerung und Cobra-Pilot

Der [Gesprächsdienst](src/call_service.rs) verwaltet zwei Dialoge auf einer Registrierung. Beim Makeln muss das erste Gespräch gehalten sein, bevor das zweite Audio bekommt. Die [Konsole](src/bin/sip-tapi.rs) zeigt die IDs mit `calls`. `blind NUMMER [ID]` vermittelt direkt, `complete ORIGINAL_ID RÜCKFRAGE_ID` verbindet beide Gegenstellen nach einer Rückfrage. Der Client wartet auf die Bestätigung der Vermittlung. [TAPI-Protokoll](src/cti.rs)

**Lokale Dreierkonferenz.** `conference` verbindet die lokale Person mit zwei Gegenstellen. Beide SIP-Dialoge behalten ihren Codec, ihre Schlüssel und ihren RTP-Takt. Der Rechner mischt für jeden Empfänger die jeweils anderen Stimmen. `split ID` hält den ausgewählten Teilnehmer und führt das andere Gespräch einzeln fort. TAPI bildet die Konferenz als zusätzliches lokales Objekt ab. Die beiden Teilnehmer bleiben über ihre eigenen Gesprächs-IDs erreichbar.

**Abnahme.** CLI und TAPI verwenden dieselben Übergänge. Tests decken gleichzeitiges Auflegen und Verbindungsaufbau, Besetzt, Abbruch, Auflegen durch die Gegenstelle und WSS-Verlust ab. Nach einem Verbindungsverlust registriert sich der Client mit begrenztem Backoff erneut und kann einen neuen Anruf führen. Der beendete Anruf hat genau einen Abschlusszustand.

**Abnahme unter Windows.** Nach dem Build prüft `ctest --test-dir build/tapi -C Release --output-on-failure` den Provider offline. Anschließend Client und Provider gemeinsam über `Setup.cmd` aktualisieren und die vorhandene Registrierung sowie das Benutzerprofil prüfen. Mit freien Testnebenstellen die echten Anrufe über `tapi-probe.exe` mit `hold`, `swap`, `blind`, `consult`, `conference` und `merge` ausführen. In Cobra die verfügbaren Aktionen, Rufnummernzuordnung, Audiotrennung, Auflegen von beiden Seiten und Rückkehr nach abgelehnter Vermittlung prüfen. [Windows-Einrichtung](README.de.md#unter-windows)

## Audiopfad und Telefonmenü

Eine Audiositzung pro Anruf besitzt genau einen RTP-Sender. Sie sendet im ausgehandelten Takt und kann Stille liefern, wenn gerade keine Quelle Daten bereitstellt. Damit kann DTMF während einer Sprechpause gesendet werden. Die PCM-Schnittstelle führt Format, Richtung und fortlaufende Sampleposition. Die Audio-Abtastrate bleibt vom RTP-Zeitstempel getrennt. G.722 verwendet zum Beispiel 16-kHz-PCM bei einem 8-kHz-RTP-Takt. Die vorhandenen Abspielmethoden können die neue Schnittstelle aufrufen. [Heutiger Audiopfad](src/media.rs) · [G.722-RTP-Takt](https://www.rfc-editor.org/rfc/rfc3551.html#section-4.5.2)

Das Empfangsaudio wird nach dem Dekodieren verteilt. Die PCM-Mischung für den Sendeweg kann vor dem Kodieren separat abgegriffen werden. DTMF, das Sprache im Sendepfad ersetzt, erhält dabei ein eigenes Ereignis. Beide Richtungen bekommen eigene begrenzte Warteschlangen pro Verbraucher. Der Audiopfad läuft auch bei einem trägen Transkriptionsdienst weiter. Aufnahmeadapter markieren Lücken oder melden den Abbruch. Eine Ansagequelle erhält Rückmeldung, wenn ihr Puffer voll ist. [Heutige Headset-Anbindung](src/headset.rs)

**Abnahme.** Ein Anruf mit synthetischer oder Datei-Audioquelle läuft ohne Headset. Bei Stille kommen Tastentöne an. Die Tests prüfen Zeitstempel bei PCMU, PCMA, G.722 und Opus, unterschiedlich lange Empfangspakete und einen absichtlich langsamen Audioverbraucher.

Das erste IVR spielt eine WAV-Ansage ab, empfängt eine Ziffer und verzweigt anhand der Ziffer oder eines Zeitlimits. Dafür liefert der Kern empfangene RTP-Tastenereignisse als DTMF-Ereignisse an Anwendungen. Mehrfach gesendete Endpakete ergeben genau eine Eingabe. Zwei getrennte Betätigungen derselben Ziffer bleiben zwei Eingaben. [DTMF über RTP](https://www.rfc-editor.org/rfc/rfc4733.html#section-2.5.1.4)

## SIP-Transporte für Desktop und Browser

- **Native Desktop-Clients.** Klassisches SIP über TLS auf TCP-Port `5061` mit SRTP ist das bevorzugte Zielprofil für Sipgate. Sipgate verlangt bei SIP/TLS verschlüsselte Sprachdaten. SIP über UDP oder TCP auf `5060` ergänzen wir nach Bedarf für die Kompatibilität mit Telefonanlagen und Endgeräten. [Sipgate-TLS-Konfiguration](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/konfigurationsanleitungen/wie-konfiguriere-ich-die-signalverschluesselung-via-tls) · [Sipgate-Endgeräte](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/alles-fur-den-start-mit-sipgate/wie-konfiguriere-ich-mein-voip-telefon-mit-sipgate)
- **Browser und Netze mit gesperrten SIP-Ports.** SIP über WSS nutzt standardmäßig TCP-Port `443`. Port `80` ist der Standard für unverschlüsseltes `ws://`. WSS kann die Signalisierung ermöglichen, wenn ein Netz die SIP-Ports sperrt und WebSockets erlaubt. WebRTC handelt den getrennten SRTP-Audiopfad über ICE aus und nutzt dabei üblicherweise UDP. Für Netze, die auch UDP sperren, TURN über TCP oder TLS als eigenen Medienweg prüfen. Der aktuelle Client akzeptiert STUN und TURN über UDP. [WebSocket-Standard](https://www.rfc-editor.org/rfc/rfc6455.html#section-3) · [WebRTC-Transporte](https://www.rfc-editor.org/rfc/rfc8835.html#section-3.4) · [ICE-Konfiguration](src/media.rs)

Gesprächsdienst, PCM-Schnittstelle, DTMF und die TAPI-Anbindung bleiben für beide Profile gemeinsam. SIP-Transport und Medienanbindung erhalten getrennte Schnittstellen. Pro Konto wird ein erprobtes Profil ausgewählt. Für die Abnahme zuerst einen lokalen SIP/TLS-Loopback mit SRTP prüfen, danach eingehende und ausgehende Gespräche, Audio in beide Richtungen und DTMF mit dem Sipgate-Testkonto. Der bestehende WSS/WebRTC-Loopback prüft das zweite Profil weiter.

## Einspielungen Aufnahme und Sprachdialoge

- **Mischen.** Eine zweite Quelle liefert WAV oder später TTS in den Sendepfad. Das Headset-Mikrofon und die Ansage bleiben separat regelbar. Ein Test prüft beide Quellen am anderen Ende und schaltet die Ansage während des Gesprächs ab.
- **Aufnahme und Transkription.** Empfangene Sprache und gesendete Mischung werden als getrennte, zeitlich ausgerichtete Spuren bereitgestellt. WAV und Transkription sind Verbraucher derselben Schnittstelle. Bei Gesprächsabbruch schließen die Verbraucher ihre Sitzung. Speicherung, Aufnahmestart und Zugriff liegen bei der jeweiligen Anwendung.
- **Barge-in.** Eingehendes DTMF kann eine Ansage direkt abbrechen. Für Sprache liefert ein optionaler VAD ein Ereignis für den Beginn und das Ende von Sprache. Beim Abbruch werden auch bereits gepufferte Ansageframes verworfen. Ein Test mit Stille, Hintergrundgeräusch und Sprache prüft, wann die Ansage endet und ob das Mikrofon weiterläuft.
- **MCP und KI.** Der erste Adapter stellt Status, Wählen, Annehmen, Auflegen und DTMF bereit. Eine Anwendung entscheidet über zulässige Ziele und eingehende Anrufe. Ein Sprachagent verbindet die Gesprächssteuerung mit den Audioports für STT und TTS und verwendet denselben Ansageabbruch wie das IVR.

## Crates und optionale Abhängigkeiten

Die Schnittstellen entstehen zuerst im vorhandenen Paket und werden mit zwei Verbrauchern geprüft, dem bestehenden Softphone und dem kleinen IVR. Die öffentliche Oberfläche bleibt auf Gesprächsbefehle, Zustände, Ereignisse und Audioports begrenzt. Die bestehende Schnittstelle für RTP-Beobachtung kann weiter der Diagnose dienen. [Bibliotheksoberfläche](src/lib.rs)

| Bestandteil | Empfohlene Form |
| --- | --- |
| SIP-Dialoge, Zustände, Codecs, DTMF und PCM-Ports | Gemeinsame Kernbibliothek ohne aktiviertes `headset`-Feature und ohne Geräteinitialisierung. |
| SIP-Transport und Medienanbindung | Adapter für klassische SIP-Transporte mit RTP/SRTP und SIP/WSS mit WebRTC. Abhängigkeiten je Profil optional halten, sobald beide durch dieselbe Gesprächs- und Audio-API geprüft sind. |
| Headset und CLI | CPAL weiter als optionales `headset`-Feature. Die Argumentverwaltung gehört zur Anwendung. Die CLI kann in ein eigenes Workspace-Paket wandern, wenn der Bibliotheks-Build dadurch leichter wird. |
| Windows-TAPI | Optionaler Windows-Adapter für die Named Pipe und separater `.tsp`-Build. WinPipe gehört zur Abhängigkeit des TAPI-Adapters. Für den Pilotbetrieb Installieren, Aktualisieren und Entfernen prüfen. |
| IWV | Separates Adapter-Crate für einen Analoganschluss, der Wählimpulse zugänglich macht. Geplante Build-Option `--features legacy-iwv` für Anwendungen, die den Adapter einbinden. Das Feature ist standardmäßig aus. Der Adapter bündelt die Impulse je Ziffer und übergibt die vollständige Rufnummer an den Gesprächsdienst. Die Abnahme prüft ein Wählscheibentelefon am vorgesehenen Adapter bis zum lokalen SIP-Testserver. [Cargo-Features](https://doc.rust-lang.org/cargo/reference/features.html) |
| IVR, WAV und Audiomischer | Kleine Module für den Pilot. Ein eigenes Crate lohnt sich bei einer eigenständigen API, zusätzlichen Abhängigkeiten oder mehreren Verbrauchern. |
| STT, TTS, VAD und MCP | Separate Crates oder Programme. Anbieterabhängigkeiten bleiben bei den Adaptern. Ein Headless-Build zieht sie nur dann ein, wenn er den jeweiligen Adapter verwendet. |

**Abnahme.** Ein Minimal-Build prüft den Kern ohne CPAL und Anbieter-SDKs. Daneben laufen CLI mit Headset, Windows-x64-Build und der Cobra-Pilot. Vor öffentlicher Crate-Veröffentlichung muss ein unabhängiges Verbraucherprojekt die Bibliothek mit der benötigten DTLS-Korrektur bauen können. Heute liegt der Patch im Repository und Cargo erwartet solche Patches im Root-Manifest des Verbrauchers. Die lokale WinPipe-Abhängigkeit gehört ebenfalls zur Veröffentlichungsprüfung. [Projektmanifest](Cargo.toml) · [Cargo-Features](https://doc.rust-lang.org/cargo/reference/features.html#optional-dependencies) · [Cargo-Patches](https://doc.rust-lang.org/cargo/reference/overriding-dependencies.html#the-patch-section)

## Brücke und Messung im Betrieb

Für mehrere TAPI-Leitungen zuerst klären, wie Leitungen SIP-Konten, Rufnummern und Windows-Sitzungen zugeordnet werden. Dazu gehören die Leitungswahl in Cobra und die Zuordnung eingehender Anrufe. Auf einer Leitung ordnet der Provider jedem Gespräch bereits ein eigenes TAPI-Handle zu.

Eine Brücke braucht zwei unabhängig geführte SIP-Sitzungen mit eigenen Call-IDs, SRTP-Verbindungen und RTP-Takten. Eine erste PCM-Brücke koppelt beide Richtungen mit Formatwandlung, zum Beispiel zwischen 8 und 16 kHz. Die Tests prüfen beide Richtungen, eine ausfallende Verbindung und wohin ein DTMF-Ereignis gehört. Paketbasierte Weiterleitung ist eine weitere Ausbaustufe für kompatible Codecs und Paketformate. Sie muss RTP-Zeitstempel, Sequenznummern und RTCP je Verbindung korrekt behandeln. Für eine direkte FRITZ!Box- oder PBX-Anbindung ist die Unterstützung des jeweiligen SIP- und Medien-Transports eine eigene Voraussetzung. [RTP-Mixer und -Translatoren](https://www.rfc-editor.org/rfc/rfc3550.html#section-7)

Zu den frühen Betriebsdaten gehören Dauer von Registrierung und Verbindungsaufbau, Paketverlust und Jitter, Aussetzer am Audioausgang, verworfene Frames und Wiederverbindungszeit. Lasttests mit langsamer Transkription und langen Gesprächen zeigen, an welcher Stelle weitere Optimierung den größten Nutzen bringt.
