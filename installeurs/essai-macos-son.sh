#!/bin/sh
# Essaie le mixage sur un vrai Mac, avec une sortie audio virtuelle qui se laisse réécouter.
# Pour la CI seulement : installe BlackHole, change la sortie par défaut et les autorisations.
set -eu
test "${CI:-}" = true || { echo "Réservé à la CI." >&2; exit 1; }

brew install --cask blackhole-2ch
sudo killall coreaudiod || true

# Personne n'est là pour répondre aux demandes d'autorisation de macOS.
allow() {
    for base in "$HOME/Library/Application Support/com.apple.TCC/TCC.db" "/Library/Application Support/com.apple.TCC/TCC.db"; do
        for service in kTCCServiceMicrophone kTCCServiceAudioCapture kTCCServiceScreenCapture; do
            sudo sqlite3 "$base" "INSERT OR REPLACE INTO access
                (service, client, client_type, auth_value, auth_reason, auth_version, indirect_object_identifier, flags)
                VALUES ('$service', '$1', 1, 2, 4, 1, 'UNUSED', 0);" || true
        done
    done
}
cargo test --locked --lib --no-run
program=$(cargo test --locked --lib --no-run --message-format=json 2>/dev/null |
    jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null) | .executable' | tail -1)
allow "$program"
# macOS regarde aussi le programme à l'origine de tous les autres : ici, celui de GitHub.
pid=$$
while [ "$pid" -gt 1 ]; do
    path=$(ps -o comm= -p "$pid")
    case $path in /*) allow "$path" ;; esac
    pid=$(ps -o ppid= -p "$pid" | tr -d ' ')
done
sudo killall tccd || true
sleep 3

sw_vers
system_profiler SPAudioDataType
"$program" --ignored --exact --nocapture audio::macos::tests::the_mixer_controls_what_is_heard
