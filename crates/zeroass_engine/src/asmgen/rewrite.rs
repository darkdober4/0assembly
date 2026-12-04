//! Réécriture de la source : repli portable, `naked_asm!`, wrapper.

use super::extract::{asm_string_block, call_targets, prefix_labels, CLOSURE_MARKER};
use super::parse::line_start;
use super::{GenConfig, GenFn};

/// Échappe une ligne d'assembleur pour l'insérer dans un littéral Rust.
pub fn asm_string_literal(line: &str) -> String {
    // Accolades doublées : `asm!` les interprète comme des gabarits.
    let escaped = line
        .replace('{', "{{")
        .replace('}', "}}")
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Convertit un corps assembleur en liste de littéraux pour `naked_asm!`.
///
/// Les étiquettes locales (`.L…`) sont préfixées par le symbole pour rester
/// uniques dans l'unité de compilation (deux fonctions peuvent réutiliser
/// `.LBB0_1`). La syntaxe est déclarée explicitement (`att_syntax`) quand le
/// corps utilise les registres préfixés par `%`.
pub fn naked_asm_block(body: &str, symbol: &str) -> String {
    let att = body.contains('%');
    let mut out = String::new();
    for line in body.lines() {
        let renamed = prefix_labels(line, symbol);
        out.push_str("        ");
        out.push_str(&asm_string_literal(&renamed));
        out.push_str(",\n");
    }
    if att {
        out.push_str("        options(att_syntax),\n");
    }
    out
}

/// Reconnaît un symbole std/alloc shimmable d'après son nom manglé.
///
/// Le mangling change avec le toolchain, mais les composants de chemin
/// (`5Lines`, `9drop_glue`, `RawVecInner`…) sont stables : on filtre par
/// sous-chaînes plutôt que par nom complet.
fn shim_kind(sym: &str) -> Option<&'static str> {
    if sym.contains("5Lines") && sym.contains("Iterator4next") {
        Some("lines_next")
    } else if sym.contains("15SplitWhitespace") && sym.contains("Iterator4next") {
        Some("split_next")
    } else if sym.contains("5slice6memchr14memchr_aligned") {
        Some("memchr_aligned")
    } else if sym.contains("9panicking19panic_cannot_unwind") {
        Some("panic_cannot_unwind")
    } else if sym.contains("9drop_glue")
        && sym.contains("3vec3Vec")
        && sym.contains("6string6String")
    {
        Some("drop_vec_string")
    } else if sym.contains("9drop_glue") && sym.contains("3vec3VecReE") {
        Some("drop_vec_str")
    } else if sym.contains("RawVecInner") && sym.contains("7reserve21do_reserve_and_handle") {
        Some("reserve_and_handle")
    } else if sym.contains("spec_from_iter_nested") && sym.contains("5Chars") {
        Some("from_iter_chars")
    } else if sym.contains("6String") && sym.contains("FromIterator") && sym.contains("IntoIter") {
        Some("string_from_iter_chars")
    } else if sym.contains("9drop_glue") && sym.contains("3vec3VeccE") {
        Some("drop_vec_char")
    } else {
        None
    }
}

