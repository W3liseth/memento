#!/bin/sh
# Copie Memento depuis l'image disque, l'ouvre, puis clippe l'écran avec le vrai raccourci. Pour la
# CI, après essai-macos-son.sh, qui donne les autorisations.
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
mkdir -p "$MEMENTO_DATA_DIR/clips"
cat > "$MEMENTO_DATA_DIR/config.json" << FIN
{
  "capture": { "source": { "type": "monitor", "device": "" }, "clips_dir": "$MEMENTO_DATA_DIR/clips" },
  "check_updates": false
}
FIN
keys=$(cargo test --locked --lib --no-run --message-format=json 2>/dev/null |
    jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null) | .executable' | tail -1)
"$program" > target/essai/macos.txt 2>&1 &
pid=$!
sleep 12
"$keys" --ignored --exact hotkey::macos::tests::the_clip_shortcut_is_pressed
sleep 2
screencapture -x target/essai/macos.png || true
sleep 3
cat target/essai/macos.txt
kill "$pid"
clip=$(find "$MEMENTO_DATA_DIR/clips" -name '*.mp4')
test -s "$clip"
cp "$clip" target/essai/clip-programme-macos.mp4
