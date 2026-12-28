# Règles du projet Memento

Mixeur audio par canaux et replay vidéo instantané, en Rust avec egui. Ce fichier dit comment travailler ici ; ce que fait l'application est dans [README.md](README.md).

## Trois systèmes, toujours

**Chaque fonctionnalité doit être adaptée à Windows, macOS et Linux.** Elle n'est pas terminée tant qu'elle ne marche pas, et n'a pas été essayée, sur les trois.

- Prévoir les trois dès la conception : ce qui est commun d'abord, puis ce que chaque système apporte.
- Un correctif aussi : chercher si le même défaut existe sur les deux autres.
- Linux compte deux affichages (X11 et Wayland) et deux serveurs de son (PipeWire et PulseAudio). macOS compte deux processeurs (Apple et Intel).
- Si un système ne permet vraiment pas quelque chose : ne pas montrer un réglage sans effet, dire pourquoi à l'utilisateur, et l'écrire dans le tableau « Systèmes » et les « Limites » de `README.md`. « Pas encore fait » n'est pas une raison.

Dans le code :

- Un fichier par système à côté du module commun : `windows.rs`, `macos.rs`, `linux.rs` (ou `unix.rs` pour ce que les deux derniers partagent), ou des dossiers de même nom. `mod.rs` porte ce qui est commun et choisit avec `#[cfg]`.
- Les trois offrent les mêmes noms et les mêmes signatures : l'appelant ne sait pas sur quel système il tourne.
- Les dépendances propres à un système vont dans sa section `[target.'cfg(…)'.dependencies]` de `Cargo.toml`.

## Ne jamais gêner le jeu

Memento tourne pendant que l'utilisateur joue. Toute modification de la capture, du son ou du tampon respecte ceci :

- Les threads qui filment ou écoutent n'attendent ni le disque, ni le réseau, ni un verrou tenu longtemps. Seul le thread `tampon` écrit les segments (`src/capture/store.rs`).
- Un travail de fond (export, analyse) appelle `system::step_aside()` et laisse du temps au disque (`Writer::discreetly`).
- Toute boucle qui vide une file vérifie l'arrêt demandé à chaque tour. Une prise de son trop en retard s'abandonne et se rouvre (`Backlog`), notamment après une mise en veille.
- Les threads du son prennent la priorité prévue par le système.
- Ne pas copier d'images qui ne serviront pas, ni redessiner l'interface plus que nécessaire pendant une partie.
- Un son coupé, repris ou additionné ne doit pas claquer : raccords adoucis (`Joint`), somme limitée (`Mix`).
- Une optimisation se mesure avant et après, dans les mêmes conditions. Vérifier que les deux programmes comparés sont bien différents, et dire quand l'écart reste dans le bruit.

Mesure à relancer après une modification du tampon ou de l'export (écrit une dizaine de Go) :

```sh
cargo test an_export_does_not_hold_up -- --ignored --nocapture
```

## Code

- Commentaires, textes de l'interface, messages d'erreur, documentation et messages de commit en **français**. Noms de fonctions, de types et de tests en anglais.
- Un commentaire dit pourquoi, pas ce que la ligne fait déjà comprendre.
- `// SAFETY:` au-dessus de chaque bloc `unsafe`, avec la raison pour laquelle il est correct.
- Erreurs avec `anyhow` et `.context(…)`. Pas de `unwrap()` hors des tests ; `expect` seulement pour ce qui ne peut pas arriver.
- L'utilisateur voit une phrase claire et ce qu'il peut faire, jamais un code d'erreur seul.
- Fins de ligne LF.
- Un ancien fichier de réglages reste lisible : tout nouveau champ a une valeur par défaut (`#[serde(default)]`).
- Pas de dépendance nouvelle sans besoin réel. Sa licence est ajoutée aux textes livrés si elle l'exige.
- Pas de code provisoire, d'essai abandonné ni de variable de mise au point dans un commit.

## Interface

- Identité propre à Memento : s'inspirer d'autres logiciels, ne pas les copier.
- Les couleurs viennent du thème (`src/ui/theme.rs`), que l'utilisateur personnalise : jamais de couleur en dur.
- Réutiliser les éléments de `src/ui/widgets.rs`.
- Les annonces par-dessus le jeu n'apparaissent jamais dans les vidéos.
- Contrôler une modification visuelle sur une image de l'application, pas seulement à la compilation.

## Vérifier

Avant chaque envoi :

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --target aarch64-apple-darwin -- -D warnings
cargo clippy --all-targets --target x86_64-apple-darwin -- -D warnings
cargo test
```

Les deux vérifications pour macOS marchent aussi depuis Windows, après `rustup target add`. Linux se vérifie sous Linux, dans WSL ou par la CI. `.github/workflows/ci.yml` refait tout sur les trois systèmes, essaie le son, les clips et les installeurs : **les trois doivent être au vert.**

Une correction vient avec un test qui échoue sans elle, dès que c'est possible. Les tests marqués `#[ignore]` disent ce qu'ils demandent (écran, micro, serveur de son…).

Un essai ne touche pas à l'ordinateur de celui qui le lance :

- `MEMENTO_DATA_DIR` désigne toujours un dossier à part : ni ses réglages ni ses clips ne sont modifiés.
- Pas d'enregistrement du micro ni du son du PC sans nécessité (`record_mic: false`, `record_system_audio: false`), et rien n'en est gardé.
- Pas de son audible, de changement de volume ou de sortie, de vol du focus ni de modification du presse-papiers. Sous Linux : serveur de son et serveur X à part.
- Ne pas arrêter un Memento déjà ouvert. Sous Windows, il verrouille `target\release\memento.exe` : compiler ailleurs avec `CARGO_TARGET_DIR`.
- Effacer ce que l'essai a créé, et seulement cela.

## Envoyer et publier

- Travailler sur une branche. Un envoi sur une branche lance la CI et ne publie rien.
- **Un envoi sur `master` avec une nouvelle `version` publie pour tous les utilisateurs** : seulement avec l'accord explicite du propriétaire.
- Publier : changer `version` dans `Cargo.toml`, décrire la version dans `CHANGELOG.md` sous `## <version>`, puis envoyer sur `master`.
- `CHANGELOG.md` s'affiche dans l'application : écrire pour l'utilisateur, ce qui change pour lui, sans détail technique.
- Mettre à jour `README.md` dans le même envoi que ce qu'il décrit.
- Ne pas renommer les fichiers `memento-*.gz` d'une release : la mise à jour intégrée les cherche.
- Le dépôt est public : pas de donnée personnelle, de chemin d'utilisateur, de clé ni de capture d'écran privée.
