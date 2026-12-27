#!/bin/sh
# Memento @VERSION@. Installe pour l'utilisateur seul, sans mot de passe :
#   sh Memento-@VERSION@-Linux-x86_64.run
#   sh Memento-@VERSION@-Linux-x86_64.run --desinstaller
set -eu

if [ "$(uname -m)" != x86_64 ]; then
    echo "Memento demande un processeur x86_64." >&2
    exit 1
fi
if [ "$(id -u)" = 0 ]; then
    echo "Lancer l'installeur sans sudo : Memento s'installe dans votre dossier personnel." >&2
    exit 1
fi

data=${XDG_DATA_HOME:-$HOME/.local/share}
folder=$HOME/.local/opt/memento
command=$HOME/.local/bin/memento
entry=$data/applications/memento.desktop
icon=$data/icons/hicolor/256x256/apps/memento.png

refresh() {
    update-desktop-database "$data/applications" 2>/dev/null || true
    gtk-update-icon-cache -qtf "$data/icons/hicolor" 2>/dev/null || true
}

if [ "${1:-}" = --desinstaller ]; then
    rm -f "$folder/memento" "$folder/memento.nouveau" "$folder/licences.txt" "$entry" "$icon"
    rmdir "$folder" 2>/dev/null || true
    if [ "$(readlink "$command" || true)" = "$folder/memento" ]; then
        rm -f "$command"
    fi
    refresh
    echo "Memento est désinstallé. Vos clips et vos réglages sont conservés."
    exit 0
fi

mkdir -p "$folder" "$(dirname "$command")" "$(dirname "$entry")" "$(dirname "$icon")"
work=$(mktemp -d "$folder/.installation.XXXXXX")
trap 'rm -rf "$work"' EXIT
start=$(awk '/^__ARCHIVE__$/ { print NR + 1; exit }' "$0")
tail -n "+$start" "$0" | tar -xzf - -C "$work"

# Un renommage laisse finir un Memento encore ouvert.
mv -f "$work/memento" "$folder/memento"
mv -f "$work/memento.png" "$icon"
mv -f "$work/licences.txt" "$folder/licences.txt"
if [ ! -e "$command" ] || [ -L "$command" ]; then
    ln -sfn "$folder/memento" "$command"
fi
cat > "$entry" <<FIN
[Desktop Entry]
Type=Application
Name=Memento
Comment=Mixeur audio par canaux et replay vidéo instantané
Exec="$folder/memento"
Icon=memento
Terminal=false
Categories=AudioVideo;
StartupWMClass=memento
FIN
refresh
echo "Memento @VERSION@ est installé. Il se trouve dans le menu des applications."
exit 0
__ARCHIVE__
