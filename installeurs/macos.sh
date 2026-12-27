#!/bin/sh
# Installeur macOS : l'application pour puces Apple et Intel, dans une image disque.
#   installeurs/macos.sh 1.2.3
# Les deux programmes doivent être compilés, dans target/<architecture>-apple-darwin/release.
set -eu
version=${1:?version manquante}
cd "$(dirname "$0")/.."

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
app="$work/image/Memento.app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources" target/installeurs

lipo -create -output "$app/Contents/MacOS/memento" \
    target/aarch64-apple-darwin/release/memento \
    target/x86_64-apple-darwin/release/memento

iconset="$work/memento.iconset"
mkdir "$iconset"
for side in 16 32 128 256 512; do
    cp "target/icones/$side.png" "$iconset/icon_${side}x$side.png"
    cp "target/icones/$((side * 2)).png" "$iconset/icon_${side}x$side@2x.png"
done
iconutil -c icns -o "$app/Contents/Resources/memento.icns" "$iconset"

cat > "$app/Contents/Info.plist" <<FIN
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key><string>fr</string>
    <key>CFBundleExecutable</key><string>memento</string>
    <key>CFBundleIconFile</key><string>memento</string>
    <key>CFBundleIdentifier</key><string>io.github.w3liseth.memento</string>
    <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
    <key>CFBundleName</key><string>Memento</string>
    <key>CFBundlePackageType</key><string>APPL</string>
    <key>CFBundleShortVersionString</key><string>$version</string>
    <key>CFBundleVersion</key><string>$version</string>
    <key>LSMinimumSystemVersion</key><string>11.0</string>
    <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
    <key>NSHighResolutionCapable</key><true/>
    <key>NSAudioCaptureUsageDescription</key><string>Memento règle le volume, la sortie et les effets de chaque application, affiche son niveau, et enregistre son son dans vos clips.</string>
    <key>NSMicrophoneUsageDescription</key><string>Memento enregistre votre voix dans vos clips, et la traite avant de l'envoyer vers la sortie que vous choisissez.</string>
</dict>
</plist>
FIN
plutil -lint "$app/Contents/Info.plist"

# Signature locale, sans compte Apple : les puces Apple refusent un programme sans aucune.
codesign --force --sign - "$app"
codesign --verify --strict "$app"

COPYFILE_DISABLE=1 tar -C "$work/image" -czf target/installeurs/memento-macos.tar.gz Memento.app
ln -s /Applications "$work/image/Applications"
hdiutil create -quiet -ov -volname Memento -srcfolder "$work/image" -format UDZO \
    "target/installeurs/Memento-$version-macOS.dmg"
