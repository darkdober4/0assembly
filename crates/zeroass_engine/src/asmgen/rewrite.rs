//! Réécriture de la source : repli portable, `naked_asm!`, wrapper.

use super::extract::{asm_string_block, prefix_labels};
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
    let asm = naked_asm_block(&entry.body, symbol);
    // Asm compilé pour un jeu d'instructions plus large (AVX2/FMA) : il faut une
    // détection à l'exécution et un repli compilé génériquement.
    let native = cfg.native_enabled() && arch == "x86_64";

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