/// Source Rust d'un shim, avec `__SHIM_NAME__` comme nom unique.
fn shim_def(kind: &str, name: &str) -> String {
    let tmpl = match kind {
        "lines_next" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn __SHIM_NAME__<'a>(
    lines: &mut core::str::Lines<'a>,
) -> Option<&'a str> {
    lines.next()
}
"#
        }
        "split_next" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn __SHIM_NAME__<'a>(
    it: &mut core::str::SplitWhitespace<'a>,
) -> Option<&'a str> {
    it.next()
}
"#
        }
        "memchr_aligned" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn __SHIM_NAME__(
    needle: u8,
    haystack: &[u8],
) -> Option<usize> {
    haystack.iter().position(|&b| b == needle)
}
"#
        }
        "panic_cannot_unwind" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn __SHIM_NAME__() -> ! {
    std::process::abort()
}
"#
        }
        "drop_vec_string" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn __SHIM_NAME__(
    p: *mut std::vec::Vec<std::string::String>,
) {
    core::ptr::drop_in_place(p);
}
"#
        }
        "drop_vec_str" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn __SHIM_NAME__(
    p: *mut std::vec::Vec<&str>,
) {
    core::ptr::drop_in_place(p);
}
"#
        }
        "from_iter_chars" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn __SHIM_NAME__(it: core::str::Chars<'_>) -> std::vec::Vec<char> {
    let mut out: std::vec::Vec<char> = std::vec::Vec::new();
    for c in it {
        out.push(c);
    }
    out
}
"#
        }
        "string_from_iter_chars" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn __SHIM_NAME__(it: std::vec::IntoIter<char>) -> std::string::String {
    let mut out = std::string::String::new();
    for c in it {
        out.push(c);
    }
    out
}
"#
        }
        "drop_vec_char" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn __SHIM_NAME__(p: *mut std::vec::Vec<char>) {
    let v = &mut *p;
    let cap = v.capacity();
    if cap > 0 {
        let layout = core::alloc::Layout::from_size_align_unchecked(
            cap * core::mem::size_of::<char>(),
            core::mem::align_of::<char>(),
        );
        std::alloc::dealloc(v.as_mut_ptr() as *mut u8, layout);
    }
}
"#
        }
        "reserve_and_handle" => {
            r#"#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn __SHIM_NAME__(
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
    // RawVecInner<Global> : cap à l'offset 0, ptr à l'offset 8 (champs
    // réordonnés par rustc ; ne pas inverser).
    let cap_ptr = slf as *mut usize;
    let ptr_ptr = slf.add(8) as *mut *mut u8;
    let old_cap = *cap_ptr;
    let old_ptr = *ptr_ptr;
    let required = len.checked_add(additional).expect("0ass: capacity overflow");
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
        .expect("0ass: capacity overflow");
    let new_ptr = if old_cap == 0 {
        std::alloc::alloc(core::alloc::Layout::from_size_align_unchecked(new_size, align))
    } else {
        std::alloc::realloc(
            old_ptr,
            core::alloc::Layout::from_size_align_unchecked(old_cap * size, align),
            new_size,
        )
    };
    if new_ptr.is_null() {
        std::alloc::handle_alloc_error(core::alloc::Layout::from_size_align_unchecked(
            new_size, align,
        ));
    }
    *ptr_ptr = new_ptr;
    *cap_ptr = new_cap;
}
"#
        }
        _ => return String::new(),
    };
    tmpl.replace("__SHIM_NAME__", name)
}

/// Réécrit les appels externes reconnus vers des shims uniques et renvoie
/// `(corps réécrit, définitions des shims)`.
fn apply_shims(body: &str, symbol: &str) -> (String, String) {
    use std::collections::BTreeSet;
    let mut rewritten = body.to_string();
    let mut kinds: BTreeSet<&'static str> = BTreeSet::new();
    for sym in call_targets(body) {
        if let Some(kind) = shim_kind(&sym) {
            let name = format!("{symbol}_shim_{kind}");
            rewritten = rewritten.replace(&sym, &name);
            kinds.insert(kind);
        }
    }
    if kinds.is_empty() {
        return (rewritten, String::new());
    }
    let mut out = String::from(
        "\n// 0ass : couche de shims pour les appels externes de l'assembleur.\n\
         // Chaque shim est un point d'entrée stable qui retranscrit l'appel std.\n",
    );
    for kind in kinds {
        out.push_str(&shim_def(kind, &format!("{symbol}_shim_{kind}")));
        out.push('\n');
    }
    (rewritten, out)
}

