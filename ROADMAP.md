# Roadmap für sip-tapi-rs

Die erste Ausbaustufe ist ein geräteunabhängiger Telefonie-Kern, den CLI, Windows-TAPI und später ein IVR verwenden können. Zwei Änderungen haben Vorrang, weil mehrere Vorhaben darauf aufbauen. Der Kern übernimmt den Gesprächsablauf und erhält einen getakteten Audiopfad mit Ein- und Ausgängen. Der Cobra-Pilot läuft parallel auf dem aktuellen Stand und zeigt, welche TAPI-Funktionen im Alltag gebraucht werden.

## Stand und Testabdeckung

| Bereich | Vorhanden und geprüft |
| --- | --- |
| SIP und Medien | Registrierung über SIP/WSS, Gastanrufe, ein aktiver Anruf, manuelles Annehmen und Auflegen. WebRTC baut ICE und DTLS-SRTP auf. Das optionale SIP/TLS-Profil mit SDES-SRTP wurde im Sipgate-Pilot mit Cobra unter Windows geprüft. Lokale Tests decken WSS, TLS und einen TCP-zu-UDP-Anruf mit RTP ab. [SIP](src/sip.rs) · [Loopback-Tests](tests/loopback.rs) |
| Codecs | Opus, PCMU und PCMA. G.722 ist ein wählbarer HD-Fallback. Der Sipgate-Echotest an `10005` hat Opus ausgehandelt, und das Echo kam zurück. G.722 wurde bidirektional im lokalen Test geprüft. [Konfiguration](src/config.rs) · [Loopback-Tests](tests/loopback.rs) |
| DTMF | Senden über die Rust-Konsole mit ausgehandeltem `telephone-event`. Lokale Tests prüfen den 8-kHz- und den 48-kHz-RTP-Takt und die Rückkehr zur Sprache. [Medien](src/media.rs) · [Loopback-Tests](tests/loopback.rs) |
| TAPI | Der Windows-Provider stellt `Streetblock SIP` bereit. Klickwahl und die Annahme mit Audio in beide Richtungen wurden mit Cobra und Sipgate im Pilot erprobt. Die Live-Abnahme des neuen Audiopfads steht aus. [Provider](windows/provider.c) · [TAPI-Probe](windows/tapi_probe.c) |
| Audiozugriff | Die Bibliothek stellt getaktete PCM-Ein- und -Ausgänge bereit. Das optionale CPAL-Headset nutzt dieselbe Schnittstelle wie der Test ohne Audiogerät. Der Loopback prüft Audio in beide Richtungen, DTMF bei Stille und einen langsamen PCM-Abonnenten. [Medien](src/media.rs) · [CLI](src/bin/sip-tapi.rs) · [Loopback-Tests](tests/loopback.rs) |

## Prioritäten und Aufwand

Die Reihenfolge richtet sich nach dem Nutzen für Cobra und danach, wie viele Funktionen auf derselben Änderung aufbauen. Der Aufwand ist relativ. **Klein** erweitert eine vorhandene Schnittstelle. **Mittel** führt einen Adapter oder eine begrenzte Änderung im Kern ein. **Groß** ändert Gesprächssteuerung, Audiotakt oder die Zahl gleichzeitig aktiver Gespräche.

