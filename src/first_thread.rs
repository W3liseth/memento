//! Départ du programme d'essai sous macOS.
//!
//! macOS réserve les fenêtres et les raccourcis au premier fil, et `cargo test` n'y lance jamais
//! un essai. `installeurs/essai-macos-programme.sh` fait donc commencer le programme ici.

use std::ffi::{c_char, c_int};

use crate::{capture, hotkey, overlay};

const TRIALS: [(&str, fn()); 4] = [
    ("capture::tests::a_fake_game", capture::tests::a_fake_game),
    (
        "capture::tests::a_notice_never_shows_in_a_recording",
        capture::tests::a_notice_never_shows_in_a_recording,
    ),
    (
        "hotkey::macos::tests::shortcuts_work_whatever_has_the_keyboard",
        hotkey::macos_tests::shortcuts_work_whatever_has_the_keyboard,
    ),
    (
        "overlay::macos::tests::a_notice_replaces_the_previous_one_then_leaves",
        overlay::macos_tests::a_notice_replaces_the_previous_one_then_leaves,
    ),
];

// SAFETY: départ que Rust donne à tout programme, sous la forme que le C attend.
unsafe extern "C" {
    // Son nom complet : Rust refuse une seconde déclaration de `main`.
    #[link_name = "\u{1}_main"]
    fn main(count: c_int, arguments: *const *const c_char) -> c_int;
}

/// Lance ici l'essai nommé sur la ligne de commande s'il demande le premier fil ; sinon,
/// `cargo test` commence comme d'habitude. Un essai raté arrête le programme sur une erreur.
// SAFETY: aucun autre symbole ne porte ce nom.
#[unsafe(no_mangle)]
extern "C" fn memento_first_thread(count: c_int, arguments: *const *const c_char) -> c_int {
    let wanted = std::env::args().find_map(|argument| {
        let mut trials = TRIALS.iter();
        trials.find(|(name, _)| *name == argument)
    });
    let Some((name, trial)) = wanted else {
        // SAFETY: arguments reçus de macOS, rendus tels quels ; `main` n'est appelé qu'ici.
        return unsafe { main(count, arguments) };
    };
    trial();
    println!("test {name} ... ok");
    0
}
