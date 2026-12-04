# Couche de shims — convertir les appels externes d'une fonction en assembleur

> Statut : **conversion opérationnelle et automatisée** — `0ass` réécrit la
> source, génère les shims et vérifie le lien. 46 tests passent (debug, release,
> workspace). `extract_type_defs` s'exécute en assembleur.

## Objectif

Convertir une fonction Rust en assembleur avec 0ass **même quand elle appelle
des symboles externes** (std/alloc), sans réimplémenter std.

Cas de référence : `A1`, `extract_type_defs`
(`crates/zeroass_engine/src/asmgen/extract.rs`, lignes 389–442).

## Le problème

`0ass` refuse les fonctions non autonomes :

```
Autonomie : NON AUTONOME — 14 appel(s) externe(s) non résoluble(s)
```

L'asm généré (`rustc --emit asm`) contient des `call` vers des symboles
manglés de std/alloc :

```
Lines::next
SplitWhitespace::next
RawVecInner::reserve::do_reserve_and_handle
RawVecInner::finish_grow
drop_glue::<Vec<String>>
drop_glue::<Vec<&str>>
memchr_aligned
panic_cannot_unwind
__rust_alloc / __rust_realloc / __rust_dealloc
...
```

Dans le binaire final, ces symboles :

- sont **inlinés** (donc absents),
- ou **monomorphisés autrement** (mangling/ABI différent),
- ou **élagués** par le linker.

`keep_fallback = true` garde la fonction Rust de repli, mais **ne garantit pas**
l'émission de ces symboles génériques. D'où :

```
undefined reference to `core::ptr::drop_glue::<alloc::vec::Vec<...>>`
relocation truncated to fit: IMAGE_REL_AMD64_REL32 against `...Lines::next`
```

## Le principe : la couche de shims

Un **shim** est une fonction stable qui « accueille » l'appel de l'asm et le
« retranscrit » vers l'implémentation réelle.

```
asm  --call-->  shim_xxx  --call-->  std (ou équivalent)
```

Règles :

1. `#[no_mangle]` → nom stable, pas de mangling.
2. `#[inline(never)]` → le symbole est réellement émis.
3. **Même signature Rust** que le symbole original → même ABI.
4. L'asm est réécrit pour appeler `shim_xxx` au lieu du symbole manglé.

Pourquoi ça marche : le shim est compilé **dans le crate final**, donc son
symbole existe toujours ; il peut appeler std, qui sera lié normalement.

## Automatisation dans 0ass

La couche n'est plus appliquée à la main :

1. **Plage corrigée** : `normalize_source` perdait le texte entre `fn foo` et
   `fn foo_in_dir` (nom préfixe). C'était la vraie cause de l'accolade
   orpheline, pas `rewrite_all`. Test de régression ajouté.