| Reihenfolge | Funktion | Nutzen und Entscheidung | Ort und Aufwand |
| --- | --- | --- | --- |
| Parallel zur Basis | Cobra und TAPI im Live-Pilot | Hoch für den unmittelbaren Einsatz. Klickwahl, Rufnummernzuordnung und verfügbare Gesprächsaktionen prüfen. | Windows-Adapter · mittel |
| 1 | Gemeinsamer Gesprächsdienst und Wiederverbindung | Hoch. CLI, TAPI und Automatisierung teilen dieselben Gesprächszustände, Fehler und Aufräumregeln. | Kern · groß |
| 2 | Getaktete PCM-Ein- und -Ausgänge | Hoch. Ermöglicht einen Betrieb ohne Audiogerät und schafft die Grundlage für Ansagen, Mithören, Mischung und zuverlässige Tastentöne. | Kern · groß |
| Windows-Pilot abgenommen | Klassisches SIP für native Desktop-Clients | Hoch. SIP/TLS mit SRTP ist als Profil auswählbar. Nach breiterer Erprobung als Desktop-Standard bewerten. | SIP-Transport und Medienadapter · groß |
| 3 | DTMF empfangen und ein festes Telefonmenü | Hoch. Ein kleines IVR erprobt Steuerung, Ansagen und Tasteneingabe als zusammenhängenden Ablauf. | DTMF im Kern · IVR als Adapter · mittel |
| 4 | Mikrofon und Ansagen mischen | Hoch für Einspielungen während eines menschlichen Gesprächs. WAV ist die erste zweite Audioquelle. | Audio-Routing und Mixer · mittel |
| 4 | Mithören, Aufnahme und Transkription | Hoch. Unabhängige Verbraucher nutzen dieselben Audiokanäle. Zuerst lokale WAV-Ausgabe als Referenz, danach ein Transkriptionsadapter. | Audioabgriff im Kern · Ausgabe als Adapter · mittel |
| 5 | Sprachaktivität und Barge-in | Hoch für Sprachdialoge. Eingehende Sprache oder DTMF können eine laufende Ansage unterbrechen. | VAD als Adapter · Abbruch im Audiopfad · mittel |
| 5 | Programmatische Steuerung und MCP | Sinnvoll nach dem IVR. Werkzeug und KI bedienen dieselbe Gesprächs-API. Ein Sprachagent nutzt zusätzlich die Audioports. | Separater Prozess oder Crate · mittel |
| Geplant | [SMS und SIP-Nachrichten empfangen](#sms-und-sip-nachrichten-empfangen) | Je Rufnummer zeigen, welche Zustellung der Anbieter unterstützt. Zuerst den Empfang mit Testnachrichten prüfen. | SIP-Kern und Anbieteradapter · mittel |
| Nach Bedarf | Zusätzliche TAPI-Funktionen | TAPI-DTMF, Halten und Transfer einzeln anhand der Cobra-Abnahme bewerten. | Windows-Adapter · klein bis groß je nach Funktion |
| Offen | Mehrere TAPI-Leitungen und parallele Gespräche | Separat entscheiden, ob Cobra zwischen Leitungen wählen muss und ob mehrere Gespräche gleichzeitig benötigt werden. | Windows-Adapter für Leitungen · Kern und Medien für parallele Gespräche |
| Nach Bedarf | Impulswahl (IWV) für analoge Altgeräte | Bei Bedarf an einem Wählscheibentelefon umsetzen. Zuerst prüfen, ob der Analogadapter die Wahl bereits in einen SIP-Anruf übersetzt. | Separater Legacy-Adapter · Aufwand hardwareabhängig |
| Nach Bedarf | Zwei Anrufe verbinden | Sinnvoll für vermittelte Gespräche und externe IVR. Beginnt mit einer PCM-Brücke zwischen zwei getrennten Sitzungen. | Kern und eigener Bridge-Adapter · groß |
| Nach Bedarf | RTP-Weiterleitung | Für die direkte Weitergabe zwischen Gesprächen bei kompatiblen Medien und messbarem Gewinn prüfen. | Medien · groß |
| Nach Bedarf | Weitere Codecs und Qualitätsverfahren | Opus, G.711 und G.722 decken die bisherigen Versuche ab. Weitere Codecs, Jitterpuffer, Paketverlustkorrektur und Echounterdrückung nach konkreten Messdaten oder Anforderungen priorisieren. | Codec- oder Medienmodul · klein bis groß |

## Gesprächssteuerung und Cobra-Pilot

Der erste Code-Schritt verschiebt den Gesprächsablauf aus dem CLI in einen Dienst innerhalb des bestehenden Crates. Er besitzt die Sitzungen, vergibt stabile `CallId`s und stellt Befehle für Wählen, Annehmen, Ablehnen, Auflegen und DTMF bereit. Ein Abruf des aktuellen Zustands ergänzt die Ereignisse. So können CLI und TAPI nach einem Adapter-Neustart oder verpassten Ereignissen den Zustand einer laufenden Sitzung erneut einlesen. Der Windows-Adapter übersetzt zwischen den eigenen IPC-IDs und den `CallId`s des Kerns. Die bisherige Beschränkung auf ein aktives Gespräch ist die Ausgangsbasis. [Heutiger Gesprächsablauf](src/bin/sip-tapi.rs) · [TAPI-Protokoll](src/cti.rs)

**Abnahme.** CLI und TAPI verwenden dieselben Übergänge. Tests decken gleichzeitiges Auflegen und Verbindungsaufbau, Besetzt, Abbruch, Auflegen durch die Gegenstelle und WSS-Verlust ab. Nach einem Verbindungsverlust registriert sich der Client mit begrenztem Backoff erneut und kann einen neuen Anruf führen. Der beendete Anruf hat genau einen Abschlusszustand.

Im parallelen Windows-Pilot prüft `tapi-probe dial 10005` den Weg von TAPI bis zum echten Echo-Anruf. Danach wird `Streetblock SIP` in Cobra mit einem Testkontakt als aus- und eingehende Leitung geprüft. Die Abnahme umfasst Klickwahl, Rufnummernzuordnung mit `+49` und `0` und Auflegen von beiden Seiten. TAPI-Aktivitäten lassen sich dabei über den Probe und die Gesprächsereignisse des Rust-Clients vergleichen. [Windows-Einrichtung](README.de.md#unter-windows)

## Audiopfad und Telefonmenü

Eine Audiositzung pro Anruf besitzt genau einen RTP-Sender. Sie sendet im ausgehandelten Takt und kann Stille liefern, wenn gerade keine Quelle Daten bereitstellt. Damit kann DTMF während einer Sprechpause gesendet werden. Die PCM-Schnittstelle führt Format, Richtung und fortlaufende Sampleposition. Die Audio-Abtastrate bleibt vom RTP-Zeitstempel getrennt. G.722 verwendet zum Beispiel 16-kHz-PCM bei einem 8-kHz-RTP-Takt. Die vorhandenen Abspielmethoden können die neue Schnittstelle aufrufen. [Heutiger Audiopfad](src/media.rs) · [G.722-RTP-Takt](https://www.rfc-editor.org/rfc/rfc3551.html#section-4.5.2)

Das Empfangsaudio wird nach dem Dekodieren verteilt. Die PCM-Mischung für den Sendeweg kann vor dem Kodieren separat abgegriffen werden. DTMF, das Sprache im Sendepfad ersetzt, erhält dabei ein eigenes Ereignis. Beide Richtungen bekommen eigene begrenzte Warteschlangen pro Verbraucher. Der Audiopfad läuft auch bei einem trägen Transkriptionsdienst weiter. Aufnahmeadapter markieren Lücken oder melden den Abbruch. Eine Ansagequelle erhält Rückmeldung, wenn ihr Puffer voll ist. [Heutige Headset-Anbindung](src/headset.rs)

**Abnahme.** Ein Anruf mit synthetischer oder Datei-Audioquelle läuft ohne Headset. Bei Stille kommen Tastentöne an. Die Tests prüfen Zeitstempel bei PCMU, PCMA, G.722 und Opus, unterschiedlich lange Empfangspakete und einen absichtlich langsamen Audioverbraucher.

Das erste IVR spielt eine WAV-Ansage ab, empfängt eine Ziffer und verzweigt anhand der Ziffer oder eines Zeitlimits. Dafür liefert der Kern empfangene RTP-Tastenereignisse als DTMF-Ereignisse an Anwendungen. Mehrfach gesendete Endpakete ergeben genau eine Eingabe. Zwei getrennte Betätigungen derselben Ziffer bleiben zwei Eingaben. [DTMF über RTP](https://www.rfc-editor.org/rfc/rfc4733.html#section-2.5.1.4)

## SIP-Transporte für Desktop und Browser

- **Native Desktop-Clients.** Klassisches SIP über TLS auf TCP-Port `5061` mit SRTP ist das bevorzugte Zielprofil für Sipgate. Sipgate verlangt bei SIP/TLS verschlüsselte Sprachdaten. Für kompatible Telefonanlagen und Anbieter sind SIP über UDP oder TCP auf `5060` mit unverschlüsseltem RTP ausdrücklich wählbar. Im [DG-Praxistest](README.de.md#deutsche-glasfaser-und-andere-anbieter-mit-sip-über-udp-oder-tcp) bleiben Registrierung, eingehende Anrufe hinter NAT und die Erreichbarkeit des Routers nach der Abmeldung zu prüfen. [Sipgate-TLS-Konfiguration](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/konfigurationsanleitungen/wie-konfiguriere-ich-die-signalverschluesselung-via-tls) · [Sipgate-Endgeräte](https://help.sipgate.de/cloud-telefonanlage/erste-schritte/alles-fur-den-start-mit-sipgate/wie-konfiguriere-ich-mein-voip-telefon-mit-sipgate)
- **Browser und Netze mit gesperrten SIP-Ports.** SIP über WSS nutzt standardmäßig TCP-Port `443`. Port `80` ist der Standard für unverschlüsseltes `ws://`. WSS kann die Signalisierung ermöglichen, wenn ein Netz die SIP-Ports sperrt und WebSockets erlaubt. WebRTC handelt den getrennten SRTP-Audiopfad über ICE aus und nutzt dabei üblicherweise UDP. Für Netze, die auch UDP sperren, TURN über TCP oder TLS als eigenen Medienweg prüfen. Der aktuelle Client akzeptiert STUN und TURN über UDP. [WebSocket-Standard](https://www.rfc-editor.org/rfc/rfc6455.html#section-3) · [WebRTC-Transporte](https://www.rfc-editor.org/rfc/rfc8835.html#section-3.4) · [ICE-Konfiguration](src/media.rs)

Gesprächsdienst, PCM-Schnittstelle, DTMF und die TAPI-Anbindung bleiben für alle Profile gemeinsam. SIP-Transport und Medienanbindung erhalten getrennte Schnittstellen. Pro Konto wird ein erprobtes Profil ausgewählt. Für die Abnahme zuerst einen lokalen SIP/TLS-Loopback mit SRTP prüfen, danach eingehende und ausgehende Gespräche, Audio in beide Richtungen und DTMF mit dem Sipgate-Testkonto. Der bestehende WSS/WebRTC-Loopback prüft das zweite Profil weiter.

## SMS und SIP-Nachrichten empfangen

Der Client unterstützt Sprachanrufe und DTMF. Die Bibliothek `rsipstack` kennt bereits die Methode `MESSAGE`. Der [Client](src/sip.rs) beantwortet sie bislang mit `405 Method Not Allowed`. Eine erfolgreiche SIP-Anmeldung sagt nichts darüber aus, ob der Anbieter SMS an diese Nummer zustellt.

1. **SIP-Nachrichten** nach [RFC 3428](https://www.rfc-editor.org/rfc/rfc3428) als eigenes Ereignis verarbeiten. Zuerst `text/plain` über TLS und WSS außerhalb eines Gesprächs testen. Unbekannte Formate und zu große Nachrichten ablehnen. In der Oberfläche zwischen SIP-Text und einer vom Anbieter als SMS zugestellten Nachricht unterscheiden.
2. **SMS-Empfang** je Anbieter, Tarif und Rufnummer prüfen. Bei einem dokumentierten SMS-Gateway über SIP dessen Nachrichtenformat testen. Bei Zustellung über eine Anbieter-API einen separaten Adapter verwenden. Für [Sipgate](https://help.sipgate.de/cloud-telefonanlage/sipgate-nutzen/mobilfunk/wie-sende-und-empfange-ich-sms-mit-sipgate) zuerst die Voraussetzungen für Mobilnummer und Ereignisliste prüfen. Die [Push API](https://docs.sipgate.io/docs/push-api) meldet keine SMS.
3. **Abnahme** mit synthetischen Nachrichten einschließlich Umlauten, Wiederholungen und einem parallelen Anruf. Jede Nachricht genau einmal lokal anzeigen. Absender und Inhalt aus Diagnoseprotokollen heraushalten. SMS erst nach einem Ende-zu-Ende-Test aus dem Mobilfunknetz für die getestete Nummer als verfügbar anzeigen.

Seit dem [1. März 2023](https://service.gigaset.com/de/support/solutions/articles/75000118346-ich-kann-mit-meinem-festnetztelefon-keine-sms-mehr-senden-empfangen) ist der SMS-Dienst im [Telekom-Festnetz](https://www.telekom.de/agb/downloads/56808.pdf#page=7) eingestellt. Das gilt auch für SMS-fähige Telefone. Für eine vorgelesene PIN muss der auslösende Dienst einen eigenen Sprachanruf anbieten. Die Annahme erfolgt [manuell im Empfangsmodus](README.de.md#anschluss-und-eingehende-anrufe-prüfen).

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

Für mehrere TAPI-Leitungen zuerst klären, wie Leitungen SIP-Konten, Rufnummern und Windows-Sitzungen zugeordnet werden. Dazu gehören die Leitungswahl in Cobra, die Zuordnung eingehender Anrufe und die getrennte Anzeige der Gesprächszustände. Für parallele Gespräche zusätzlich festlegen, wie Annehmen, Halten und Auflegen einem Gespräch zugeordnet werden und welches Gespräch das Headset nutzt. Die Entscheidung über Leitungen und parallele Gespräche bleibt offen, bis der Einsatzfall klar ist.

Eine Brücke braucht zwei unabhängig geführte SIP-Sitzungen mit eigenen Call-IDs, SRTP-Verbindungen und RTP-Takten. Eine erste PCM-Brücke koppelt beide Richtungen mit Formatwandlung, zum Beispiel zwischen 8 und 16 kHz. Die Tests prüfen beide Richtungen, eine ausfallende Verbindung und wohin ein DTMF-Ereignis gehört. Paketbasierte Weiterleitung ist eine weitere Ausbaustufe für kompatible Codecs und Paketformate. Sie muss RTP-Zeitstempel, Sequenznummern und RTCP je Verbindung korrekt behandeln. Für eine direkte FRITZ!Box- oder PBX-Anbindung ist die Unterstützung des jeweiligen SIP- und Medien-Transports eine eigene Voraussetzung. [RTP-Mixer und -Translatoren](https://www.rfc-editor.org/rfc/rfc3550.html#section-7)

Zu den frühen Betriebsdaten gehören Dauer von Registrierung und Verbindungsaufbau, Paketverlust und Jitter, Aussetzer am Audioausgang, verworfene Frames und Wiederverbindungszeit. Lasttests mit langsamer Transkription und langen Gesprächen zeigen, an welcher Stelle weitere Optimierung den größten Nutzen bringt.
