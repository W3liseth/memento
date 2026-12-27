#!/bin/bash
# Essaie sur un vrai Mac l'enregistrement, le lecteur, les raccourcis et les annonces.
# Pour la CI seulement, après essai-macos-son.sh : il installe la sortie virtuelle et donne les
# autorisations. Avec un nom d'essai, ne lance que celui-là.
set -eu
test "${CI:-}" = true || { echo "Réservé à la CI." >&2; exit 1; }

program=$(sh "$(dirname "$0")/essai-macos-programme.sh")
kept=target/essai
rm -rf target/essai
mkdir -p "$kept"
status=0

run() {
    echo "::group::$1"
    perl -e 'alarm shift; exec @ARGV' 90 "$program" --ignored --exact --nocapture "$1" || {
        echo "::error::$1"
        status=1
    }
    echo "::endgroup::"
}

trial() {
    MEMENTO_DATA_DIR=$(mktemp -d)
    export MEMENTO_DATA_DIR
    case $1 in
        raccourcis) run hotkey::macos::tests::shortcuts_work_whatever_has_the_keyboard ;;
        annonces)
            run overlay::macos::tests::a_notice_replaces_the_previous_one_then_leaves
            run capture::tests::a_notice_never_shows_in_a_recording
            cp "$MEMENTO_DATA_DIR/annonce.png" "$kept/" || true
            ;;
        jeu) run capture::tests::a_game_starts_and_stops_the_buffer ;;
        clip)
            run capture::video::macos::encoder::tests::every_picture_comes_back_in_order
            run capture::video::macos::urgency::tests::pace
            # Un Mac virtuel qui s'assoupit se réveille 20 ms trop tard, même pour un fil vide.
            for _ in $(seq "$(sysctl -n hw.ncpu)"); do nice -n 20 yes > /dev/null & done
            trap 'kill $(jobs -p) 2> /dev/null || true' EXIT
            run capture::video::macos::urgency::tests::pace
            run capture::tests::a_clip_keeps_the_sound_of_each_channel
            MEMENTO_TEST_CLIP=$(find "$MEMENTO_DATA_DIR/sons" -name '*.mp4' | head -1)
            [ -n "$MEMENTO_TEST_CLIP" ] || return 0
            export MEMENTO_TEST_CLIP MEMENTO_TEST_OUT="$MEMENTO_DATA_DIR/coupes"
            mkdir -p "$MEMENTO_TEST_OUT"
            cp "$MEMENTO_TEST_CLIP" "$kept/clip-macos.mp4"
            run media::player::tests::a_clip_plays_in_time_and_seeks_exactly
            run media::player::tests::cuts_and_pictures_are_written
            run ui::editor::tests::handles_faders_and_playhead_follow_the_mouse
            ;;
    esac
}

for name in ${1:-raccourcis annonces jeu clip}; do trial "$name"; done
exit $status
