# Couche de shims — convertir les appels externes d'une fonction en assembleur

> Statut : **PoC validé au link, bug d'exécution restant sur l'allocateur**.
> Document de travail pour reprendre plus tard. Rien n'est commité dans le code.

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

## État des symboles

| Symbole original | Shim | État |
|---|---|---|
| `Lines::next` | `shim_lines_next` | ✅ link + exécution |
| `SplitWhitespace::next` | `shim_split_next` | ✅ link + exécution |
| `memchr_aligned` | `shim_memchr_aligned` | ✅ link + exécution |
| `panic_cannot_unwind` | `shim_panic_cannot_unwind` | ✅ link + exécution |
| `drop_glue::<Vec<String>>` | `shim_drop_vec_string` | ✅ link + exécution |
| `drop_glue::<Vec<&str>>` | `shim_drop_vec_str` | ✅ link + exécution |
| `RawVecInner::reserve::do_reserve_and_handle` | `shim_reserve_and_handle` | ⚠️ link OK, **runtime faux** |
| `RawVecInner::finish_grow` | `shim_finish_grow` | ⚠️ link OK, **runtime faux** |
| `RawVec::grow_one`, `handle_error`, `__rust_*` | — | résolus par std / le link |

Résultat : **le link passe**, les tests démarrent. Le shim `RawVec` provoque :

```
memory allocation of 84776084080128 bytes failed
```

→ mauvaise valeur lue (`len`/`cap`/`Layout`) ou ABI de `finish_grow` incorrecte.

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

Disposition supposée de `RawVecInner<Global>` :

```
offset 0  : ptr (Unique<u8>)
offset 8  : cap (usize)
offset 16 : alloc (Global, ZST)
```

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

// ⚠️ version PoC, incorrecte à l'exécution (cf. bug 84 To)
#[no_mangle]
#[inline(never)]
pub unsafe fn shim_reserve_and_handle(
    slf: *mut u8,
    len: usize,
    additional: usize,
    elem: core::alloc::Layout,
) {
    let ptr = slf as *mut *mut u8;
    let cap = slf.add(8) as *mut usize;
    let old_ptr = *ptr;
    let old_cap = *cap;
    let required = len.saturating_add(additional);
    let new_cap = core::cmp::max(old_cap.saturating_mul(2), required).max(1);
    let new_ptr = shim_grow_alloc(old_ptr, old_cap, new_cap, elem);
    *ptr = new_ptr;
    *cap = new_cap;
}

#[no_mangle]
#[inline(never)]
pub unsafe fn shim_finish_grow(
    slf: *const u8,
    cap: usize,
    elem: core::alloc::Layout,
) -> Result<core::ptr::NonNull<[u8]>, std::collections::TryReserveError> {
    let old_ptr = *(slf as *const *mut u8);
    let old_cap = *(slf.add(8) as *const usize);
    let new_ptr = shim_grow_alloc(old_ptr, old_cap, cap, elem);
    let size = cap.saturating_mul(elem.size());
    Ok(core::ptr::NonNull::slice_from_raw_parts(
        core::ptr::NonNull::new_unchecked(new_ptr),
        size,
    ))
}

unsafe fn shim_grow_alloc(
    old_ptr: *mut u8,
    old_cap: usize,
    new_cap: usize,
    elem: core::alloc::Layout,
) -> *mut u8 {
    let elem_size = elem.size();
    if elem_size == 0 {
        return core::ptr::NonNull::<u8>::dangling().as_ptr();
    }
    let new_size = new_cap.checked_mul(elem_size).expect("capacité débordement");
    let new_layout = core::alloc::Layout::from_size_align_unchecked(new_size, elem.align());
    let p = if old_cap == 0 || old_ptr.is_null() {
        std::alloc::alloc(new_layout)
    } else {
        let old_layout =
            core::alloc::Layout::from_size_align_unchecked(old_cap * elem_size, elem.align());
        std::alloc::realloc(old_ptr, old_layout, new_size)
    };
    if p.is_null() {
        std::alloc::handle_alloc_error(new_layout);
    }
    p
}
```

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

4. Dans `extract.rs`, remplacer exactement les lignes de la fonction
   (389–442, le `}` final est en 442) par le contenu de
   `_replacement.rs` (généré avec `keep_fallback = true`, il contient
   `extract_type_defs_portable`).

   > Attention : `rewrite_all` de 0ass a un bug de plage ici (fin de
   > `extract_type_defs_in_dir` orpheline). L'insertion manuelle contourne.

5. Réécrire les `call` de l'asm vers les noms de shims (voir tableau +
   symboles manglés ci-dessous), et ajouter les shims au fichier.

6. Compiler/tester :

   ```bash
   cargo test -p zeroass_engine --release
   ```

## Symboles manglés (à réécrire dans l'asm)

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

## Ce qui reste à faire

- [ ] **Corriger `shim_reserve_and_handle` / `shim_finish_grow`**
  - Logger dans un **fichier** (pas `eprintln!` via PowerShell, qui a corrompu
    l'encodage) : `slf`, `len`, `additional`, `size`, `align`, `old_ptr`,
    `old_cap`.
  - Vérifier l'ABI de `finish_grow` (sret) et l'ordre des arguments.
  - Vérifier la disposition `RawVecInner` (ptr/cap) et la politique de croissance.
  - Tester avec `Vec<&str>`, `Vec<String>` et `String`.
- [ ] **Corriger `rewrite_all`** (0ass) : la plage laisse une fin de fonction
  orpheline (`}` en trop) quand on convertit cette fonction. Trouver le
  décalage `start`/`end` ou l'entrée récursive fautive.
- [ ] **Sortir les shims dans un module dédié** (`asmgen/shims.rs`) plutôt que
  de les coller dans `extract.rs`.
- [ ] **Tests** : unitaires par shim, fuzz, `cargo test --workspace`,
  `--release`, et vérification mémoire.
- [ ] **Décider** : garder `keep_fallback = true` + shims, ou refactorer
  `extract_type_defs` en cœur autonome (sans `Vec`/`String`/`lines`) pour
  supprimer tous les shims.
- [ ] Nettoyer `%TEMP%\0ass-a1-fresh` et les exemples temporaires
  (`export_one.rs`, `apply_one.rs`), déjà supprimés du dépôt.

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