2. **Code mort exclu** : `gather_local_closure` marque chaque corps de
   référence avec `# 0ass:closure` ; `build_replacement` ne garde que le corps
   principal (les ajouts n'ont pas de label, donc ne se lient pas).
3. **Shims générés** : `build_replacement` reconnaît les symboles std/alloc,
   réécrit les `callq` vers des shims **uniques** (`<symbole>_shim_<kind>`) et
   émet leur source. Plus de collision entre deux fonctions converties.
4. **Lien vérifié** : `apply_to_source` écrit la source puis `verify_link` ;
   en cas d'échec, la source d'origine est restaurée.

Réglage requis : `[asm] keep_fallback = true` dans `0ass.toml` (accepte les
appels externes et active la génération des shims).

## État des symboles

| Symbole original | Shim | État |
|---|---|---|
| `Lines::next` | `shim_lines_next` | ✅ link + exécution |
| `SplitWhitespace::next` | `shim_split_next` | ✅ link + exécution |
| `memchr_aligned` | `shim_memchr_aligned` | ✅ link + exécution |
| `panic_cannot_unwind` | `shim_panic_cannot_unwind` | ✅ link + exécution |
| `drop_glue::<Vec<String>>` | `shim_drop_vec_string` | ✅ link + exécution |
| `drop_glue::<Vec<&str>>` | `shim_drop_vec_str` | ✅ link + exécution |
| `RawVecInner::reserve::do_reserve_and_handle` | `shim_do_reserve_and_handle` | ✅ link + exécution |
| `RawVecInner::finish_grow` | — (code mort supprimé) | ✅ plus référencé |
| `RawVec::grow_one`, `handle_error`, `__rust_*` | — | résolus par std / le link |

Résultat : **41 tests unitaires passent** en debug et en release, plus
`cargo test --workspace`.

## Détails ABI (RawVec)

Source Rust (rust-src 1.100) :

```rust
unsafe fn do_reserve_and_handle<A: Allocator>(
    slf: &mut RawVecInner<A>,
    len: usize,
    additional: usize,
    elem_layout: Layout,
);

unsafe fn finish_grow(
    &self,
    cap: usize,
    elem_layout: Layout,
) -> Result<NonNull<[u8]>, TryReserveError>;
```

Disposition **réelle** de `RawVecInner<Global>` dans ce build (champs
réordonnés par rustc — c'était exactement le bug du PoC) :

```
offset 0  : cap (Cap = UsizeNoHighBit, lu comme usize)
offset 8  : ptr (NonNull<u8>)
offset 16 : alloc (Global, ZST)
```

Le PoC lisait `ptr` puis `cap` : il interprétait un pointeur du tas (~42 To)
comme une capacité, d'où `memory allocation of 84776084080128 bytes failed`.

Sites d'appel observés dans le `.s` :

```
; do_reserve_and_handle
rcx = slf
rdx = len
r8  = additional
r9  = align
[rsp+32] = size

; finish_grow (retour par sret)
rcx = pointeur de retour (Result)
...
```

Le `Result<NonNull<[u8]>, TryReserveError>` est retourné via un pointeur caché
(sret) ; c'est le point le plus fragile à reproduire.

## Code du PoC (extrait)

```rust
#[no_mangle]
#[inline(never)]
pub fn shim_lines_next<'a>(lines: &mut core::str::Lines<'a>) -> Option<&'a str> {
    lines.next()
}

#[no_mangle]
#[inline(never)]
pub fn shim_split_next<'a>(it: &mut core::str::SplitWhitespace<'a>) -> Option<&'a str> {
    it.next()
}

#[no_mangle]
#[inline(never)]
pub fn shim_memchr_aligned(needle: u8, haystack: &[u8]) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}

#[no_mangle]
#[inline(never)]
pub fn shim_panic_cannot_unwind() -> ! {
    std::process::abort()
}

#[no_mangle]
#[inline(never)]
pub unsafe fn shim_drop_vec_string(p: *mut Vec<String>) {
    core::ptr::drop_in_place(p);
}

#[no_mangle]
#[inline(never)]
pub unsafe fn shim_drop_vec_str(p: *mut Vec<&str>) {
    core::ptr::drop_in_place(p);
}

/// Équivalent de `RawVecInner::grow_amortized` + `handle_error`.
#[no_mangle]
#[inline(never)]
pub unsafe fn shim_do_reserve_and_handle(
    slf: *mut u8,
    len: usize,
    additional: usize,
    elem: core::alloc::Layout,
) {
    let size = elem.size();
    let align = elem.align();
    if size == 0 {
        return;
    }

    // Champs réels de RawVecInner<Global> : cap à 0, ptr à 8.
    let cap_ptr = slf as *mut usize;
    let ptr_ptr = slf.add(8) as *mut *mut u8;
    let old_cap = *cap_ptr;
    let old_ptr = *ptr_ptr;

    let required = len.checked_add(additional).expect("capacity overflow");
    let doubled = old_cap.saturating_mul(2);
    let mut new_cap = core::cmp::max(doubled, required);
    let min_cap = if size == 1 {
        8
    } else if size <= 1024 {
        4
    } else {
        1
    };
    new_cap = core::cmp::max(new_cap, min_cap);

    let new_size = new_cap
        .checked_mul(size)
        .filter(|&n| n <= isize::MAX as usize)
        .expect("capacity overflow");

    let new_ptr = if old_cap == 0 {
        std::alloc::alloc(core::alloc::Layout::from_size_align_unchecked(new_size, align))
    } else {
        let old_layout =
            core::alloc::Layout::from_size_align_unchecked(old_cap * size, align);
        std::alloc::realloc(old_ptr, old_layout, new_size)
    };
    if new_ptr.is_null() {
        std::alloc::handle_alloc_error(core::alloc::Layout::from_size_align_unchecked(
            new_size, align,
        ));
    }

    *ptr_ptr = new_ptr;
    *cap_ptr = new_cap;
}
```

> `finish_grow` n'a pas besoin de shim : 0ass colle après le corps principal
> les fonctions voisines (`do_reserve_and_handle`, `finish_grow`,
> `Lines::next`, `SplitWhitespace::next`…). Ce code mort référençait
> `finish_grow`. On coupe le `naked_asm!` au dernier terminateur du corps
> (dernier bloc `BB6`, `ud2`), ce qui supprime la référence.

## Procédure de reproduction

1. Dans `0ass.toml` :

   ```toml
   [asm]
   keep_fallback = true
   ```

2. Scanner 0ass et récupérer A1 :

   ```bash
   0ass scan --project . --no-bench --report %TEMP%\0ass-a1
   ```

3. Exporter l'asm (non destructif) via `asmgen::export_artifacts(project,
   report, "A1")`. Le rapport contient :

   ```
   asm/extract_type_defs_x86_64.s
   asm/extract_type_defs_x86_64_replacement.rs
   asm/extract_type_defs_x86_64_notes.txt
   ```

4. Appliquer la conversion automatique (API) :

   ```rust
   asmgen::apply_to_source(project, report, "A1")?;
   ```

   `0ass` réécrit la source (repli + `naked_asm!` + wrapper + shims),
   supprime le code mort de référence et vérifie le lien. En cas d'échec du
   lien, la source d'origine est restaurée.

5. Compiler/tester :

   ```bash
   cargo test -p zeroass_engine --release
   ```

## Symboles manglés reconnus automatiquement

```text
_RNvXss_NtNtCshMZDxP1FGp6_4core3str4iterNtB5_5LinesNtNtNtNtB9_4iter6traits8iterator8Iterator4next
_RNvXsz_NtNtCshMZDxP1FGp6_4core3str4iterNtB5_15SplitWhitespaceNtNtNtNtB9_4iter6traits8iterator8Iterator4next
_RNvNtNtCshMZDxP1FGp6_4core5slice6memchr14memchr_aligned
_RNvNtCshMZDxP1FGp6_4core9panicking19panic_cannot_unwind
_RINvNtCshMZDxP1FGp6_4core3ptr9drop_glueINtNtCs7O965yhFJjN_5alloc3vec3VecNtNtBG_6string6StringEECskTRZ5fSbMbL_3gen
_RINvNtCshMZDxP1FGp6_4core3ptr9drop_glueINtNtCs7O965yhFJjN_5alloc3vec3VecReEECskTRZ5fSbMbL_3gen
_RINvNvMs5_NtCs7O965yhFJjN_5alloc7raw_vecINtB8_11RawVecInnerpE7reserve21do_reserve_and_handleNtNtBa_5alloc6GlobalECskTRZ5fSbMbL_3gen
_RNvMs8_NtCs7O965yhFJjN_5alloc7raw_vecNtB5_11RawVecInner11finish_growCskTRZ5fSbMbL_3gen
```

## Deuxième conversion : A39 `mask_source`

Candidat le plus complexe **réellement convertible** (`zeroass_core/scan.rs`,
105 lignes, 6 familles de signaux ; les plus gros candidats comme `gen_entry`
ont 272 appels externes `format!`/`anyhow`/`fs`/`Command`).

- 17 appels externes au départ ;
- `mask_source` + `count_arith` convertis ;
- 9 shims générés (6 fonctions du projet, `Vec<char>` depuis `Chars`,
  `String` depuis `IntoIter<char>`, drop glue `Vec<char>`, panic) ;
- tests debug, release et workspace OK (49 tests).

Deux mécanismes supplémentaires ont été nécessaires :

1. **Bascule path A → path B** : le crate autonome `gen.rs` injecte parfois des
   fonctions du projet ; leurs symboles deviennent `gen::…`, absents du vrai
   crate. Si une injection a eu lieu, on compile le crate entier (path B).
2. **Shims de fonctions du projet** : les helpers privés (`starts_with`,
   `find_seq`, `raw_close`…) sont inlinés puis éliminés. On génère un shim
   `#[no_mangle]` avec leur signature (`build_project_shims`) et on réécrit
   l'appel de l'asm vers ce shim. La vraie fonction reste en Rust.
3. **ABI `extern "C"` des cibles `*_0ass_asm`** : une cible `<nom>_0ass_asm`
   est appelée avec l'ABI `extern "C"` de la fonction naked. Son shim doit donc
   être `extern "C"` : en ABI Rust, les slices étaient mal transmises
   (`mask_range` recevait `from`/`to` inversés et une slice vide), donc le scan
   ne masquait plus les commentaires et détectait des `fn` dans les chaînes.
   Test de régression : `asm_mask_matches_portable_on_tricky_sources`.

### Mesures de performance (x86_64, release)

| Fonction | asm | repli Rust | verdict |
|---|---:|---:|---|
| `mask_source` (A39) | 384,7 ms | 367,8 ms | asm **1,05× plus lent** |
| `body_end` (A27) | 54,0 ms | 40,2 ms | asm **1,34× plus lent** |
| scan complet du dépôt | 0,226 s | 0,224 s | dans le bruit |

Conclusion : pour une fonction **non vectorisable**, la conversion asm ne bat
pas rustc — c'est le même codegen, avec en plus la perte d'inlining et le
wrapper `black_box`. Une conversion ne doit être gardée que si `measure`
montre un gain réel. Les cibles rentables sont les **boucles vectorisables**
compilées avec `target_cpu=native`/AVX2, pas les petits helpers.

### Pré-calcul de l'index de lignes

`find_functions`, `scan_source` et `body_end` recalculaient
`masked[..offset].lines().count()` / `rfind('\n')` **pour chaque fonction** :
complexité O(n²) sur un fichier.

Un `LineIndex` (débuts de ligne) est désormais calculé **une fois par fichier**
et réutilisé via `partition_point` (O(log n)).

Projet synthétique : 54 000 lignes, 4 500 fonctions.

| Version | Temps |
|---|---:|
| avant (O(n²)) | 5,23 s |
| après (`LineIndex`) | 1,46 s |
| + suppression des allocations `Vec<char>` de `starts_with`/`find_seq` | 1,17 s |
| + `body_end`/`scan_source` en octets (plus de `Vec<char>` ni de `String` par fonction) | 1,07 s |
| + `mask_source` 100 % octets (Rust, conversion A39 retirée) | ~1,03 s |
| + scans d'octets `memchr` (newlines, masquage, mots-clés) | ~0,91 s |

→ **~5,7× plus rapide** au total (−82 %), à comportement identique.
Les gains viennent de cinq choses : index de lignes, suppression des
allocations par appel dans `mask_source`, parcours en octets de `body_end`,
`mask_source` entièrement en octets, puis scans d'octets vectorisés.

Sur le **dépôt 0ass** (code riche en commentaires/chaînes), le scan passe de
**0,190 s à 0,149 s** (médiane, **1,28×**) après le passage de `mask_source`
en octets. La version conserve la longueur exacte du source, donc les offsets
UTF-8 restent valides ; l'asm A39 de `mask_source` (5 % plus lent) a été retiré.

### Boucles vectorisables réelles

Le code est surtout du texte/IO : les seules réductions numériques (`stats`,
`campaign`, `pgo`) portent sur 30–500 éléments, pas chaudes. Les vraies
boucles SIMD sont des **scans d'octets** :

- `LineIndex::new` : `memchr_iter('\n')` (AVX2 runtime) au lieu d'un `for` par octet ;
- `mask_range` : `memchr('\n')` + `fill` (memset vectorisé) au lieu d'un `if` par octet ;
- `count_keyword` : `memmem::find_iter` (memchr/two-way) au lieu du scan naïf ;
- `count_indexing` : `memchr('[')` + parcours octets, sans `Vec<char>` ;
- `body_end` : `memchr2('{', '}')` pour sauter d'accolade en accolade ;
- `line_start` : `memchr_iter('\n')` (chemin de conversion).

Petits helpers : `stats::median` utilise `select_nth_unstable_by` (O(n) au lieu
d'un tri complet), `parse_share_output` accumule le total pendant le parsing
(plus de second parcours `BTreeMap`), et `by_id`/`is_label_char` sont revenus
en Rust pur.

Mesures : projet synthétique **0,97 → 0,91 s** (~6 %), dépôt
**0,135 → 0,128 s** (~5 %). Le reste du temps est le regex de
`find_functions` et `detect_signals`.

### Cache et parallélisation (`build_candidates` / `scan_project`)

`build_candidates` relisait le fichier entier **pour chaque hit** et refaisait
`src.lines().collect()`. Désormais :

- les hits sont **groupés par `rel_path`** ; chaque fichier est lu **une fois** ;
- un `line_starts` est calculé une fois par fichier ;
- `is_rewritable_indexed` vérifie la fonction sur une **slice** (offsets), sans
  rescanner le fichier ;
- `scan_project` parallélise le scan **par fichier** (`rayon`) ;
- `build_candidates` parallélise les groupes de fichiers, puis reconstruit
  `built[i]` par indice : **mêmes IDs `A1..` et même ordre**.

Mesures :

| Cas | Avant | Après |
|---|---:|---:|
| 500 hits dans **un** fichier de 1,88 Mo | 0,913 s | **0,164 s (5,6×)** |
| 20 fichiers / 60 000 lignes / 500 hits | 0,280 s | **0,108 s (2,6×)** |
| idem, `RAYON_NUM_THREADS=1` | — | 0,178 s |

→ le cache donne l'essentiel sur un gros fichier ; `rayon` apporte **1,65×**
en plus sur un projet multi-fichiers. Candidats/IDs identiques (500).

## Ce qui reste à faire

- [x] **Corriger le shim `RawVec`** : la disposition réelle est `cap` à 0 et
  `ptr` à 8 (et non l'inverse). La politique de croissance reproduit
  `grow_amortized` : `max(cap * 2, len + additional, min_non_zero_cap(size))`.
- [x] **Tests** : `cargo test -p zeroass_engine` (debug), `--release`, et
  `cargo test --workspace` passent (46 tests unitaires).
- [x] **Découpe du code mort automatique** : marqueur `# 0ass:closure` +
  troncature dans `build_replacement`.
- [x] **Corriger la plage de réécriture** : bug de `normalize_source` sur les
  noms préfixes (`foo` / `foo_in_dir`), corrigé avec test de régression.
- [x] **Générer et réécrire les shims automatiquement** dans
  `build_replacement`, avec des noms uniques par fonction.
- [x] **Deuxième conversion complexe** : `A39 mask_source` (105 lignes,
  boucles imbriquées, `Vec<char>`), avec `count_arith` en dépendance.
- [x] **Shims de fonctions du projet** : `build_project_shims` génère un
  `#[no_mangle]` à partir de la signature des helpers privés.
- [x] **Bascule path A → path B** quand le crate `gen.rs` a dû injecter du
  code du projet (symboles `gen::…` sinon absents).
- [ ] **Sortir les shims dans un module dédié** (`asmgen/shims.rs`) plutôt que
  de les coller dans `extract.rs`, et documenter la dépendance au toolchain.
- [ ] **Étendre la reconnaissance** : types de `drop_glue` et monomorphisations
  autres que `Vec<String>` / `Vec<&str>` ; aujourd'hui un symbole inconnu reste
  tel quel et le lien tranche (source restaurée en cas d'échec).
- [ ] **Décider** : garder `keep_fallback = true` + shims, ou refactorer
  `extract_type_defs` en cœur autonome (sans `Vec`/`String`/`lines`) pour
  supprimer tous les shims.
- [ ] Nettoyer `%TEMP%\0ass-a1-fresh` et `%TEMP%\0ass-rawvec`.

## Risques

- **ABI Rust instable** : les shims doivent être compilés avec le **même
  rustc** que l'asm. Non portable entre versions.
- `RawVecInner` est **privé** : lecture/écriture par offsets = `unsafe`, risque
  de corruption mémoire.
- `finish_grow` retourne un `Result` par **sret** : très fragile.
- L'asm extrait est **spécifique au toolchain** (GNU/MSVC, opt-level) ; un
  changement de toolchain peut invalider les symboles.
- `memchr_aligned` a été remplacé par `.position()` : sémantique OK, perf
  différente.

## Alternatives

1. **Refactor autonome** (recommandé si on veut du durable) :
   réécrire `extract_type_defs` en opérant sur `&[u8]`, slices et un buffer
   fourni par l'appelant. Plus de `Vec`/`String`/`lines`/`split_whitespace` →
   zéro appel externe, conversion stricte, portable.
2. **Laisser en Rust + PGO** : gain mesuré ~4,7 % mural sur le scan, aucun
   risque ABI.

## Références

- `crates/zeroass_engine/src/asmgen/extract.rs` — fonction cible.
- `crates/zeroass_engine/src/asmgen/rewrite.rs` — `build_replacement`.
- `crates/zeroass_engine/src/asmgen/api.rs` — `generate_inner`, `verify_link`.
- `crates/zeroass_engine/src/asmgen/build.rs` — extraction asm / `gen_entry`.
- `0ass.toml` — `[asm] keep_fallback`.
- Rapport PoC : `%TEMP%\0ass-a1-fresh\2026-12-04-run1\asm\`.