/// Construit le remplacement d'une fonction : repli portable (corps d'origine),
/// implémentation `naked_asm!` pour l'architecture courante, puis wrapper qui
/// conserve la signature publique.
pub fn build_replacement(entry: &GenFn, arch: &str, cfg: &GenConfig) -> String {
    let sig = &entry.sig;
    let name = &entry.fn_name;
    let symbol = &entry.symbol;
    let params = sig.params.join(", ");
    let args = sig.args.join(", ");
    // Les paramètres `mut` ne sont pas admis dans une fonction `naked`.
    let naked_params: Vec<String> = sig
        .params
        .iter()
        .map(|p| {
            p.trim()
                .strip_prefix("mut ")
                .unwrap_or(p.trim())
                .to_string()
        })
        .collect();
    let naked_params = naked_params.join(", ");
    let vis = &sig.vis;
    // Espace après la visibilité pour ne jamais produire `pubfn`.
    let vis_kw = if vis.is_empty() {
        String::new()
    } else {
        format!("{vis} ")
    };
    let unsafe_kw = if sig.is_unsafe { "unsafe " } else { "" };
    let body = &sig.body;
    // Asm compilé pour un jeu d'instructions plus large (AVX2/FMA) : il faut une
    // détection à l'exécution et un repli compilé génériquement.
    let native = cfg.native_enabled() && arch == "x86_64";
    // `gather_local_closure` ajoute des corps de référence après le corps
    // principal, séparés par `CLOSURE_MARKER`. Ils ne sont reliés à rien (pas de
    // label) : inutiles dans le remplacement, on ne garde que le corps principal.
    let live_body = entry
        .body
        .split(CLOSURE_MARKER)
        .next()
        .unwrap_or(entry.body.as_str());
    let (asm_body, shims) = if cfg.keep_fallback && !native && arch == "x86_64" {
        let (mut body, mut shims) = apply_shims(live_body, symbol);
        // Fonctions du projet appelées par l'asm mais non converties : shims
        // dédiés pour forcer l'émission de leur symbole.
        for (mangled, name, source) in &entry.project_shims {
            body = body.replace(mangled, name);
            shims.push_str(source);
        }
        (body, shims)
    } else {
        (live_body.to_string(), String::new())
    };
    let asm = naked_asm_block(&asm_body, symbol);

    // Données référencées (chaînes, tables de saut…) : émises dans un bloc
    // `global_asm!` séparé, référencées par le code via le même préfixe.
    let data_block = if entry.data.is_empty() {
        String::new()
    } else {
        format!(
            "\n// 0ass : données référencées (pool de constantes).\n#[cfg(target_arch = \"{arch}\")]\ncore::arch::global_asm!(\n    {data}\n);\n",
            arch = arch,
            data = asm_string_block(&prefix_labels(&entry.data, symbol)),
        )
    };

    if native {
        return format!(
            r#"// 0ass : repli portable (corps d'origine, inchangé).
#[cfg(not(target_arch = "{arch}"))]
{vis_kw}{unsafe_kw}fn {name}({params}){ret} {body}

// 0ass : repli local, compilé génériquement (CPU sans AVX2/FMA).
#[cfg(target_arch = "{arch}")]
{vis_kw}{unsafe_kw}fn {name}_portable({params}){ret} {body}

// 0ass : implémentation assembleur ({arch}, jeu d'instructions natif).
#[cfg(target_arch = "{arch}")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
{unsafe_kw}extern "C" fn {symbol}({naked_params}){ret} {{
    core::arch::naked_asm!(
{asm}    );
}}
{data_block}
// 0ass : wrapper — signature inchangée ; natif si le CPU le permet, sinon repli.
#[cfg(target_arch = "{arch}")]
{vis_kw}{unsafe_kw}fn {name}({params}){ret} {{
    if std::is_x86_feature_detected!("avx2") && std::is_x86_feature_detected!("fma") {{
        {symbol}({args})
    }} else {{
        {name}_portable({args})
    }}
}}
"#,
            vis_kw = vis_kw,
            unsafe_kw = unsafe_kw,
            name = name,
            params = params,
            ret = sig.ret,
            body = body,
            symbol = symbol,
            naked_params = naked_params,
            asm = asm,
            data_block = data_block,
            args = args,
            arch = arch,
        );
    }

    if cfg.keep_fallback {
        // Repli conservé : compilé sur l'architecture cible mais jamais exécuté.
        // Il maintient dans le binaire les symboles que l'assembleur appelle.
        return format!(
            r#"// 0ass : repli portable (corps d'origine) pour les autres architectures.
#[cfg(not(target_arch = "{arch}"))]
{vis_kw}{unsafe_kw}fn {name}({params}){ret} {body}

// 0ass : repli conservé, compilé ici mais jamais exécuté — il garde en vie
// les symboles appelés par l'assembleur (dépendances, monomorphisations).
#[cfg(target_arch = "{arch}")]
#[allow(dead_code)]
{vis_kw}{unsafe_kw}fn {name}_portable({params}){ret} {body}

// 0ass : implémentation assembleur ({arch}), générée et mesurée.
#[cfg(target_arch = "{arch}")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
{unsafe_kw}extern "C" fn {symbol}({naked_params}){ret} {{
    core::arch::naked_asm!(
{asm}    );
}}
{data_block}
// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "{arch}")]
{vis_kw}{unsafe_kw}fn {name}({params}){ret} {{
    if std::hint::black_box(false) {{
        {name}_portable({args})
    }} else {{
        {symbol}({args})
    }}
}}
{shims}"#,
            vis_kw = vis_kw,
            unsafe_kw = unsafe_kw,
            name = name,
            params = params,
            ret = sig.ret,
            body = body,
            symbol = symbol,
            naked_params = naked_params,
            asm = asm,
            data_block = data_block,
            args = args,
            arch = arch,
            shims = shims,
        );
    }

    format!(
        r#"// 0ass : repli portable (corps d'origine, inchangé) — utilisé si le chemin
// assembleur n'est pas pris (autre architecture, build portable).
#[cfg(not(target_arch = "{arch}"))]
{vis_kw}{unsafe_kw}fn {name}({params}){ret} {body}

// 0ass : implémentation assembleur ({arch}), générée et mesurée.
#[cfg(target_arch = "{arch}")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
{unsafe_kw}extern "C" fn {symbol}({naked_params}){ret} {{
    core::arch::naked_asm!(
{asm}    );
}}
{data_block}
// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "{arch}")]
{vis_kw}{unsafe_kw}fn {name}({params}){ret} {{
    {symbol}({args})
}}
"#,
        vis_kw = vis_kw,
        unsafe_kw = unsafe_kw,
        name = name,
        params = params,
        ret = sig.ret,
        body = body,
        symbol = symbol,
        naked_params = naked_params,
        asm = asm,
        data_block = data_block,
        args = args,
        arch = arch,
    )
}

