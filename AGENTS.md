# AGENTS — 0ass

Outil Rust : il trouve les fonctions optimisables, propose une réécriture en
assembleur, mesure le gain, et ne garde la conversion que si elle est prouvée.
**Une optimisation non mesurée n'est pas une optimisation.**

## Carte du dépôt

```
crates/
├── zeroass_core/     langages, scan, stratégies, profil, manifeste
│   └── src/          lang.rs, scan.rs, strategy.rs, profile.rs, manifest.rs, summary.rs
├── zeroass_engine/   campagne, mesure, génération assembleur, PGO
│   └── src/asmgen/
│       ├── mod.rs      API publique, GenConfig, AsmOutcome, FnSig, GenFn
│       ├── parse.rs    signatures, bornes de fonctions, validation
│       ├── extract.rs  extraction asm, labels, types, stderr rustc
│       ├── rewrite.rs  repli portable + naked_asm! + wrapper
│       ├── build.rs    cargo/rustc, shims, gen_entry
│       ├── batch.rs    export en lot, bisect, autonomie
│       └── api.rs      generate / apply_to_source / export_artifacts
├── zeroass_cli/      commande `0ass`
└── zeroass_gui/      interface egui (un thread par tâche)
```

Rapports écrits **hors du dépôt** : `%LOCALAPPDATA%/0ass/reports/<projet>/`.

## Commandes

```bash
cargo check --workspace
cargo test -p zeroass_engine
cargo build --release
target/release/0ass.exe scan --project . --no-bench
```

## Règles pour l'agent

- **Ne jamais lire un fichier entier > 500 lignes.** Cibler avec `rg`/grep,
  puis lire la plage utile (`offset`/`limit`). `build.rs` et `batch.rs` sont
  les plus gros : viser les fonctions.
- Une seule responsabilité par module. Ne pas rajouter de code dans `mod.rs`
  s'il appartient à `parse`, `extract`, `rewrite`, `build`, `batch` ou `api`.
- **Pas d'état global mutable.** Utiliser `GenConfig` (passé en paramètre).
- Vérifier avant de conclure : `cargo check --workspace` puis
  `cargo test -p zeroass_engine`.
- **Proposer un commit** à la fin d'un lot de travail cohérent, avec un message
  clair. Ne jamais commiter, merger ou pousser sans accord explicite.
- Ne pas modifier la source d'un projet analysé sans action explicite de
  l'utilisateur.

## Conventions

- Commentaires et messages en **français**, style technique direct.
- Messages de commit : `type(scope): résumé` (ex. `fix(pgo): …`, `perf(asm): …`).
- Erreurs : `anyhow` (`bail!`, `with_context`). Pas de `unwrap()` dans les libs.
- Les fonctions convertibles doivent rester **autonomes** (aucun appel externe
  non résolu) sauf si `keep_fallback = true`.
- Préserver les fins de ligne (CRLF/LF) : les offsets sont à l'octet près.
- Toute conversion doit garder : signature inchangée, repli portable,
  `[verify]` vert.

## Pièges connus

- Les numéros de ligne du manifeste deviennent périmés dès qu'un fichier est
  réécrit : toujours relocaliser (`locate_function`).
- Les shims d'extraction sont temporaires et doivent être retirés même en cas
  d'échec (voir `strip_shim`).
- `.seh_*`, `.cfi_*`, `.loc` ne doivent jamais être recopiés dans `naked_asm!`.
- `pubfn` : toujours une espace après la visibilité dans les gabarits.
