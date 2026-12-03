# DTLS-Abhängigkeit

Die Quellen unter `dtls/` stammen aus dem crates.io-Paket `dtls 0.17.3` vom webrtc-rs-Commit `a3c3f4dff44f2c935be3535ae94330770cd50dbd`. Die Lizenzdateien liegen im Paket.

Die lokale Änderung in `dtls/src/flight/flight0.rs` bindet die Auswahl der serverseitigen DTLS-Suite an den Schlüssel des eingesetzten Zertifikats. OnSIP bietet im Gastmodus RSA- und ECDSA-Suites an. Mit dem von WebRTC erzeugten ECDSA-Zertifikat wählt der Server eine passende ECDSA-Suite. Cargo verwendet den lokalen Quellstand über `[patch.crates-io]`.
