#!/bin/bash
# Essaie sous Linux l'enregistrement, le lecteur, les raccourcis et les annonces. Écrans, serveurs
# de son et bus sont à part : ceux du bureau ne sont ni filmés, ni écoutés, ni modifiés. Demande
# xvfb, xdg-desktop-portal, gstreamer1.0-tools, gstreamer1.0-pipewire et ce que demande
# essai-linux-son.sh. Avec un nom d'essai, ne lance que celui-là.
set -eu

here=$(dirname "$(realpath "$0")")
sound="$here/essai-linux-son.sh"
size="-screen 0 1280x800x24"

run() { timeout 90 "$program" --ignored --exact --nocapture "$1"; }

# Le vrai portail, avec un bureau d'essai qui répond à la place de l'utilisateur.
with_portal() {
    local places="$MEMENTO_DATA_DIR/portails"
    mkdir -p "$places"
    printf '[portal]\nDBusName=org.freedesktop.impl.portal.desktop.essai\nInterfaces=%s\nUseIn=essai\n' \
        'org.freedesktop.impl.portal.ScreenCast;org.freedesktop.impl.portal.GlobalShortcuts;' > "$places/essai.portal"
    printf '[preferred]\ndefault=essai\n' > "$places/portals.conf"
    env XDG_CURRENT_DESKTOP=essai XDG_SESSION_TYPE=wayland WAYLAND_DISPLAY=aucun \
        XDG_DESKTOP_PORTAL_DIR="$places" XDG_DATA_HOME="$MEMENTO_DATA_DIR/donnees" \
        timeout 90 dbus-run-session -- "$program" --ignored --exact --nocapture "$1"
}

trial() {
    case $1 in
        jeu) run capture::tests::a_game_starts_and_stops_the_buffer ;;
        raccourcis) run hotkey::linux::x11::tests::shortcuts_work_even_when_a_game_keeps_the_keyboard ;;
        annonces) run overlay::linux::tests::a_notice_leaves_when_a_screen_is_filmed ;;
        clip)
            run capture::tests::a_clip_keeps_the_sound_of_each_channel
            MEMENTO_TEST_CLIP=$(find "$MEMENTO_DATA_DIR/sons" -name '*.mp4')
            export MEMENTO_TEST_CLIP MEMENTO_TEST_OUT="$MEMENTO_DATA_DIR/coupes"
            mkdir -p "$MEMENTO_TEST_OUT"
            run media::player::tests::a_clip_plays_in_time_and_seeks_exactly
            run media::player::tests::cuts_and_pictures_are_written
            run ui::editor::tests::handles_faders_and_playhead_follow_the_mouse
            ;;
        partage)
            for number in 1 2; do
                gst-launch-1.0 videotestsrc is-live=true pattern=red ! \
                    video/x-raw,format=BGRx,width=1280,height=720,framerate=60/1 ! \
                    pipewiresink mode=provide stream-properties="p,media.class=Video/Source,node.name=essai-ecran$number" &
            done
            for _ in $(seq 50); do
                MEMENTO_TEST_NODES=$(pw-dump | python3 -c '
import json, sys
nodes = [o for o in json.load(sys.stdin) if o["type"].endswith("Node")]
names = {o["id"]: o["info"]["props"].get("node.name", "") for o in nodes}
print(*[id for id, name in names.items() if name.startswith("essai-ecran")])')
                [ "$(wc -w <<< "$MEMENTO_TEST_NODES")" = 2 ] && break
                sleep 0.2
            done
            export MEMENTO_TEST_NODES
            # Ce qui était relié à quoi, pour comprendre un échec.
            (sleep 6 && pw-dump > "$MEMENTO_DATA_DIR/pipewire.json" && python3 - "$MEMENTO_DATA_DIR/pipewire.json" << 'PY'
import json, sys
for o in json.load(open(sys.argv[1])):
    kind, info = o["type"].split(":")[-1], o.get("info") or {}
    if kind in ("Node", "Link", "Client"):
        props = info.get("props") or {}
        keep = {k: v for k, v in props.items() if k.startswith(("node.", "media.", "link.", "target", "pipewire.access", "application.name"))}
        print(o["id"], kind, info.get("state"), info.get("error"), keep, info.get("format"))
PY
            ) &
            with_portal capture::tests::a_shared_screen_is_recorded
            ;;
        raccourcis-wayland)
            if ! grep -q GlobalShortcuts /usr/libexec/xdg-desktop-portal; then
                echo "Portail trop ancien pour donner des raccourcis : essai passé."
                return
            fi
            with_portal hotkey::linux::portal::tests::the_desktop_gives_and_triggers_the_shortcuts
            ;;
    esac
}

if [ "${1:-}" = dedans ]; then
    program=$2
    trial "$3"
    exit
fi

program=${PROGRAMME:-}
if [ -z "$program" ]; then
    cargo test --locked --lib --no-run
    program=$(cargo test --locked --lib --no-run 2>&1 | sed -n 's/.*Executable.*(\(.*\))/\1/p')
fi
program=$(realpath "$program")
logs=$(mktemp -d)

start() {
    local inside=(bash "$0" dedans "$program" "$1")
    case $1 in
        # Sans aucun son.
        jeu | raccourcis | annonces) inside=(env PULSE_SERVER=unix:/aucun xvfb-run -a -s "$size" "${inside[@]}") ;;
        clip) inside=(xvfb-run -a -s "$size" bash "$sound" pipewire -- "${inside[@]}") ;;
        partage) inside=(bash "$sound" pipewire -- "${inside[@]}") ;;
    esac
    mkdir "$logs/$1"
    MEMENTO_DATA_DIR="$logs/$1" "${inside[@]}" > "$logs/$1.txt" 2>&1 || touch "$logs/echec"
}

if [ $# -gt 0 ]; then
    start "$1"
else
    # Filmer et encoder sans carte graphique occupe déjà toute la machine : un à la fois.
    (for name in jeu clip partage; do start "$name"; done) &
    (for name in raccourcis annonces raccourcis-wayland; do start "$name"; done) &
    wait
fi
tail -n +1 "$logs"/*.txt
test ! -e "$logs/echec"
rm -rf "$logs"
