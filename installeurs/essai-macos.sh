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
# Absent avant macOS 12.3 : le programme doit pouvoir s'ouvrir sans lui.
for arch in arm64 x86_64; do
    otool -arch "$arch" -l "$program" | grep -A3 LC_LOAD_WEAK_DYLIB | grep -q ScreenCaptureKit
done
test "$("$program" --version)" = "$version"
test "$(plutil -extract CFBundleShortVersionString raw "$app/Contents/Info.plist")" = "$version"

export MEMENTO_DATA_DIR="$folder/memento"
"$program" > target/essai/macos.txt 2>&1 &
pid=$!
sleep 10
screencapture -x target/essai/macos.png || true
cat target/essai/macos.txt
kill "$pid"
