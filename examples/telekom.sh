#!/usr/bin/env bash
set -euo pipefail

# Standalone package or a local release build from the repository.
here="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
client="$here/sip-tapi"
profile="$here/config.telekom.example.json"
if [[ ! -x "$client" ]]; then
    client="${CARGO_TARGET_DIR:-$here/../target}/release/sip-tapi"
    profile="$here/../config.telekom.example.json"
fi

if [[ $# != 1 ]]; then
    printf 'Aufruf: %s tls | test | empfang\n' "$0" >&2
    exit 2
fi
case "$1" in
    tls)
        mode=(--check-tls)
        ;;
    test)
        echo 'Die eigene Festnetznummer wird kurz angemeldet und wieder abgemeldet.'
        mode=(--line-auth --register-only)
        ;;
    empfang)
        echo 'Nutze Kopfhörer und gib gleich die eigene Festnetznummer mit +49 und ohne Ortsnetz-Null ein.'
        echo 'Warte auf „SIP registered“. Lass dich zuerst vom Handy aus anrufen.'
        echo 'Bei „Incoming call“ mit answer und Enter annehmen. Mit hangup auflegen und mit quit abmelden.'
        echo 'Nur bei Aufforderung eine einzelne Taste senden, z. B. dtmf 1. Die PIN gehört ausschließlich in den angeforderten Login.'
        mode=(--line-auth --receive-only)
        ;;
    *)
        echo 'Verwende tls, test oder empfang. Die Rufnummer wird erst im Programm abgefragt.' >&2
        exit 2
        ;;
esac
exec "$client" --config "$profile" --sip-tls tel.t-online.de --dns-srv "${mode[@]}"
