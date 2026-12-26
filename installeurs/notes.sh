#!/bin/sh
# Texte de la release : la section de CHANGELOG.md qui porte cette version, puis l'installation.
#   installeurs/notes.sh 1.2.3
set -eu
version=${1:?version manquante}
cd "$(dirname "$0")/.."

notes=$(awk -v version="$version" '/^## / { found = ($2 == version); next } found' CHANGELOG.md)
if [ -z "$(printf %s "$notes" | tr -d '[:space:]')" ]; then
    echo "CHANGELOG.md n'a pas de section « ## $version » : y décrire cette version." >&2
    exit 1
fi
printf '%s\n' "$notes"
# Memento n'affiche pas ce qui suit ce repère.
cat <<FIN

<!-- installation -->
---

### Installer

| Système | Fichier |
| --- | --- |
| Windows 10 ou 11 | \`Memento-$version-Windows.exe\` |
| macOS 11 ou plus récent, Apple et Intel | \`Memento-$version-macOS.dmg\` |
| Linux x86_64 | \`Memento-$version-Linux-x86_64.run\`, à lancer avec \`sh\` |

Memento n'a pas de certificat payant, le premier lancement affiche donc un avertissement :

- **Windows** : « Informations complémentaires », puis « Exécuter quand même ».
- **macOS** : glisser Memento dans Applications et l'ouvrir une fois, puis Réglages Système > Confidentialité et sécurité > « Ouvrir quand même ».

Déjà installé ? Memento se met à jour tout seul, depuis l'application. Les fichiers \`.gz\` lui servent à cela.
FIN
