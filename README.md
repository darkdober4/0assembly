# 0ass

[![Licence](https://img.shields.io/badge/licence-MIT-blue.svg)](LICENSE)

**0ass** repère, dans n'importe quel programme, les fonctions qui peuvent
gagner en vitesse — réécriture portable, SIMD, ou même assembleur — puis
**mesure** chaque proposition avant de la laisser à l'humain.

Le principe est simple : *une optimisation non mesurée n'est pas une
optimisation*. 0ass propose, l'humain décide, la machine mesure.

---

## Table des matières

- [Ce que 0ass ne fait pas](#ce-que-0ass-ne-fait-pas)
- [Installation et build](#installation-et-build)
- [Démarrage rapide](#démarrage-rapide)
- [Générer de l'assembleur (action Assembleur)](#générer-de-lassembleur-action-assembleur)
- [Structure des rapports](#structure-des-rapports)
- [Le profil projet : `0ass.toml`](#le-profil-projet-0ass.toml)
- [Règles de compatibilité](#règles-de-compatibilité)
- [Les langues](#les-langues)
- [La mesure](#la-mesure)
- [Les stratégies](#les-stratégies)
- [Commandes CLI](#commandes-cli)
- [Interface graphique](#interface-graphique)
- [Architecture](#architecture)
- [Licence](#licence)

---

## Ce que 0ass ne fait pas

| | |
|---|---|
| Il ne modifie jamais votre projet sans action explicite | l'action « Assembleur » écrit la source modifiée directement, après validation humaine |
| Il ne committe jamais un résultat | aucune intégration Git, aucune fusion, aucun push |

---

## Installation et build

```bash
# Cloner le dépôt
git clone https://github.com/darkdober4/0assembly.git
cd 0assembly

# Build en mode développement
cargo build

# Build en mode release (binaires optimisés)
cargo build --release

# Binaires produits :
#   target/release/0ass          (CLI)
#   target/release/0ass-gui      (GUI)
```

**Prérequis** : Rust stable 1.82+ (testé avec 1.100.0).

L'interface graphique utilise `eframe` (`egui`) et fonctionne sous Linux,
macOS et Windows.

---

## Démarrage rapide

```bash
cd /chemin/vers/mon/projet

# Écrire un fichier de profil
0ass init

# Scanner le projet (ne touche à rien)
0ass scan --project /chemin/vers/mon/projet --no-bench

# Lancer l'interface graphique
0ass gui
```

---

## Générer de l'assembleur (action Assembleur)

L'action **Assembleur** produit un fichier `.s` (assembleur x86_64) pour une
fonction sélectionnée dans le rapport de scan.

### Flux complet

1. **Scanner le projet** :
   ```bash
   0ass scan --project /c/Users/user/Desktop/zer0gh0st --no-bench
   ```
   Cela crée un dossier de rapport contenant `manifest.json` avec la liste des
   candidats (A1, A2, A3…).

2. **Ouvrir l'interface graphique** :
   ```bash
   0ass gui
   ```

3. **Sélectionner un candidat** dans la table de gauche (ex. `format_outcome`, `status`, `bytes`).

4. **Cliquer sur « Assembleur »** en haut à droite.

5. **Résultat** : un fichier assembleur est écrit dans :
   ```
   %LOCALAPPDATA%/0ass/reports/<projet>/<date>-runN/asm/<nom>_x86_64.s
   ```

### Ce qui se passe en coulisses

Pour chaque candidat, 0ass :

1. Lit le fichier source et extrait la fonction
2. Récupère tous les types (`struct`, `enum`, `trait`) nécessaires du dossier du projet
3. Résout itérativement les fonctions et modules manquants (`git_text`, `mods`, etc.)
4. Compile la fonction isolément avec `rustc --emit asm`
5. Extrait le corps assembleur du symbole généré
6. Écrit le fichier `.s` dans le dossier `asm/` du rapport

### Limites connues

- **Crates externes** (`anyhow`, `serde`, `tokio`, etc.) : une fonction qui
  dépend d'une crate externe ne peut pas être compilée isolément. 0ass affiche
  alors un message clair au lieu d'échouer en silence.
- **Fonctions async / const / génériques** : refusées (non réécrivables en asm).
- **Méthodes dans `impl` / `trait`** : refusées (contexte de classe).

---

## Structure des rapports

Le dossier de rapport est créé **hors du projet analysé** :

```text
%LOCALAPPDATA%/0ass/reports/<projet>/<date>-runN/
├── manifest.json     # format d'échange (moteur, GUI, outils externes)
├── summary.md        # rapport lisible par un humain
├── logs/             # journaux d'exécution
└── asm/              # fichiers assembleurs générés (*.s)
```

---

## Le profil projet : `0ass.toml`

C'est ce qui permet à 0ass de travailler avec **n'importe quel programme** :
il ne connaît pas tous les systèmes de build, il sait lire un profil.

```toml
[project]
name = "demo"
kind = "rust"                 # rust | generic | c | go | python | node
source_roots = ["src"]

[build]
command = "cargo build --release"
binary = "target/release/demo"

[run]
command = "target/release/demo"   # la plus petite charge qui exerce le code visé
warmup = 3
runs = 30

[verify]
check = ["cargo check"]       # l'interface reste compatible ?
test  = ["cargo test"]        # le comportement reste le même ?

# [bench]
# command = "cargo bench"

# Jeu d'instructions pour l'assembleur généré.
#   generic : portable partout (défaut)
#   native  : AVX2/FMA de la machine — gain réel sur les boucles de calcul,
#             protégé par une détection à l'exécution et un repli portable.
[asm]
target_cpu = "generic"
full_export = false   # true = remplacement écrit aussi pour les non autonomes
keep_fallback = false # true = garder le repli compilé (résout les appels externes)
```

## PGO (optimisation guidée par profil)

Le bouton **PGO** optimise **tout le programme** en un clic, sans modifier la
source :

1. build de référence + mesure ;
2. build `-Cprofile-generate` ;
3. exécution de la charge `[run]` (les exécutions produisent des `.profraw`) ;
4. `llvm-profdata merge` ;
5. rebuild `-Cprofile-use` ;
6. mesure après (gain, bruit, MDE).

**Mode capture** (`PGO (capture)`) : pour les programmes interactifs (TUI), 0ass
instrumente le binaire puis le lance dans une console dédiée. Utilisez-le
normalement (30–60 s de travail réel), quittez-le : le profil de **cette session**
sert au rebuild optimisé. Si aucune charge `[run]` n'existe, le gain n'est pas
mesurable ; sinon le binaire d'origine est **restauré automatiquement** quand le
gain n'est pas significatif (ou est une régression).

Sans `[run].command`, 0ass tente de le **découvrir** : binaire de `Cargo.toml`
dans `target/release`, puis essai de `--help` / `--version` (avec timeout de 5 s
pour ne jamais bloquer sur un programme interactif). La commande trouvée est
écrite dans `0ass.toml` et le résultat est marqué *profil approximatif*.

Prérequis : une charge représentative dans `[run].command`, et une toolchain qui
fournit `profiler_builtins` (MSVC sous Windows ; GNU ne le fournit pas).
`llvm-profdata` vient avec `rustup component add llvm-tools-preview`.

`keep_fallback = true` compile le repli portable **sur l'architecture cible**
(jamais exécuté, via `black_box(false)`). Ses dépendances restent alors dans le
binaire : les `call` de l'assembleur se résolvent à l'édition de liens. La
conversion est **vérifiée par un `cargo build`** ; en cas d'échec, la source est
restaurée.

L'export en lot écrit `autonomy.json` **au fur et à mesure** : une interruption ne
perd pas le travail déjà fait. Par défaut, le remplacement Rust n'est écrit que
pour les fonctions **autonomes** (les autres fichiers peuvent être volumineux et
ne se lieraient pas).

---

## Règles de compatibilité

**Le code réécrit doit rester compatible avec le reste du programme, et le
programme doit continuer de tourner.**

1. **Interface** — la signature de la fonction est inchangée : le reste du
   programme compile sans être touché.
2. **Repli** — un chemin portable subsiste : le binaire tourne même si le
   chemin optimisé n'est pas pris (CPU sans AVX, autre architecture, build
   portable).
3. **Comportement** — les commandes de `[verify]` passent **avant** et
   **après** la réécriture. Un test qui casse, c'est un refus, pas une discussion.

Ces trois points sont vérifiés mécaniquement, consignés dans le manifeste, et
affichés dans l'interface.

---

## Les langues

Le scan est **générique** : il s'appuie sur un registre de descripteurs
(35+ langages) et ne contient aucune logique propre à un langage.

| Famille | Langages |
|---|---|
| Systèmes | Rust, C, C++, C#, Go, Zig, D, Nim, Objective-C |
| JVM | Java, Kotlin, Scala, Groovy |
| Mobile | Swift, Dart |
| Web | JavaScript, TypeScript, PHP, Vue/Svelte (via JS/TS) |
| Scripts | Python, Ruby, Lua, Perl, R, Julia, MATLAB, Fortran |
| Fonctionnels | Haskell, OCaml, Erlang, Elixir |
| Coquilles | Bash, PowerShell, Cmd, SQL |

Ajouter une langue = ajouter une entrée dans le registre (`lang.rs`).

---

## La mesure

Trois niveaux, du plus fiable au plus informatif :

1. **micro-bench** (`criterion`, banc du projet) — la référence ;
2. **black-box** (temps du processus, entrelacé A-B-A-B) — le compromis par défaut ;
3. **profileur** (ETW, `perf`, `xctrace`) — un bonus, désactivé par défaut.

Le protocole A/B entrelace les exécutions (A-B-A-B) pour annuler la dérive de
la machine : 3 exécutions d'échauffement, 30 runs minimum, médiane et MAD.
Un bruit supérieur à 5 % rend la mesure **non fiable** et le résultat est
rejeté. L'effet minimum détectable (MDE) est indiqué à côté du gain.

---

## Les stratégies

| Stratégie | Cible | Risque UB | Gain typique |
|---|---|---|---|
| `bounds_elimination` | portable | low | 5 % – 35 % |
| `branchless` | portable | low | 2 % – 20 % |
| `alloc_hoist` | portable | low | 5 % – 40 % |
| `simd_portable` (`std::simd`) | portable | low | 20 % – 300 % |
| `intrinsics_simd` (`core::arch`) | par archi | medium | 30 % – 400 % |
| `asm_inline` (`asm!`) | par archi | high | variable |
| `measure_first` | portable | low | variable |

Le choix est conservateur : on part de la stratégie la plus sûre qui répond au
signal principal, et on n'atteint jamais l'assemblage sans mesure.

---

## Commandes CLI

```
0ass init                 écrit un 0ass.toml
0ass scan                 scan statique (+ banc si mesurable)
0ass report [--json]     relit le dernier rapport
0ass gui                  interface graphique
```

---

## Interface graphique

`0ass gui` ouvre une fenêtre à trois zones :

- **en haut** : le projet, les campagnes, le bouton *Assembleur* ;
- **à gauche** : la table des candidats (filtrable), avec le statut et le gain ;
- **au centre** : le détail d'un candidat — signaux, stratégie, risque, mesure,
  et l'état de la compatibilité (signature / repli / vérifications).

L'action **Assembleur** génère une implémentation assembleur pour le candidat
sélectionné (fonction feuille) : elle renomme l'original en repli portable,
ajoute l'implémentation assembleur avec repli, puis écrit la source modifiée
dans le projet analysé. L'interface n'écrit que via ce chemin validé.

Les actions longues (scan, génération) tournent en arrière-plan : l'interface
ne se fige pas.

---

## Architecture

```
crates/
├── zeroass_core/     # langages, scan, stratégies, profil, manifeste, résumé
├── zeroass_engine/   # exécution, mesure, campagnes, génération assembleur
├── zeroass_cli/      # la commande `0ass`
└── zeroass_gui/      # l'interface `0ass-gui` (egui/eframe)
```

Le **manifeste JSON** est le format d'échange : le moteur l'écrit, l'interface
le lit, un agent peut le consulter. Il ne contient jamais de secret et vit
hors du projet analysé.

---

## Licence

MIT. Le code est écrit pour être lu : commentaires explicites, pas de magie.
