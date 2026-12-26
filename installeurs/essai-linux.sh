#!/bin/sh
# Installe puis désinstalle Memento dans un dossier personnel d'essai. Pour la CI.
set -eu
version=${1:?version manquante}
installer="target/installeurs/Memento-$version-Linux-x86_64.run"
HOME=$(mktemp -d)
export HOME
unset XDG_DATA_HOME

sh "$installer"
test "$("$HOME/.local/bin/memento" --version)" = "$version"
if command -v desktop-file-validate > /dev/null; then
    desktop-file-validate "$HOME/.local/share/applications/memento.desktop"
fi
# Par-dessus une version déjà là.
sh "$installer"
test "$("$HOME/.local/bin/memento" --version)" = "$version"

sh "$installer" --desinstaller
rest=$(find "$HOME" ! -type d)
test -z "$rest"
test ! -e "$HOME/.local/opt/memento"
echo "ok"
