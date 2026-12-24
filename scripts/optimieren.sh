#!/bin/bash
# Die Optimierungen, die nicht in wirbel selbst stecken: Alle kitty-Fenster teilen sich einen
# Prozess (kitty -1). Das spart RAM, und jedes weitere Fenster ist schneller da.
#
#   scripts/optimieren.sh             stellt um, mit Backup neben jeder geänderten Datei
#   scripts/optimieren.sh --pruefen   ändert nichts, zeigt nur, was es täte
#   scripts/optimieren.sh --zurueck   wieder ein eigener Prozess für jedes Fenster
#
# Mehrmals starten schadet nicht. Was es nicht gibt, wird übergangen.
set -u
CONFIG=${XDG_CONFIG_HOME:-$HOME/.config}
STAMP=$(date +%Y%m%d-%H%M%S)
MODUS=an
PRUEFEN=
FEHLER=0

case ${1:-} in
'') ;;
--pruefen) PRUEFEN=1 ;;
--zurueck) MODUS=aus ;;
*) sed -n '2,9s/^# \{0,1\}//p' "$0"; exit 2 ;;
esac

# Ob wirbel DATEI versteht. Ohne wirbel gilt sie als gut.
wirbel_ok() {
    command -v wirbel >/dev/null || return 0
    ! wirbel check "$1" 2>&1 | grep -aqE ' line [0-9]+: '
}
funke_ok() {
    command -v funke >/dev/null || return 0
    funke check "$1" >/dev/null 2>&1
}
json_ok() {
    command -v python3 >/dev/null || return 0
    python3 -Ic 'import json, sys; json.load(open(sys.argv[1]))' "$1" 2>/dev/null
}

# Stellt die Aufrufe von kitty um, die hinter VOR stehen. Zeilen mit eigenen Optionen (-o, --config,
# --listen-on) bleiben: Die gelten nur in einem eigenen Prozess.
umstellen() { # WAS DATEI VOR PRUEFER
    local datei neu
    [ -f "$2" ] || { echo "  --     $1: gibt es hier nicht"; return; }
    datei=$(readlink -f "$2")
    # Im selben Ordner, damit eingebundene Dateien beim Prüfen gefunden werden.
    neu=$(mktemp "$datei.XXXXXX") || { FEHLER=1; return; }
    if [ $MODUS = an ]; then
        sed -E "/^[[:space:]]*(#|\/\/)/b; /kitty (-1|--single-instance)/b; / -o |--config|--listen-on/b
                s/($3kitty)([ \",]|\$)/\1 -1\2/" "$datei" >"$neu"
    else
        sed -E "/^[[:space:]]*(#|\/\/)/b; s/($3kitty) -1([ \",]|\$)/\1\2/" "$datei" >"$neu"
    fi
    if cmp -s "$datei" "$neu"; then
        echo "  ok     $1: nichts zu tun"
    elif ! "$4" "$neu"; then
        echo "  FEHLER $1: das Ergebnis wäre kaputt, nichts geändert"
        FEHLER=1
    elif [ -n "$PRUEFEN" ]; then
        echo "  würde  $1 ändern:"
        diff "$datei" "$neu" | grep '^[<>]' | cut -c1-120 | sed 's/^/           /'
    elif cp -p "$datei" "$datei.bak-$STAMP" && chmod --reference="$datei" "$neu" && mv "$neu" "$datei"; then
        echo "  neu    $1, Backup: $datei.bak-$STAMP"
    else
        echo "  FEHLER $1: konnte nicht schreiben"
        FEHLER=1
    fi
    rm -f "$neu"
}

echo "In wirbel selbst:"
if ! binary=$(command -v wirbel); then
    echo "  --     wirbel ist nicht installiert"
elif grep -aq -e '--wait-for-x11' "$binary"; then
    echo "  ok     die installierte Version bringt ihre Optimierungen mit"
else
    echo "  alt    $binary ist eine ältere Version. Neu bauen und installieren, siehe docs/SESSION.md"
fi

echo "kitty:"
if [ $MODUS = an ] && ! command -v kitty >/dev/null; then
    echo "  --     kitty ist nicht installiert, nichts zu tun"
    exit 0
fi
umstellen "Tasten" "$CONFIG/wirbel/config" 'spawn, *' wirbel_ok
umstellen "Mausgesten" "$CONFIG/wirbel/gesten-aktionen.json" '"spawn ' json_ok
umstellen "Funke-Menü" "$CONFIG/funke/menue.fk" 'exec ' funke_ok

[ -z "$PRUEFEN" ] && echo "Die Tasten gelten nach einem Neuladen von wirbel (Super+R) oder dem nächsten Anmelden."
exit $FEHLER