/// Réécrit la source : chaque fonction générée est **remplacée** (jamais
/// dupliquée) par le bloc repli + assembleur + wrapper.
pub fn rewrite_all(src: &str, entries: &[GenFn], arch: &str, cfg: &GenConfig) -> String {
    let mut ranges: Vec<(usize, usize, &GenFn)> = entries
        .iter()
        .map(|e| (line_start(src, e.start), line_start(src, e.end), e))
        .collect();
    ranges.sort_by_key(|(s, _, _)| *s);
    ranges.dedup_by_key(|(s, _, _)| *s);

    let mut out = src.to_string();
    // De la fin vers le début : les décalages précédents restent valides.
    for (start, end, entry) in ranges.into_iter().rev() {
        if start >= end || end > out.len() {
            continue;
        }
        let block = build_replacement(entry, arch, cfg);
        out.replace_range(start..end, &block);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_known_external_calls_to_unique_shims() {
        let body = "callq\t_RNvNtNtCshMZDxP1FGp6_4core5slice6memchr14memchr_aligned\n\tretq";
        let (out, shims) = apply_shims(body, "demo_0ass_asm");
        assert!(
            out.contains("callq\tdemo_0ass_asm_shim_memchr_aligned"),
            "{out}"
        );
        assert!(!out.contains("4core5slice6memchr"), "{out}");
        assert!(
            shims.contains("demo_0ass_asm_shim_memchr_aligned"),
            "{shims}"
        );
    }

    #[test]
    fn reserve_shim_uses_cap_then_ptr_offsets() {
        let body = "callq\t_RINvNvMs5_NtCs7O965yhFJjN_5alloc7raw_vecINtB8_11RawVecInnerpE7reserve21do_reserve_and_handleNtNtBa_5alloc6GlobalECskTRZ5fSbMbL_3gen\n\tretq";
        let (out, shims) = apply_shims(body, "demo_0ass_asm");
        assert!(
            out.contains("demo_0ass_asm_shim_reserve_and_handle"),
            "{out}"
        );
        assert!(
            shims.contains("let cap_ptr = slf as *mut usize;"),
            "{shims}"
        );
        assert!(
            shims.contains("let ptr_ptr = slf.add(8) as *mut *mut u8;"),
            "{shims}"
        );
    }

    #[test]
    fn leaves_unknown_calls_untouched() {
        let body = "callq\t__rust_alloc\n\tretq";
        let (out, shims) = apply_shims(body, "demo_0ass_asm");
        assert_eq!(out, body);
        assert!(shims.is_empty());
    }

    #[test]
    fn drops_reference_only_closure_bodies() {
        let entry_body = format!("pushq %rax\n\tretq\n\n{CLOSURE_MARKER}\n\tpushq %rbx\n\tretq");
        let live = entry_body.split(CLOSURE_MARKER).next().unwrap();
        assert!(!live.contains("pushq %rbx"));
        assert!(live.contains("pushq %rax"));
    }
}
