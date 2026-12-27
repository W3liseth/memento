#!/bin/sh
# Compile le programme d'essai et dit où il est. Il commence dans src/first_thread.rs, pour que les
# essais qui le demandent aient le premier fil.
set -eu
cargo rustc --locked --lib --profile test --message-format=json-render-diagnostics -- \
    -C link-arg=-Wl,-e,_memento_first_thread |
    jq -r 'select(.reason == "compiler-artifact" and .profile.test and .executable != null) | .executable' | tail -1
