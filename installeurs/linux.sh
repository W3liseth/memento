#!/bin/sh
# Installeur Linux : un seul fichier, qui contient le programme et l'installe pour l'utilisateur.
#   installeurs/linux.sh 1.2.3
set -eu
version=${1:?version manquante}
cd "$(dirname "$0")/.."

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
install -m 755 target/release/memento "$work/memento"
install -m 644 target/icones/256.png "$work/memento.png"
install -m 644 installeurs/licences-linux.txt "$work/licences.txt"

mkdir -p target/installeurs
output="target/installeurs/Memento-$version-Linux-x86_64.run"
sed "s/@VERSION@/$version/g" installeurs/linux-installation.sh > "$output"
tar -C "$work" --owner=0 --group=0 -czf - memento memento.png licences.txt >> "$output"
chmod 755 "$output"
gzip -9 -c target/release/memento > target/installeurs/memento-linux-x86_64.gz
