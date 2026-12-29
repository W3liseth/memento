# Memento

Mixeur audio par canaux et replay vidéo instantané, en Rust avec egui.

## Installer

Les installeurs sont sur la [page des versions](https://github.com/W3liseth/memento/releases/latest). Memento s'installe sans droits d'administrateur. Sous Windows, seul le pilote audio qui ajoute les [canaux aux périphériques de son](#canaux-dans-le-système) demande un accord ; le refuser n'empêche rien d'autre de marcher, et Memento le repropose à chaque ouverture.

| Système | Fichier | Emplacement |
| --- | --- | --- |
| Windows 10 2004 ou plus récent | `Memento-…-Windows.exe` | `%LOCALAPPDATA%\Programs\Memento` |
| macOS 11 ou plus récent, Apple et Intel | `Memento-…-macOS.dmg`, à glisser dans Applications | `/Applications` |
| Linux x86_64 (glibc 2.35 : Ubuntu 22.04, Debian 12…) | `sh Memento-…-Linux-x86_64.run` | `~/.local/opt/memento` |

**Memento n'a pas de certificat payant : Windows et macOS affichent un avertissement au premier lancement.** Sous Windows, « Informations complémentaires » puis « Exécuter quand même ». Sous macOS, ouvrir Memento une fois, puis Réglages Système > Confidentialité et sécurité > « Ouvrir quand même ».

Pour désinstaller : les applications installées de Windows, la corbeille de macOS, ou le même fichier `.run` suivi de `--desinstaller`. Les clips et les réglages restent. Sous Windows, retirer le pilote audio redemande l'accord d'un administrateur.

### Mises à jour

Memento demande à GitHub s'il existe une nouvelle version, à l'ouverture puis toutes les 6 heures. Un bouton « Mise à jour » apparaît alors en bas du menu latéral : il montre les nouveautés, télécharge le programme, le vérifie, le remplace et rouvre Memento. Rien ne s'installe sans ce clic, et le tampon en cours est perdu au redémarrage. Si le pilote audio manque ou a changé, Windows demande l'accord d'un administrateur à la réouverture.

La recherche automatique se coupe dans Réglages > Version. Les notes de toutes les versions s'y relisent.

## Systèmes

Le mixage, l'enregistrement et le lecteur existent sous Windows (10 2004 ou plus récent), macOS et Linux. La suite de ce document décrit la version Windows ; ce qui change ailleurs est dans [Mixage sous macOS](#mixage-sous-macos), [Mixage sous Linux](#mixage-sous-linux), [Clips sous macOS](#clips-sous-macos) et [Clips sous Linux](#clips-sous-linux).

| | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Mixage et effets | oui | macOS 14.2 ou plus récent | avec PipeWire ou PulseAudio |
| Canaux parmi les périphériques du système | oui, avec le pilote livré ; pas sur un processeur ARM | macOS 14.2 ou plus récent | avec PipeWire ou PulseAudio |
| Micro virtuel « Memento Micro » | oui, avec le même pilote | non : câble virtuel à installer | oui |
| Micro Studio | oui | oui | oui |
| Tampon et clips | oui | macOS 12.3 ou plus récent ; son des applications : 14.2 | X11, ou Wayland avec le partage d'écran du bureau |
| Raccourcis globaux | oui | oui | X11, ou Wayland si le bureau les propose |
| Annonce par-dessus le jeu | oui | oui | oui, sauf quand un écran entier est filmé |
| Lecteur, éditeur et liste des clips | oui | oui | oui |
| Couleurs de l'interface | oui | oui | oui |
| Barre de titre intégrée, transparence, zone de notification, démarrage automatique | oui | non | non |
| Place de la fenêtre retrouvée | écran, position et taille | taille | taille |

## Compiler

```powershell
cargo run --release
```

Le programme autonome est `target\release\memento.exe` sous Windows, `target/release/memento` ailleurs. Il faut Rust 1.95 ou plus récent, et :

- **Windows** : les outils C++ de Visual Studio.
- **macOS** : `xcode-select --install`.
- **Linux** (Debian, Ubuntu) : `sudo apt install build-essential`. À l'usage, une session X11 demande `libxkbcommon-x11-0`, presque toujours déjà là ; la corbeille passe par `gio` et l'ouverture des clips par `xdg-open`.

### Publier une version

1. Changer `version` dans `Cargo.toml`.
2. Décrire la version dans `CHANGELOG.md`, sous un titre `## <version>`. C'est ce texte que l'application affiche.
3. Envoyer sur `master`.

`.github/workflows/ci.yml` vérifie, teste, compile et crée les installeurs des trois systèmes à chaque envoi, puis les essaie. Si la version de `Cargo.toml` n'est pas encore publiée, il crée la release `v<version>`. Sans section dans `CHANGELOG.md`, il échoue dès le départ.

Les scripts sont dans `installeurs`. Les fichiers `memento-*.gz` de la release servent à la mise à jour intégrée : ne pas les renommer ni les retirer.

## Mixage

Six canaux de base : Master, Game, Chat, Media, Aux et Micro. Le bouton `+` à droite en ajoute d'autres, avec un nom et une icône. Le menu `…` d'un canal ajouté permet de changer les deux.

- Chaque application qui joue du son apparaît sous un canal. La glisser vers un autre canal pour la déplacer, cliquer dessus pour son volume propre.
- Les jeux, messageries et lecteurs connus sont rangés automatiquement. Le reste attend sous Master, « Sans canal ».
- L'icône de lien fait suivre à un canal la sortie de Master. Cliquer dessus, ou choisir un périphérique dans la liste d'à côté, le détache.
- « Raccourci de sortie » définit les touches qui passent Master à la sortie suivante, même en jeu. Aucun raccourci n'est défini au départ. Les canaux liés suivent, les autres gardent leur sortie. Une annonce par-dessus le jeu donne la nouvelle sortie et les canaux qui passent dessus ; elle se coupe avec celle des clips.
- « Périphériques » masque ceux dont on ne se sert pas : ils disparaissent des listes et le raccourci les saute. Un périphérique en service ne peut pas être masqué. Windows continue de les voir, et peut toujours en choisir un lui-même.
- Le curseur sous Game et Chat baisse l'un au profit de l'autre.
- Master et Micro règlent les périphériques par défaut du système, sauf quand ce sont ceux de Memento : voir ci-dessous.
- La barre d'un canal se remplit jusqu'au niveau qui en sort réellement, volume compris : elle ne dépasse jamais la poignée.
- Double-clic sur un fader : retour à 100 %. La molette et les flèches fonctionnent aussi.

### Canaux dans le système

Chaque canal, sauf Master, est aussi une sortie de l'ordinateur : « Memento Game », « Memento Chat »… Elles se choisissent dans les réglages de son ou dans une application, Discord par exemple, qui est alors rangée dans ce canal. « Memento Micro » est un micro : le vôtre, avec ses effets.

- Ces périphériques n'existent que quand Memento est ouvert, et suivent les canaux ajoutés ou renommés. Fermé, les applications retournent à la sortie habituelle.
- Rien n'oblige à s'en servir : une application restée sur la sortie habituelle se range et se règle dans Memento comme avant, sans aucun retard.
- **Une application qui joue dans l'une de ces sorties s'entend avec un léger retard sous Windows et Linux**, environ 50 ms, même sans effet : Memento reçoit le son puis le rejoue. Pour un jeu où le temps de réaction compte, laisser la sortie habituelle. Sous macOS, elle joue directement.
- Une application qui a choisi elle-même « Memento Chat » dans ses réglages y joue tant qu'elle n'en change pas : la déplacer depuis Memento ne suffit pas toujours.
- Prendre un canal comme sortie par défaut de l'ordinateur est possible : ce qui n'a pas encore de canal va dans celui-là. Changer de sortie dans Memento, dans Master ou avec le raccourci, laisse alors ce réglage tel quel : Memento envoie le son vers la sortie choisie, et s'en souvient à l'ouverture suivante. De même pour le micro avec « Memento Micro ».
- Tant que « Memento Game » n'est pas la sortie par défaut, Memento propose de l'y mettre, en haut de la fenêtre. Le son garde sa vraie sortie. La croix remet la question à l'ouverture suivante, « Ne plus proposer » l'écarte pour de bon.

Windows demande pour cela un pilote. Memento contient celui de [Synchronous Audio Router](https://github.com/eiz/SynchronousAudioRouter) (licence MIT), signé par Microsoft, sans le modifier. L'installeur le met en place, de même que la première mise à jour vers une version qui le contient. S'il manque encore, Memento propose de l'installer en haut de la fenêtre.

### Effets par canal

Chaque canal a son onglet en haut de la page, que le bouton à côté de son nom ouvre aussi. Un point sur l'onglet signale des effets allumés. Ceux de Master s'ajoutent à ceux de chaque canal.

- **Égaliseur** : neuf préréglages (FPS compétitif, Film, Nuit…), cinq points à déplacer et trois curseurs Basses, Voix et Aigus. Sur un point, la molette change la largeur de bande et un double-clic le remet à zéro.
- **Boost de volume** : jusqu'à +12 dB. Un limiteur empêche la saturation.
- **Volume régulier** : remonte les passages discrets et retient les trop forts.
- **Largeur stéréo** : écarte ou rapproche la gauche et la droite.

**Un effet allumé retarde le son du canal de 50 à 100 ms, selon la sortie.** L'essentiel vient de Windows : Memento doit capter le son de l'application avant de le rejouer. Tout éteindre rend le son direct, à préférer pour un jeu où le temps de réaction compte.

### Micro Studio

Sur l'onglet Micro, « Micro Studio » coupe les grondements, réduit le bruit de fond, réchauffe la voix, adoucit les S et tient un volume constant. L'égaliseur du micro a six préréglages de voix.

- Les clips enregistrent le micro traité, sans rien installer.
- Pour que Discord ou un jeu l'entende, y choisir « Memento Micro ». Sans le pilote audio de Memento, un câble virtuel comme [VB-CABLE](https://vb-audio.com/Cable/) convient aussi : le choisir dans « Envoyer aussi vers », puis prendre la sortie du même câble comme micro dans Discord.
- « S'écouter » fait entendre le résultat, et se coupe en quittant l'onglet. À utiliser au casque.

### Mixage sous macOS

macOS n'a pas de volume par application. Memento capte donc le son de l'application, coupe l'original et le rejoue avec les réglages de son canal, sur la sortie choisie. Une application dont le canal ne change rien (volume à 100 %, aucun effet, sortie habituelle) joue directement : Memento ne fait que mesurer son niveau.

- **Autorisation** : à la première application qui joue, macOS demande d'autoriser l'enregistrement de l'audio système. Sans elle, rien n'est coupé et aucun réglage par application n'agit. Elle se change dans Réglages Système > Confidentialité et sécurité. Memento n'a pas de certificat Apple : macOS peut la redemander après une mise à jour.
- macOS affiche son témoin d'enregistrement audio tant que Memento écoute une application. Memento ne garde aucun de ces sons.
- Il faut lancer `Memento.app`. Démarré depuis un terminal, le programme dépend de l'autorisation du terminal.
- Avant macOS 14.2, seuls le volume général, le micro et le choix de la sortie fonctionnent.
- Les sorties « Memento Game »… sont des périphériques agrégés, visibles aussi dans Configuration audio et MIDI. Une sortie à plusieurs appareils ne peut pas en faire partie : Memento le signale.
- macOS ne dit pas quelle application joue dans la sortie d'un canal. Memento la reconnaît au moment où elle s'y met. Si une autre s'en sert déjà, ou si plusieurs démarrent ensemble, elle s'entend normalement mais reste à ranger à la main.
- macOS ne laisse pas une application créer un micro sans pilote. Le micro traité passe par un câble virtuel comme [BlackHole](https://existential.audio/blackhole/), ou s'entend avec « S'écouter ». Le niveau du micro ne s'affiche que dans ces deux cas : le lire demande de l'ouvrir.
- Une sortie sans réglage de volume, comme beaucoup d'écrans, ne peut pas être réglée par Master.
- Si Memento s'arrête, même brutalement, macOS rend leur son aux applications.

### Mixage sous Linux

Memento s'adresse au serveur de son du bureau : PipeWire avec `pipewire-pulse`, celui des distributions récentes, ou PulseAudio. Il n'y a rien à installer ni à autoriser.

- Sans effet, Memento règle le volume et la sortie que le serveur donne déjà à chaque application : le son n'a aucun retard, et le mélangeur du bureau montre les mêmes valeurs.
- **Un effet allumé retarde le son du canal d'environ 50 ms, plus selon la sortie.** Les applications du canal passent alors par la sortie virtuelle du canal, « Memento Game » par exemple.
- **Micro traité** : choisir « Memento Micro » dans Discord ou le jeu. Memento crée ce micro, sans câble virtuel à installer.
- Quand une application se met à jouer dans la sortie d'un canal, le tout début du son peut manquer, environ 0,2 seconde.
- Le niveau du micro ne s'affiche que si une application s'en sert.
- Avec les volumes liés de PulseAudio (`flat-volumes = yes`), tous les canaux passent par une sortie virtuelle, même sans effet : baisser une application baisserait sinon toute la sortie.
- Une application qui interdit au serveur de la déplacer garde sa sortie, et ses effets ne s'appliquent pas.
- Les jeux lancés par Steam vont dans Game, y compris ceux de Windows avec Proton.
- Si Memento s'arrête brutalement, un second processus `memento` remet les applications sur leur sortie et retire les sorties virtuelles. Chacune garde le volume choisi dans Memento.
- Une application qui parle directement à la carte son, ou à JACK, n'est pas vue.

## Tampon et clips

Le tampon garde en permanence les dernières minutes, et le raccourci (Ctrl + F9 au départ) les enregistre en MP4. L'interrupteur en bas à gauche le met en pause jusqu'à la fermeture de Memento.

Avec la source « Jeu au premier plan », choisie au départ, il attend qu'un jeu soit lancé, dit lequel il enregistre, et s'arrête 10 secondes après sa fermeture. Tant qu'il attend, rien n'est enregistré et l'interrupteur est seulement cerclé. Un jeu est reconnu s'il occupe tout l'écran, s'il est installé dans un dossier de jeux (Steam, Epic, GOG…) ou si son application est rangée dans le canal Game. Quitter le jeu des yeux n'arrête rien.

Avec un écran ou une fenêtre, il démarre dès l'ouverture de Memento. Si la source est une fenêtre pas encore ouverte, il réessaie toutes les 5 secondes.

La section Clips liste les enregistrements : recherche, filtre par jeu, favoris, renommage, corbeille. Les réglages de capture sont en haut, sur une ligne de menus déroulants :

- la source (jeu, écran ou fenêtre), la durée du tampon (15 s à 20 min) et l'image (qualité, résolution, images par seconde, curseur) ;
- le son enregistré, le raccourci, puis le dossier des clips et ce qui signale un enregistrement.

La qualité fixe le débit vidéo, donc la netteté et le poids. En 1440p à 60 i/s, « Très élevée » vise 120 Mbit/s, soit jusqu'à 4,5 Go pour 5 minutes, et « Élevée » 80 Mbit/s.

Une annonce s'affiche par-dessus le jeu quand le tampon démarre et quand un clip est enregistré. Elle est exclue des captures d'écran de Windows, donc absente des vidéos. Elle ne peut pas s'afficher sur un jeu en plein écran exclusif : utiliser le mode fenêtré sans bordure.

Le jeu passe avant : un clip s'écrit en laissant du temps au disque, et l'enregistrement continue pendant ce temps. Sur un SSD SATA, compter une demi-minute pour 5 minutes en 1440p, qualité élevée.

### Clips sous macOS

- **Autorisations** : macOS demande d'autoriser l'enregistrement de l'écran au premier démarrage du tampon, puis le micro s'il est enregistré. Elles se changent dans Réglages Système > Confidentialité et sécurité. Rouvrir Memento après avoir accordé celle de l'écran. macOS peut redemander de temps en temps s'il faut continuer.
- La puce vidéo du Mac encode ; à défaut, le processeur.
- Une application en plein écran n'est prise pour un jeu que si elle se dit jeu, ou si elle ne dit pas ce qu'elle est. Pour les autres, la ranger dans le canal Game.
- Le bouton d'arrêt que macOS affiche dans la barre des menus arrête le tampon. Le relancer depuis Memento.
- Sur un clavier de portable, F9 demande la touche `fn`, sauf réglage contraire de macOS.

### Clips sous Linux

- **X11** : jeux, fenêtres et écrans se choisissent dans Memento, sans autorisation.
- **Wayland** : Memento voit seul les jeux qui passent par XWayland, dont ceux de Proton. Pour le reste, « Choisir un écran ou une fenêtre… » ouvre le choix du bureau, par `xdg-desktop-portal` et PipeWire. L'accord est gardé pour les fois suivantes.
- **Raccourcis** : sous Wayland, c'est le bureau qui les donne, et il peut en choisir d'autres. S'il ne sait pas le faire, ils n'agissent que sur les fenêtres de XWayland.
- La carte graphique encode avec VA-API ; à défaut, le processeur, qui peut ne pas suivre à 60 i/s en haute résolution.
- Aucune annonce ne se montre tant qu'un écran entier est filmé : Linux ne sait pas l'exclure de l'image.

## Lecteur et éditeur

Cliquer sur un clip l'ouvre dans Memento.

- **Couper** : tirer les poignées de la frise, ou placer la tête de lecture et appuyer sur `I` (début) ou `O` (fin). « Enregistrer la coupe » crée un nouveau fichier à côté de l'original, qui n'est jamais modifié. L'image est recopiée sans perte.
- **Régler le son** : chaque canal qui a joué pendant le clip a sa piste, avec son volume de 0 à 200 %. Si un volume change, la coupe ne contient plus qu'un seul mixage, et une piste coupée n'y est plus.
- **Copier** : met le fichier dans le presse-papiers, à coller dans Discord ou un dossier.

| Touche | Action |
| --- | --- |
| Espace | Lire ou mettre en pause |
| ← → | Image précédente ou suivante |
| Maj + ← → | 5 secondes en arrière ou en avant |
| Origine, Fin | Début ou fin de la coupe |
| I, O | Placer le début ou la fin de la coupe |
| F, M | Plein écran, muet |
| Échap | Quitter le plein écran, puis l'éditeur |

**Une coupe peut contenir jusqu'à 2 secondes d'images avant son début**, cachées à la lecture : une vidéo ne peut être recopiée qu'à partir d'une image complète. Un logiciel de montage peut les retrouver.

**Avec un écran pour source, tout ce qui s'y affiche est filmé**, messages et notifications compris. « Jeu au premier plan » et « Fenêtre » ne filment qu'une application.

## Réglages

- **Couleur d'accentuation** : huit couleurs proposées, ou la sienne avec `+`. Elle s'applique aussi à l'annonce affichée sur le jeu. Une couleur trop sombre est éclaircie pour rester lisible.
- **Couleur de fond** : huit fonds proposés, ou le sien avec `+`. Les cartes et les textes secondaires s'y accordent. Un fond trop clair est assombri pour que le texte reste lisible.
- **Effet de transparence** : laisse voir, floue, ce qui se trouve derrière la fenêtre, barre de titre comprise. « Intensité » règle sa force. Il demande Windows 11, une carte graphique compatible DirectX 12 et « Effets de transparence » activé dans Windows.
- **Garder Memento dans la zone de notification** : fermer la fenêtre laisse tourner le tampon, les raccourcis et les canaux. Cliquer sur l'icône rouvre la fenêtre ; le clic droit propose de clipper, de mettre le tampon en pause ou de quitter.
- **Démarrer avec Windows** : la fenêtre s'ouvre avec la session, ou reste dans la zone de notification si l'option précédente est active. L'inscription vise l'exécutable en cours : la refaire si on le déplace.

Ces trois interrupteurs sont désactivés au départ.

- **Chercher les mises à jour automatiquement** : activé au départ, voir [Mises à jour](#mises-à-jour).

Memento se rouvre là où il était : même écran, même taille, agrandi ou non, sur la même page. Si l'écran a été débranché, la fenêtre revient sur le plus proche.

## Limites

- Les sorties des canaux sont en stéréo : il n'y a pas de son spatial 7.1.
- Le pilote audio de Windows est récent et peu répandu. En cas de souci, le retirer en désinstallant Memento.
- Pour appliquer des effets, Memento rend l'application presque muette et rejoue son son lui-même. S'il s'arrête brutalement, un second processus `memento.exe` rend son volume à l'application. Après une coupure de courant, c'est l'ouverture suivante de Memento qui s'en charge.
- Les effets ne touchent pas les sons système.
- Le choix de sortie par application passe par une interface non documentée de Windows, celle qu'utilise le mélangeur de volume. Une mise à jour de Windows peut la casser ; l'application l'affiche alors.
- SteelSeries Sonar déplace lui aussi les applications entre ses sorties. Pour éviter que les deux se contredisent, n'en laisser qu'un gérer les canaux.
- Le lecteur lit les MP4 en H.264 avec du son AAC stéréo à 48 kHz, dont les clips de SteelSeries. Les autres s'ouvrent avec le lecteur de Windows.
- L'éditeur n'ajoute pas de texte sur la vidéo et ne publie pas les clips en ligne.
- Un raccourci déjà pris par un autre logiciel est signalé à côté de son réglage.

## Fichiers

| Contenu | Windows | macOS | Linux |
| --- | --- | --- | --- |
| Réglages (`config.json`) | `%APPDATA%\Memento` | `~/Library/Application Support/Memento` | `~/.config/memento` |
| Tampon en cours (effacé à l'arrêt) | `%LOCALAPPDATA%\Memento\buffer` | `~/Library/Caches/Memento/buffer` | `~/.cache/memento/buffer` |
| Clips | `Vidéos\Memento\<Jeu>` | `~/Movies/Memento/<Jeu>` | `Vidéos/Memento/<Jeu>` |

`MEMENTO_DATA_DIR` redirige le tout vers un dossier de test, et `MEMENTO_UPDATE_URL` la recherche des mises à jour vers un autre serveur.

## Code

Les règles de travail (trois systèmes, performances, essais, publication) sont dans [CLAUDE.md](CLAUDE.md).

Ce qui dépend du système est dans des fichiers `windows`, `macos`, `linux` et `unix` (macOS et Linux), choisis à la compilation.

| Module | Rôle |
| --- | --- |
| `audio` | Sessions WASAPI, prises Core Audio ou serveur de son de Linux, volumes, routage par application, traitement du son |
| `driver` | Installation et retrait du pilote audio de Windows |
| `effects` | Réglages des effets et préréglages |
| `capture` | Capture (Windows Graphics Capture, ScreenCaptureKit, X11 ou portail), encodage H.264, tampon sur disque, export MP4 |
| `hotkey` | Raccourcis clavier globaux |
| `media` | Lecture et écriture MP4, AAC, lecteur, coupe |
| `overlay` | Annonce par-dessus le jeu |
| `tray` | Icône de la zone de notification, rappel de la fenêtre |
| `autostart` | Démarrage avec Windows |
| `window` | Place de la fenêtre, transparence, cadre sans la barre de titre de Windows |
| `update` | Recherche, téléchargement et mise en place d'une nouvelle version |
| `system` | Dossiers, horloge, instance unique |
| `logo` | Dessin du logo, partagé avec `build.rs` pour l'icône du programme |
| `library` | Liste des clips, vignettes, corbeille |
| `ui` | Interface egui |

```powershell
cargo test
```

Plusieurs tests sont ignorés par défaut : ils ouvrent le micro, sollicitent la carte graphique, modifient le routage audio, écrivent 5 Go, filment un écran, ou ont besoin d'un clip (`MEMENTO_TEST_CLIP`, et `MEMENTO_TEST_OUT` pour les fichiers produits) ou d'un fichier de mise à jour (`MEMENTO_TEST_PACKAGE`).

Les scripts `installeurs/essai-*` font tourner ces tests chez GitHub, avec des écrans et des sorties audio à part.

## Bibliothèques tierces

La version Linux contient les codecs FDK AAC de Fraunhofer et OpenH264, dont les licences sont dans `installeurs/licences-linux.txt` et installées avec Memento. Windows et macOS utilisent les leurs.
