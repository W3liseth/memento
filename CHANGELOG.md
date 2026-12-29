# Nouveautés

Une section par version, la plus récente en premier. La CI publie la section qui porte le numéro de `Cargo.toml`, et l'application l'affiche.

## 0.3.2

- **« Memento Game » par défaut** : si ce n'est pas la sortie par défaut de l'ordinateur, Memento propose de la choisir, en un clic. Votre casque ou vos enceintes ne changent pas. La croix remet la question à l'ouverture suivante, « Ne plus proposer » l'écarte pour de bon.
- **Les canaux font toujours partie des périphériques de l'ordinateur** : la section « Canaux » des réglages disparaît. Sous Windows, s'il manque le pilote audio, Memento propose de l'installer en haut de la fenêtre.

## 0.3.1

- **Changer de sortie quand un canal est la sortie par défaut** : si « Memento Game », par exemple, est choisi dans les réglages de son de l'ordinateur, il le reste. Le raccourci et le menu de Master envoient le son vers l'appareil choisi depuis Memento, qui s'en souvient à l'ouverture suivante. De même pour le micro avec « Memento Micro ».

## 0.3.0

**Vos canaux apparaissent dans les réglages de son de l'ordinateur.** Sous Windows, un pilote audio est nécessaire : Windows demande l'accord d'un administrateur, une seule fois. Refuser n'enlève rien à ce qui marchait déjà.

- **Une sortie par canal** : « Memento Game », « Memento Chat », « Memento Media », « Memento Aux » et vos canaux se choisissent dans les réglages de son ou dans une application, qui est alors rangée dans ce canal. Sous Windows et Linux, le son y prend un léger retard ; la sortie habituelle reste directe. Sous macOS, si une autre application joue déjà dans ce canal, la nouvelle reste à ranger dans Mixage.
- **Memento Micro** : votre micro, avec ses effets, à choisir dans Discord ou dans un jeu. Plus besoin de câble virtuel sous Windows. Il n'existe pas sur macOS.
- **À la fermeture de Memento**, ces périphériques disparaissent et le son revient sur la sortie habituelle.
- **Réglages > Canaux** permet de les retirer ou de les remettre.

Il faut un processeur Intel ou AMD sous Windows, macOS 14.2 ou plus récent, ou PipeWire ou PulseAudio sous Linux.

## 0.2.0

**Le mixage et les clips arrivent sur macOS et Linux.** L'icône près de l'horloge, le démarrage automatique et la transparence restent propres à Windows.

- **Mixage sur macOS et Linux** : volume, sortie, niveau et effets de chaque canal. Il faut macOS 14.2 ou plus récent, ou PipeWire ou PulseAudio sous Linux. macOS demande d'abord l'autorisation d'enregistrer l'audio.
- **Clips sur macOS et Linux** : enregistrement, raccourci, annonces par-dessus le jeu, lecteur et éditeur. Il faut macOS 12.3 ou plus récent, et 14.2 pour le son des applications. Sous Wayland, c'est le bureau qui fait choisir l'écran et les raccourcis.
- **Le tampon démarre avec le jeu** : avec la source « Jeu au premier plan », il attend qu'un jeu soit lancé, puis s'arrête après sa fermeture. La barre du bas dit quel jeu est enregistré, et une annonce prévient quand le tampon devient actif.
- **Le jeu passe avant** : enregistrer un clip ne bloque plus la capture et laisse du disque au jeu. En contrepartie, un long clip met plus de temps à s'écrire : environ une demi-minute pour 5 minutes.
- **Son des clips** : plus de craquements quand le jeu et le micro sont forts ensemble, ni de claquement quand un son est coupé ou reprend.
- **Après une mise en veille** : Memento abandonne le son en retard au lieu d'occuper le processeur à le rattraper.
- **Changement de source** : choisir une autre fenêtre ne continue plus de filmer le jeu encore ouvert.
- **Nouveautés** : les notes de toutes les versions se relisent dans Réglages > Version.

## 0.1.1

- **Sorties audio** : changer de sortie avec le raccourci affiche toujours le nouveau périphérique et les canaux qui passent dessus, même quand Memento est au premier plan.

## 0.1.0

Première version publiée.

- **Mixage** : un volume par canal (Game, Chat, Media, Aux, Micro et les vôtres), avec égaliseur, boost et volume régulier.
- **Micro Studio** : une voix plus nette et sans bruit de fond.
- **Clips** : les dernières minutes de jeu s'enregistrent d'une touche.
- **Éditeur** : couper un clip et régler le son de chaque canal.
- **Mises à jour** : Memento se met à jour lui-même et montre ce qui change.

Sur macOS et Linux, Memento range les clips. Le reste n'existe pour l'instant que sous Windows.
