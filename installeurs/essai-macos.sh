#!/bin/sh
# Copie Memento depuis l'image disque et l'ouvre. Pour la CI.
set -eu
version=${1:?version manquante}
mkdir -p target/essai
volume=$(mktemp -d)
folder=$(mktemp -d)
hdiutil attach -quiet -nobrowse -readonly -mountpoint "$volume" "target/installeurs/Memento-$version-macOS.dmg"
test "$(readlink "$volume/Applications")" = /Applications
ditto "$volume/Memento.app" "$folder/Memento.app"
hdiutil detach -quiet "$volume"

app="$folder/Memento.app"
program="$app/Contents/MacOS/memento"
codesign --verify --strict "$app"
lipo "$program" -verify_arch arm64 x86_64
test "$("$program" --version)" = "$version"
test "$(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist")" = "$version"

export MEMENTO_DATA_DIR="$folder/memento"
"$program" > target/essai/macos.txt 2>&1 &
pid=$!
sleep 10
screencapture -x target/essai/macos.png || true
cat target/essai/macos.txt
kill "$pid"
