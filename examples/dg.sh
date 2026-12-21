#!/usr/bin/env bash
set +x
set -euo pipefail

# Standalone package or a local release build from the repository.
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
client="$here/sip-tapi"
profile="$here/config.dg.example.json"
if [[ ! -x "$client" ]]; then
    client="${CARGO_TARGET_DIR:-$here/../target}/release/sip-tapi"
    profile="$here/../config.dg.example.json"
fi

usage() {
    printf 'Aufruf: %s test|empfang [udp|tcp]\n' "$0" >&2
    exit 2
}
(( $# == 1 || $# == 2 )) || usage
case "$1" in
    test) mode=--register-only ;;
    empfang) mode=--receive-only ;;
    *) usage ;;
esac
case "${2-udp}" in
    udp) transport=--sip-udp ;;
    tcp) transport=--sip-tcp ;;
    *) usage ;;
esac
[[ -x "$client" && -r "$profile" ]] || {
    echo 'Client oder Beispielprofil fehlt. Bitte zuerst mit headset,classic-sip bauen.' >&2
    exit 1
}
echo 'Deutsche Glasfaser – Anmeldung direkt am SIP-Server über' "${2-udp}"
echo 'Achtung! SIP und Sprache sind unverschlüsselt. Eine zweite Anmeldung kann die Erreichbarkeit am Router stören.'
echo 'Verwende die SIP-Daten der gewünschten Rufnummer aus MeinDG. Das Passwort wird verdeckt abgefragt.'
echo 'Danach Festnetznummer mit Vorwahl und führender 0 ohne Leerzeichen eingeben, dann den SIP-Benutzernamen.'
if [[ "$mode" == --register-only ]]; then
    echo 'Der Test meldet diesen Client kurz an und entfernt dann seinen eigenen Kontakt.'
else
    echo 'Bei „SIP registered“ vom Handy anrufen. Mit answer annehmen, mit hangup auflegen und mit quit abmelden.'
    echo 'Mikrofon und ausgehende Wahl bleiben aus. Hier keine PIN eingeben.'
fi
IFS= read -r -s -p 'SIP-Passwort: ' SIP_PASSWORD
printf '\n'
[[ -n "$SIP_PASSWORD" ]] || { echo 'Leeres Passwort. Abbruch.' >&2; exit 1; }
export SIP_PASSWORD
exec "$client" --config "$profile" "$transport" dg.voip.dg-w.de --dns-srv --allow-plaintext "$mode"
