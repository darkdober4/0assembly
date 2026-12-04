# Conversion SIMD native (AVX2/FMA)

> Résultat mesuré : **jusqu'à 2,5× plus rapide** qu'un repli Rust générique,
> sur une boucle réellement vectorisable.

## Activation

Dans le `0ass.toml` du projet :

```toml
[asm]
target_cpu = "native"      # ou "x86-64-v3"
keep_fallback = true
```

`target_cpu != "generic"` active le mode **natif** : l'asm est généré avec
`rustc -C target-cpu=native`, et le remplacement contient :

```rust
if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {
    <nom>_0ass_asm(...)   // AVX2/FMA
} else {
    <nom>_portable(...)   // repli générique
}
```

## Exemple mesuré

Fonction (projet de test `%TEMP%\0ass-simd`) :

```rust
pub fn sum_squares_u32(values: &[u32]) -> u64 {
    let mut s = 0u64;
    for &v in values {
        let x = v as u64;
        s += x * x;
    }
    s
}
```

L'asm généré contient bien de l'AVX2 :

```
vpmovzxdq  (%rcx,%rax,4), %ymm4
vpmovzxdq  16(%rcx,%rax,4), %ymm5
vpmuludq   %ymm4, %ymm4, %ymm4
vpaddq     %ymm0, %ymm4, %ymm0
```

Machine : AMD Ryzen 5 5500 (AVX2 + FMA), build `--release`.
Comparaison : `sum_squares_u32` (wrapper → asm AVX2) contre
`sum_squares_u32_portable` (Rust générique), appels via pointeurs de fonction
pour éviter l'inlining.

| Run | asm | repli générique | ratio |
|---|---:|---:|---:|
| 1 | 9,63 ms | 18,78 ms | **1,95×** |
| 2 | 6,74 ms | 15,60 ms | **2,31×** |
| 3 | 6,91 ms | 15,56 ms | **2,25×** |
| 4 | 6,20 ms | 16,00 ms | **2,58×** |

Tableau : boucle sur 65 536 `u32`, 2 000 itérations.

## Interprétation

- L'asm **gagne** quand la boucle est **vectorisable** (entiers, opérations
  associatives) et que le repli est compilé **générique**.
- Si le projet entier est déjà compilé en `target-cpu=native`, le repli serait
  vectorisé lui aussi : le gain de 0ass devient nul. L'intérêt est la
  **spécialisation sélective** d'une fonction, avec dispatch runtime et repli
  portable.
- Sur les fonctions scalaires (`mask_source`, `body_end`), l'asm **perd**
  (1,05× et 1,34× plus lent) : voir `COUCHE-SHIMS.md`.

## Reproduction

```
%TEMP%\0ass-simd\
  Cargo.toml
  0ass.toml            (target_cpu = "native", keep_fallback = true)
  src/lib.rs           (sum_squares_u32)
  examples/bench.rs
```

```bash
0ass scan --project %TEMP%\0ass-simd --no-bench --report %TEMP%\0ass-simd-report
# puis, via l'API :
#   asmgen::apply_to_source(project, report_dir, "A1")
cargo run --release --example bench
```
