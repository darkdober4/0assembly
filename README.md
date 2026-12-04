# 0ass

[![Licence](https://img.shields.io/badge/licence-MIT-blue.svg)](LICENSE)

0ass trouve les fonctions qui peuvent être optimisées. Il propose une
réécriture. Il mesure le gain. L'humain décide.

> Une optimisation non mesurée n'est pas une optimisation.

## Ce que 0ass ne fait pas

- Il ne modifie pas votre projet sans action explicite.
- Il ne commite rien.
- Il ne fusionne rien.
- Il ne pousse rien.

## Installation

Prérequis : Rust 1.88 ou plus.

```bash
git clone https://github.com/darkdober4/0assembly.git
cd 0assembly
cargo build --release
```

Binaires produits :

| Fichier | Rôle |
|---|---|
| `target/release/0ass.exe` | CLI |
| `target/release/0ass-gui.exe` | interface graphique |

## Démarrage

```bash
cd mon-projet
0ass init                      # écrit 0ass.toml
0ass scan --project . --no-bench
0ass gui
```

## Commandes

| Commande | Rôle |
|---|---|
| `0ass init` | écrit `0ass.toml` |
| `0ass scan` | scanne, mesure, écrit un rapport |
| `0ass report [--json]` | affiche le dernier rapport |
| `0ass gui` | ouvre l'interface |
| `0ass --version` | affiche la version |

Options : `--project <chemin>`, `--report <chemin>`, `--no-bench`, `--profile`, `--runs <n>`.

## Le profil : `0ass.toml`

```toml
[project]
name = "demo"
kind = "rust"                 # rust | generic | c | go | python | node
source_roots = ["src"]

[build]
command = "cargo build --release"
binary = "target/release/demo"

[run]
command = "target/release/demo --traiter fichier.txt"
warmup = 3
runs = 30

[verify]
check = ["cargo check"]       # l'interface compile ?
test  = ["cargo test"]        # le comportement est stable ?

[asm]
target_cpu = "generic"        # generic | native (AVX2/FMA)
full_export = false
keep_fallback = false
min_global_gain_pct = 1.0     # refuser un gain global estimé sous 1 % (0.0 = off)
```

## Les quatre actions de l'interface

Ordre normal : **Exporter** → choisir les fonctions `asm ✓` → **Assembleur**.

| Action | Portée | Modifie la source |
|---|---|---|
| `Exporter` | une fonction | non |
| `Exporter tout` | toutes les fonctions | non |
| `Assembleur` | une fonction | oui |
| `Mesurer` | une fonction | oui, avec restauration |

### Exporter

Écrit trois fichiers dans le rapport : l'assembleur `*.s`, le remplacement
`*_replacement.rs` et une note `*_notes.txt`. La source ne change pas.

`Exporter tout` fait la même chose pour toutes les fonctions. Il écrit
`autonomy.json` après chaque fonction.

### Assembleur

Remplace la fonction par une version assembleur. Garde la signature. Garde un
repli portable. Écrit la source seulement si la fonction est **autonome**.

### Mesurer

Construit, mesure, convertit, vérifie, mesure. Garde la conversion seulement si
le gain est fiable et significatif. Sinon, restaure la source.

## Fonction autonome

Une fonction est **autonome** si son code n'appelle aucun symbole extérieur.

Sont extérieurs :

| Cause | Exemple |
|---|---|
| allocation | `Vec::push`, `String::new` |
| monomorphisation | `Iterator::next`, `Vec<&str>::from_iter` |
| panique | `a[i]`, `.unwrap()` |
| autre fonction du projet | `config::load` |
| état global | tokio, thread-local |

Seules les fonctions autonomes se convertissent. Une fonction à appels
extérieurs s'exporte en référence, mais ne se lie pas seule.

`keep_fallback = true` compile le repli sur l'architecture cible. Ce repli
maintient les symboles dans le binaire. La conversion est vérifiée par un
`cargo build`. Si le lien échoue, la source est restaurée.

## Règles de compatibilité

1. **Interface** : la signature ne change pas. Le programme compile.
2. **Repli** : un chemin portable reste. Le programme tourne partout.
3. **Comportement** : les commandes `[verify]` passent avant et après.

Une règle cassée = un refus.

## Mesure

Protocole : médiane, MAD, effet minimum détectable (MDE).

| Seuil | Règle |
|---|---|
| bruit | ≤ 5 % |
| gain | > MDE |
| sinon | source restaurée |

Compter 30 exécutions minimum.

Quand `[run]` est renseigné, le scan profile aussi le projet (compteurs PGO,
via `llvm-profdata`) pour estimer la part de runtime de chaque fonction. Cette
part alimente l'impact global et la suggestion de cible. Le profilage est
**optionnel** : `0ass scan --profile` construit le projet en mode instrumenté
et exécute `[run]`. Sans ce flag, le scan reste statique et rapide ; `--no-bench`
désactive seulement le banc de mesure.

## PGO (optimisation par profil)

PGO optimise **tout le programme**. Il ne touche pas la source.

### PGO

Pour les programmes non interactifs.

1. Construit une référence et mesure.
2. Construit avec `-Cprofile-generate`.
3. Exécute `[run]`.
4. Fusionne le profil.
5. Reconstruit avec `-Cprofile-use`.
6. Copie `nom-MSVC.exe`.
7. Mesure.

### PGO (capture)

Pour les programmes interactifs (TUI).

1. Construit une version instrumentée.
2. Lance le programme dans une console.
3. Vous l'utilisez normalement, 30 à 60 secondes.
4. Vous le quittez.
5. 0ass fusionne le profil, reconstruit, copie `nom-MSVC.exe`, mesure.

Si le gain n'est pas significatif, 0ass restaure le binaire d'origine.

Si `[run]` pointe sur un workload synthétique, indiquez le binaire interactif
dans `[capture]` (sinon 0ass lance `[build].binary`) :

```toml
[capture]
build = "cargo build --release --bin mon-app"
binary = "target/release/mon-app.exe"
# args = "--demo"        # optionnel
```

### Prérequis PGO

- `llvm-profdata` : `rustup component add llvm-tools-preview`.
- Une toolchain avec `profiler_builtins`.
  Sous Windows, la cible GNU ne l'a pas. Utiliser MSVC :

```bash
rustup toolchain install stable-x86_64-pc-windows-msvc --component llvm-tools-preview
```

0ass choisit la toolchain automatiquement.

Sans `[run]`, 0ass cherche le binaire dans `target/release`, essaie `--help` ou
`--version` (timeout 5 s), puis écrit la commande trouvée dans `0ass.toml`.
Le résultat est marqué **profil approximatif**.

## Rapports

Les rapports sont écrits **hors du projet** :

```text
%LOCALAPPDATA%/0ass/reports/<projet>/<date>-runN/
├── manifest.json     # format d'échange
├── summary.md        # rapport lisible
├── autonomy.json     # convertibilité par fonction
├── logs/
├── asm/              # *.s, *_replacement.rs, *_notes.txt
└── pgo/              # profraw, merged.profdata
```

## Les langues

Le scan est générique. Il utilise un registre de descripteurs.

Ajouter une langue = ajouter une entrée dans `crates/zeroass_core/src/lang.rs`.

## Architecture

```text
crates/
├── zeroass_core/     # langues, scan, stratégies, profil, manifeste
├── zeroass_engine/   # campagne, mesure, asm, pgo
├── zeroass_cli/      # commande 0ass
└── zeroass_gui/      # interface egui
```

## Licence

MIT.
