#!/bin/bash
# Essaie le mixage sous Linux, avec PulseAudio puis PipeWire et des sorties virtuelles.
# Chaque essai a son propre serveur de son, dans un dossier à part : celui du bureau n'est ni
# écouté ni modifié. Demande dbus, pipewire, pipewire-pulse, pulseaudio, pactl, pacat, wireplumber.
set -eu

servers="pulseaudio pulseaudio-lie pipewire"
tests="the_mixer_controls_what_is_heard other_applications_hear_the_treated_microphone applications_choose_a_channel_from_the_system"

start_server() {
    XDG_RUNTIME_DIR=$(mktemp -d)
    export XDG_RUNTIME_DIR XDG_CONFIG_HOME="$XDG_RUNTIME_DIR/config" XDG_STATE_HOME="$XDG_RUNTIME_DIR/state"
    export PULSE_COOKIE="$XDG_RUNTIME_DIR/cookie"
    # Demandé exprès : si ce serveur ne démarre pas, aucun autre ne le remplace.
    export PULSE_SERVER="unix:$XDG_RUNTIME_DIR/pulse/native"
    unset PULSE_RUNTIME_PATH DBUS_SESSION_BUS_ADDRESS DISPLAY WAYLAND_DISPLAY
    mkdir -p "$XDG_CONFIG_HOME" "$XDG_STATE_HOME"
    trap 'kill $(jobs -p) 2> /dev/null || true; wait 2> /dev/null || true; rm -rf "$XDG_RUNTIME_DIR"' EXIT
    if [ "$1" = pipewire ]; then
        dbus-daemon --session --nofork --print-address > "$XDG_RUNTIME_DIR/bus" &
        until [ -s "$XDG_RUNTIME_DIR/bus" ]; do sleep 0.1; done
        DBUS_SESSION_BUS_ADDRESS=$(cat "$XDG_RUNTIME_DIR/bus")
        export DBUS_SESSION_BUS_ADDRESS
        pipewire &
        sleep 0.5
        wireplumber &
        pipewire-pulse &
    else
        export PULSE_CONFIG="$XDG_CONFIG_HOME/daemon.conf"
        # Avec des volumes liés, celui d'une application compte celui de sa sortie.
        if [ "$1" = pulseaudio-lie ]; then echo "flat-volumes = yes"; else echo "flat-volumes = no"; fi > "$PULSE_CONFIG"
        pulseaudio -n --daemonize=no --exit-idle-time=-1 --use-pid-file=no ${PULSE_MODULES:+--dl-search-path="$PULSE_MODULES"} \
            -L module-native-protocol-unix -L module-stream-restore &
    fi
    for _ in $(seq 100); do pactl info > /dev/null 2>&1 && break; sleep 0.1; done
    for name in casque ecran salle; do
        pactl load-module module-null-sink sink_name=$name sink_properties=device.description=$name
    done
    pactl load-module module-remap-source master=salle.monitor source_name=vrai_micro source_properties=device.description=Micro
    sleep 1
    # L'ancien PipeWire se trompe de source, ou n'en prend aucune : le faux micro resterait muet.
    room=$(pactl list short sources | awk '$2 == "salle.monitor" { print $1 }')
    for _ in $(seq 50); do
        read -r stream source _ <<< "$(pactl list short source-outputs | head -1)"
        if [ "$source" = "$room" ]; then break; fi
        pactl move-source-output "$stream" salle.monitor || true
        sleep 0.2
    done
    test "$source" = "$room"
    pactl set-default-sink casque
    pactl set-default-source vrai_micro
    pactl info
    pactl list sinks | grep Flags
}

play() {
    python3 -c '
import math, struct, sys
turn = b"".join(struct.pack("<ff", *[float(sys.argv[1]) * math.sin(math.tau * i / 109)] * 2) for i in range(109))
while True: sys.stdout.buffer.write(turn * 40)' "$2" |
        PULSE_PROP="application.process.binary=$1" pacat --raw --format=float32le --rate=48000 --channels=2 --latency-msec=50 ${3:+--device=$3} &
}

if [ "${1:-}" = programme ]; then
    # Le vrai programme, avec sa fenêtre, puis son arrêt brutal. Demande un écran virtuel.
    screen=${DISPLAY:?écran virtuel manquant}
    program=$(realpath "$2")
    mkdir -p target/essai
    start_server pipewire
    export DISPLAY="$screen" MEMENTO_DATA_DIR="$XDG_RUNTIME_DIR/memento"
    mkdir -p "$MEMENTO_DATA_DIR"
    cat > "$MEMENTO_DATA_DIR/config.json" << 'JSON'
{
  "channels": [
    { "id": 0, "name": "Master", "volume": 1.0, "muted": false },
    { "id": 1, "name": "Game", "volume": 0.8, "muted": false, "effects": { "boost": true, "boost_gain": 6.0 } },
    { "id": 2, "name": "Chat", "volume": 0.6, "muted": false, "device": "ecran" },
    { "id": 3, "name": "Media", "volume": 0.5, "muted": false },
    { "id": 4, "name": "Aux", "volume": 1.0, "muted": false },
    { "id": 5, "name": "Micro", "volume": 1.0, "muted": false }
  ],
  "apps": { "hades": { "channel": 1, "trim": 1.0 } },
  "microphone": { "cable": "memento.micro" },
  "check_updates": false
}
JSON
    play hades 0.4
    play discord 0.5
    play firefox 0.6
    play voix 0.3 salle
    sleep 1
    "$program" > target/essai/linux.txt 2>&1 &
    memento=$!
    sleep 10
    pactl list short sinks
    pactl list short sink-inputs
    ${CAPTURE:-import -window root} target/essai/linux.png
    cat target/essai/linux.txt
    test "$(pactl list short sinks | grep -c memento)" = 5
    pactl list short sources | grep -q memento.micro.source
    kill -9 "$memento"
    sleep 2
    echo "Après l'arrêt brutal :"
    pactl list short sinks
    pactl list short sink-inputs
    test "$(pactl list short sinks | grep -c memento)" = 0
    test "$(pactl list short sink-inputs | wc -l)" = 4
    exit
fi

if [ $# -gt 0 ]; then
    # Un seul essai : serveur, programme des tests, nom du test. Ou serveur, puis une commande
    # à lancer sur l'écran virtuel.
    screen=${DISPLAY:-}
    start_server "$1"
    if [ "$2" = -- ]; then
        shift 2
        if [ -n "$screen" ]; then export DISPLAY="$screen"; fi
        "$@"
        exit
    fi
    # Sans le mot de passe du serveur, l'identité de l'utilisateur doit suffire.
    if [ "$1" = pulseaudio-lie ]; then rm -f "$PULSE_COOKIE" "$XDG_CONFIG_HOME/pulse/cookie"; fi
    timeout 100 "$2" --ignored --exact --nocapture "audio::linux::tests::$3"
    exit
fi

cargo test --locked --lib --no-run
program=$(cargo test --locked --lib --no-run 2>&1 | sed -n 's/.*Executable.*(\(.*\))/\1/p')
logs=$(mktemp -d)
for server in $servers; do
    for name in $tests; do
        (bash "$0" "$server" "$program" "$name" > "$logs/$server-$name" 2>&1 || touch "$logs/echec") &
    done
done
wait
tail -n +1 "$logs"/*
test ! -e "$logs/echec"
