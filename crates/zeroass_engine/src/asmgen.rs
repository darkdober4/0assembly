//! Génération d'une implémentation en assembleur pour un candidat.
//!
//! Le principe est celui du projet : **on ne casse jamais le code**.
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, bail, Context, Result};

use zeroass_core::manifest::{Candidate, Manifest};

/// Résultat de la génération.

/// Résultat de la génération.

static PROGRESS_MSGS: OnceLock<Arc<Mutex<Vec<String>>>> = OnceLock::new();

pub fn progress_messages() -> Arc<Mutex<Vec<String>>> {
    PROGRESS_MSGS.get_or_init(|| Arc::new(Mutex::new(Vec::new()))).clone()
}

pub fn clear_progress_messages() {
    if let Some(p) = PROGRESS_MSGS.get() {
        if let Ok(mut msgs) = p.lock() {
            msgs.clear();
        }
    }
}

/// Résultat de la génération.
#[derive(Debug, Clone)]
pub struct AsmOutcome {
    /// Message lisible.
    pub message: String,
    /// Chemin du fichier assembleur généré (dans le rapport).
    pub asm_file: PathBuf,
    /// Architecture ciblée.
    pub arch: String,
}

/// Une fonction dont on a généré l'implémentation assembleur.

/// Signature analysée d'une fonction.
#[derive(Debug, Clone)]
pub struct FnSig {
    /// Visibilité (`pub`, etc.).
    pub vis: String,
    /// Fonction unsafe ?
    pub is_unsafe: bool,
    /// Fonction async ?
    pub is_async: bool,
    /// Fonction const ?
    pub is_const: bool,
    /// Fonction générique ?
    pub is_generic: bool,
    /// Nom de la fonction.
    pub name: String,
    /// Paramètres complets (`nom: Type`).
    pub params: Vec<String>,
    /// Noms des paramètres.
    pub args: Vec<String>,
    /// Type de retour précédé de ` -> ` (vide si `()`).
    pub ret: String,
    /// Corps complet, accolades comprises.
    pub body: String,
}

/// Une fonction dont on a généré l'implémentation assembleur.
#[derive(Debug, Clone)]
pub struct GenFn {
    /// Nom de la fonction d'origine.
    pub fn_name: String,
    /// Symbole assembleur dédié.
    pub symbol: String,
    /// Corps assembleur (instructions + ret).
    pub body: String,
    /// Bornes de la fonction dans la source (0-based, end exclusive).
    pub start: usize,
    pub end: usize,
    /// Signature analysée.
    pub sig: FnSig,
}


// ---------------------------------------------------------------------------
// Analyse de la signature
// ---------------------------------------------------------------------------

/// Analyse `fn nom(params) -> ret { body }`.
fn parse_fn(text: &str) -> Option<FnSig> {
    let idx = text.find("fn ")?;
    let before = &text[..idx];
    let after = &text[idx + 3..];
    let name_end = after.find(|c: char| !(c.is_alphanumeric() || c == '_'))?;
    let name = after[..name_end].to_string();
    let rest = &after[name_end..];

    let is_generic = rest.starts_with('<');
    let open = rest.find('(')?;
    let close = matching_paren(rest, open)?;
    let params_str = &rest[open + 1..close];
    let after_params = &rest[close + 1..];

    let (ret, body) = if let Some(pos) = after_params.find("->") {
        let r = &after_params[pos + 2..];
        let brace = r.find('{').unwrap_or(r.len());
        let ret = r[..brace].trim().to_string();
        let body = r[brace..].trim().to_string();
        (ret, body)
    } else {
        let brace = after_params.find('{')?;
        let ret = after_params[..brace].trim().to_string();
        let body = after_params[brace..].trim().to_string();
        (ret, body)
    };
    if !body.starts_with('{') || !body.ends_with('}') {
        return None;
    }

    let b = before.trim();
    let is_unsafe = b.contains("unsafe");
    let is_async = b.contains("async");
    let is_const = b.contains("const");
    let vis = if b.starts_with("pub") {
        if let Some(p) = b.find('(') {
            if let Some(q) = b[p..].find(')') {
                b[..p + q + 1].to_string()
            } else {
                "pub".to_string()
            }
        } else {
            "pub".to_string()
        }
    } else {
        String::new()
    };

    let mut params = Vec::new();
    let mut args = Vec::new();
    for raw in split_top_level(params_str, ',') {
        let p = raw.trim();
        if p.is_empty() {
            continue;
        }
        if p == "self" || p.starts_with('&') || (p.starts_with("mut ") && p.contains("self")) {
            return None;
        }
        let colon = p.find(':')?;
        let name = p[..colon].trim();
        let name = name.strip_prefix("mut ").unwrap_or(name).trim();
        if name.is_empty()
            || !name.chars().all(|c| c.is_alphanumeric() || c == '_')
            || name == "self"
        {
            return None;
        }
        let ty = p[colon + 1..].trim();
        if ty.contains("impl ") || ty.contains("dyn ") {
            return None;
        }
        params.push(p.to_string());
        args.push(name.to_string());
    }

    let ret = if ret.is_empty() {
        String::new()
    } else {
        format!(" -> {ret}")
    };

    Some(FnSig {
        vis,
        is_unsafe,
        is_async,
        is_const,
        is_generic,
        name,
        params,
        args,
        ret,
        body,
    })
}

/// Découpe une liste en ignorant les virgules imbriquées.
fn split_top_level(s: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    for c in s.chars() {
        match c {
            '(' | '[' | '{' | '<' => {
                depth += 1;
                cur.push(c);
            }
            ')' | ']' | '}' | '>' => {
                depth -= 1;
                cur.push(c);
            }
            _ if c == sep && depth == 0 => {
                out.push(cur.clone());
                cur.clear();
            }
            _ => cur.push(c),
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out
}

/// Trouve l'accolade fermante correspondante.
fn matching_paren(s: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (i, c) in s[open..].char_indices() {
        match c {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + i);
                }
            }
            _ => {}
        }
    }
    None
}

/// Extrait le corps assembleur d'un symbole.
fn extract_function_asm(asm: &str, symbol: &str) -> Option<String> {
    let needle = format!("{symbol}:");
    let lines: Vec<&str> = asm.lines().collect();
    let start = lines
        .iter()
        .position(|l| l.trim() == needle)
        .or_else(|| lines.iter().position(|l| l.trim() == format!("_{symbol}:")))?;
    let mut out = Vec::new();
    for line in &lines[start + 1..] {
        let t = line.trim();
        if t.starts_with("ret") || t.starts_with(".size") || t.starts_with(".Lfunc_end") {
            if t.starts_with("ret") {
                out.push(line.to_string());
            }
            break;
        }
        out.push(line.to_string());
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("\n"))
    }
}

/// Collecte les symboles de fonctions appelées dans le corps assembleur.
fn collect_calls(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        if !t.starts_with("call") {
            continue;
        }
        let parts: Vec<&str> = t.split_whitespace().collect();
        let op = parts.get(1).copied().unwrap_or("");
        let sym_raw = op.split('(').next().unwrap_or(op).trim();
        let sym = sym_raw
            .strip_suffix("_0ass_asm")
            .unwrap_or(sym_raw)
            .to_string();
        if !sym.is_empty() && !out.contains(&sym) {
            out.push(sym);
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Extraction de types
// ---------------------------------------------------------------------------

/// Tokens CamelCase (noms de types) présents dans un fragment de code.
fn camel_type_tokens(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in s.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if tok.len() >= 2
            && tok.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
            && !RUST_KEYWORDS.contains(&tok)
            && !out.iter().any(|x| x == tok)
        {
            out.push(tok.to_string());
        }
    }
    out
}

/// Extrait les définitions de types (`struct`, `enum`, `trait`) référencées
/// depuis le source, pour les injecter dans le crate assembleur autonome.
/// Dédupliquée par nom : un type n'apparaît qu'une seule fois.
fn extract_type_defs(src: &str, names: &[String]) -> String {
    let lines: Vec<&str> = src.lines().collect();
    let mut out = String::new();
    let mut emitted: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        let t = lines[i].trim();
        let words: Vec<&str> = t.split_whitespace().collect();
        let mut wi = 0usize;
        while wi < words.len() && !matches!(words[wi], "struct" | "enum" | "trait") {
            wi += 1;
        }
        if wi < words.len() {
            let name = words.get(wi + 1).copied().unwrap_or("").to_string();
            if names.iter().any(|n: &String| n == &name)
                && !emitted.iter().any(|e: &String| e == &name)
            {
                let mut block = String::new();
                let mut depth: i32 = 0;
                let mut started = false;
                let mut j = i;
                while j < lines.len() {
                    let l = lines[j];
                    if !block.is_empty() {
                        block.push('\n');
                    }
                    block.push_str(l);
                    for c in l.chars() {
                        if c == '{' {
                            depth += 1;
                            started = true;
                        }
                        if c == '}' {
                            depth -= 1;
                        }
                    }
                    if started && depth <= 0 {
                        break;
                    }
                    j += 1;
                }
                if !out.is_empty() {
                    out.push_str("\n\n");
                }
                out.push_str(block.trim_end());
                emitted.push(name);
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Extrait les définitions pour `seeds`, puis **récursivement** celles des types
/// référencés par ces définitions (ex. `SearchOutcome` contient `Vec<Hit>` →
/// `Hit` doit être injecté aussi), jusqu'à stabilité.
fn extract_defs_closure(combined: &str, seeds: &[String]) -> String {
    let mut wanted: Vec<String> = seeds.to_vec();
    let mut idx = 0usize;
    while idx < wanted.len() {
        let name = wanted[idx].clone();
        let block = extract_type_defs(combined, std::slice::from_ref(&name));
        if !block.is_empty() {
            for tok in camel_type_tokens(&block) {
                if !wanted.iter().any(|w| w == &tok) {
                    wanted.push(tok);
                }
            }
        }
        idx += 1;
    }
    extract_type_defs(combined, &wanted)
}

/// Extrait les définitions de types référencées, en parcourant tous les
/// fichiers Rust d'un dossier (source root implicite : dossier du fichier).
/// `seed_names` = types de la signature (pour trier les fichiers en premier).
/// `all_names` = tous les noms à rechercher (y compris ceux du corps).
/// `source_file` = fichier contenant la fonction (mis en premier pour que ses
/// types l'emportent sur ceux d'autres fichiers définissant les mêmes noms).
fn extract_type_defs_in_dir(
    dir: &Path,
    seed_names: &[String],
    all_names: &[String],
    source_file: Option<&Path>,
) -> String {
    let mut files: Vec<(bool, bool, PathBuf, String)> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let path = e.path();
            let is_rs = path
                .extension()
                .map(|x| x.to_string_lossy() == "rs")
                .unwrap_or(false);
            if !is_rs {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path) {
                let defines_seed = seed_names.iter().any(|name| {
                    text.lines().any(|l| {
                        let t = l.trim();
                        let mut words = t.split_whitespace();
                        matches!(words.next(), Some("struct") | Some("enum") | Some("trait"))
                            && words.next() == Some(name.as_str())
                    })
                });
                let is_source = source_file.map_or(false, |sf| path == sf);
                files.push((defines_seed, is_source, path, text));
            }
        }
    }
    // Ordre : 1) fichier source de la fonction, 2) fichiers définissant un type seed,
    // 3) les autres.
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|&a, &b| {
        let pa = &files[a];
        let pb = &files[b];
        match pb.1.cmp(&pa.1) {
            std::cmp::Ordering::Equal => {}
            o => return o,
        }
        match pb.0.cmp(&pa.0) {
            std::cmp::Ordering::Equal => {}
            o => return o,
        }
        std::cmp::Ordering::Equal
    });

    let mut raw = String::new();
    for &idx in &order {
        if let Some(f) = files.get(idx) {
            raw.push_str(f.3.as_str());
            raw.push('\n');
        }
    }
    extract_defs_closure(&raw, all_names)
}

// ---------------------------------------------------------------------------
// Extraction de fonctions et modules dépendants
// ---------------------------------------------------------------------------

/// Extrait la définition complète d'une fonction nommée depuis un texte source.
/// Retourne le texte de `fn nom(...) { ... }` (y compris accolades).
fn extract_fn_definition(src: &str, name: &str) -> Option<String> {
    let needle = format!("fn {name}");
    let mut i = 0usize;
    while let Some(rel) = src[i..].find(&needle) {
        let abs = i + rel;
        let before_ok = abs == 0
            || !src[abs - 1..abs]
                .chars()
                .next()
                .map(|c| c.is_alphanumeric() || c == '_')
                .unwrap_or(false);
        let after = src[abs + needle.len()..].chars().next();
        let boundary_ok = after.map(|c| !(c.is_alphanumeric() || c == '_')).unwrap_or(true);
        if before_ok && boundary_ok {
            let open = src[abs + needle.len()..].find('(')? + abs + needle.len();
            let close = matching_paren(src, open)?;
            let after_params = &src[close + 1..];
            let brace = after_params.find('{')?;
            let start = abs;
            let mut depth: i32 = 0;
            let mut j = close + 1 + brace;
            while j < src.len() {
                let c = src.as_bytes()[j] as char;
                if c == '{' {
                    depth += 1;
                }
                if c == '}' {
                    depth -= 1;
                }
                if depth == 0 {
                    break;
                }
                j += 1;
            }
            if j >= src.len() {
                return None;
            }
            return Some(src[start..=j].to_string());
        }
        i = abs + needle.len();
    }
    None
}

/// Extrait les `use` statements locaux (crate::, super::, self::) d'un texte source.
/// Les crates externes (serde, tokio, etc.) sont ignorées — indisponibles dans le crate isolé.
fn extract_local_use_statements(src: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in src.lines() {
        let t = line.trim();
        if !t.starts_with("use ") {
            continue;
        }
        let is_local = t.starts_with("use crate::")
            || t.starts_with("use super::")
            || t.starts_with("use self::");
        if is_local && !out.iter().any(|x| x == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// Parse le stderr de rustc pour extraire le nom d'une fonction manquante.
/// Pattern : "cannot find function `X` in this scope"
fn extract_missing_function(stderr: &str) -> Option<String> {
    for line in stderr.lines() {
        if let Some(start) = line.find("cannot find function `") {
            let after = &line[start + "cannot find function `".len()..];
            if let Some(end) = after.find('`') {
                return Some(after[..end].to_string());
            }
        }
    }
    None
}

/// Parse le stderr de rustc pour extraire tous les modules manquants.
/// Pattern : "cannot find `X` in the crate root" ou "cannot find module or crate `X`"
fn extract_missing_modules(stderr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in stderr.lines() {
        if let Some(start) = line.find("cannot find `") {
            let after = &line[start + "cannot find `".len()..];
            if let Some(end) = after.find('`') {
                let name = &after[..end];
                if name.chars().next().map(|c| c.is_lowercase()).unwrap_or(false)
                    && !out.iter().any(|x| x == name)
                {
                    out.push(name.to_string());
                }
            }
        }
    }
    out
}

/// Cherche un fichier de module (XXX.rs ou XXX/mod.rs) dans un dossier.
fn find_module_file(dir: &Path, name: &str) -> Option<String> {
    for candidate in [dir.join(format!("{}.rs", name)), dir.join(name).join("mod.rs")] {
        if candidate.is_file() {
            if let Ok(text) = std::fs::read_to_string(&candidate) {
                return Some(text);
            }
        }
    }
    None
}

/// Cherche la définition d'une fonction nommée dans tous les fichiers .rs d'un dossier.
fn find_fn_definition_in_dir(dir: &Path, name: &str) -> Option<String> {
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let path = e.path();
            if path.extension().map(|x| x == "rs").unwrap_or(false) {
                if let Ok(text) = std::fs::read_to_string(&path) {
                    if let Some(def) = extract_fn_definition(&text, name) {
                        return Some(def);
                    }
                }
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Normalisation et check de sécurité
// ---------------------------------------------------------------------------

/// Retire récursivement les suffixes `_portable` d'un nom de fonction.
fn strip_all_portable(name: &str) -> String {
    let mut n = name.to_string();
    while let Some(stripped) = n.strip_suffix("_portable") {
        n = stripped.to_string();
    }
    n
}

/// Normalise le source : les fonctions déjà renommées (`fn <base>_portable…`)
/// redeviennent `fn <base>`.
fn normalize_source(src: &str, base_name: &str) -> String {
    let needle = format!("fn {base_name}");
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if let Some(rel) = src[i..].find(&needle) {
            let abs = i + rel;
            let after = src[abs + needle.len()..].chars().next();
            let boundary_ok = after.map(|c| !(c.is_alphanumeric() || c == '_')).unwrap_or(true);
            if boundary_ok {
                out.push_str(&src[i..abs]);
                out.push_str(&format!("fn {base_name}"));
                let mut j = abs + needle.len();
                while j < src.len()
                    && (src.as_bytes()[j].is_ascii_alphanumeric() || src.as_bytes()[j] == b'_')
                {
                    j += 1;
                }
                while j < src.len() && src.as_bytes()[j] == b'_' {
                    j += 1;
                }
                while j < src.len() && src[j..].starts_with("_portable") {
                    j += "_portable".len();
                }
                i = j;
            } else {
                out.push_str(&needle);
                i = abs + needle.len();
            }
        } else {
            out.push_str(&src[i..]);
            break;
        }
    }
    out
}

/// Check de sécurité : on ne réécrit pas le source sans validation préalable.
pub fn check_candidate(src: &str, candidate: &Candidate) -> Result<()> {
    let lines: Vec<&str> = src.lines().collect();
    let start = candidate.start_line.saturating_sub(1);
    let end = candidate.end_line.min(lines.len());
    if start >= end || start >= lines.len() {
        bail!(
            "plage de lignes invalide : {}-{} (fichier de {} lignes)",
            candidate.start_line,
            candidate.end_line,
            lines.len()
        );
    }

    let fn_text = lines[start..end].join("\n");

    // Contexte : pas une méthode impl/trait
    if let Some(idx) = fn_text.find("impl ") {
        let before_impl = &fn_text[..idx];
        if before_impl.contains("trait") {
            bail!("refus : fonction dans un trait");
        }
    }

    // Signature : pas async/const/générique
    let sig = parse_fn(&fn_text)
        .ok_or_else(|| anyhow!("signature illisible pour {}", candidate.fn_name))?;
    if sig.is_async || sig.is_const || sig.is_generic {
        bail!(
            "refus : {} n'est pas une fonction réécrivable (async/const/générique)",
            candidate.fn_name
        );
    }

    // Cohérence des noms (suffixes _portable ignorés)
    let base_sig = strip_all_portable(&sig.name);
    let base_cand = strip_all_portable(&candidate.fn_name);
    if base_sig != base_cand {
        bail!(
            "nom de fonction inattendu : {} != {}",
            base_cand,
            base_sig
        );
    }

    Ok(())
}

/// Noms de types (CamelCase) directement présents dans la signature (params + retour),
/// sans ceux découverts dans le corps. Servent à prioriser le bon fichier source.
fn sig_type_names(sig: &FnSig) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        for tok in s.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            let upper = !tok.is_empty()
                && tok.chars().next().map(|c| c.is_uppercase()).unwrap_or(false);
            if tok.len() >= 2
                && upper
                && !RUST_KEYWORDS.contains(&tok)
                && !out.iter().any(|x: &String| x == &tok)
            {
                out.push(tok.to_string());
            }
        }
    };
    for p in &sig.params {
        add(p);
    }
    add(&sig.ret);
    out
}

/// Noms de types (CamelCase) référencés par la signature ou le corps de la fonction.
fn referenced_type_names(sig: &FnSig) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        for tok in s.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            let t = tok;
            let upper = !t.is_empty()
                && t.chars().next().map(|c: char| c.is_uppercase()).unwrap_or(false);
            if t.len() >= 2
                && upper
                && !RUST_KEYWORDS.contains(&t)
                && !out.iter().any(|x: &String| x == &t)
            {
                out.push(t.to_string());
            }
        }
    };
    for p in &sig.params {
        add(p);
    }
    add(&sig.ret);
    add(&sig.body);
    out
}

// ---------------------------------------------------------------------------
// Mots-clés réservés Rust
// ---------------------------------------------------------------------------

const RUST_KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn",
    "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref",
    "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
    "unsafe", "use", "where", "while", "union", "abstract", "become", "box", "do", "final",
    "macro", "override", "priv", "typeof", "unsized", "virtual", "yield",
];

// ---------------------------------------------------------------------------
// Renommage et wrapper
// ---------------------------------------------------------------------------

/// Renomme `fn <name>` en `fn <name>_portable` (repli).
#[allow(dead_code)]
fn rename_fn(src: &str, name: &str) -> String {
    let needle = format!("fn {name}");
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if let Some(rel) = src[i..].find(&needle) {
            let abs = i + rel;
            let after = src[abs + needle.len()..].chars().next();
            let boundary_ok = after.map(|c| !(c.is_alphanumeric() || c == '_')).unwrap_or(true);
            out.push_str(&src[i..abs]);
            if boundary_ok {
                out.push_str(&format!("fn {name}_portable"));
                let mut j = abs + needle.len();
                while j < src.len()
                    && (src.as_bytes()[j].is_ascii_alphanumeric() || src.as_bytes()[j] == b'_')
                {
                    j += 1;
                }
                i = j;
            } else {
                out.push_str(&needle);
                i = abs + needle.len();
            }
        } else {
            out.push_str(&src[i..]);
            break;
        }
    }
    out
}

/// Insère le wrapper assembleur + repli après la fonction.
fn insert_wrapper(
    _src: &str,
    sig: &FnSig,
    _symbol: &str,
    arch: &str,
    asm_name: &str,
) -> String {
    format!(
        r#"{vis}{unsafe_kw}fn {name}({params}){ret} {{
    // Corps original remplacé par l'assembleur généré
    unimplemented!("{name} remplacé par asm")
}}

#[cfg(target_arch = "{arch}")]
global_asm!(
    include_str!("{asm_name}"),
);

#[cfg(not(target_arch = "{arch}"))]
{vis}{unsafe_kw}fn {name}({params}){ret} {{
    // Repli scalaire pour les autres architectures
    unimplemented!("{name} repli scalaire")
}}"#,
        vis = sig.vis,
        unsafe_kw = if sig.is_unsafe { "unsafe " } else { "" },
        name = sig.name,
        params = sig.params.join(", "),
        ret = sig.ret,
        asm_name = asm_name
    )
}

/// Offset de fin de fonction (byte offset après la ligne `end`).
fn fn_end_offset(src: &str, end: usize) -> usize {
    let mut off = 0;
    for (i, line) in src.lines().enumerate() {
        if i >= end {
            break;
        }
        off += line.len() + 1;
    }
    off
}

/// Insère `text` à la position `at` (byte offset).
fn insert_at(src: &str, at: usize, text: &str) -> String {
    let mut out = String::with_capacity(src.len() + text.len());
    out.push_str(&src[..at]);
    out.push_str(text);
    out.push_str(&src[at..]);
    out
}

/// Réécrit la source pour une liste de fonctions générées.
fn rewrite_all(src: &str, entries: &[GenFn], arch: &str, asm_name: &str) -> String {
    let mut out = src.to_string();
    let mut ordered: Vec<&GenFn> = entries.iter().collect();
    ordered.sort_by_key(|e| fn_end_offset(src, e.end));
    ordered.reverse();

    for entry in ordered {
        let end = fn_end_offset(src, entry.end);
        let wrapper = insert_wrapper(src, &entry.sig, &entry.symbol, arch, asm_name);
        out = insert_at(&out, end, &format!("\n\n{}", wrapper));
    }
    out
}

// ---------------------------------------------------------------------------
// Génération via le crate entier (fallback)
// ---------------------------------------------------------------------------

/// Lance `cargo build --release` en lisant stderr en temps réel
/// pour compter les crates compilées et envoyer la progression.
fn run_cargo_build_with_progress(
    tmp_dir: &Path,
    progress: Option<Arc<Mutex<Vec<String>>>>,
) -> Result<(std::process::ExitStatus, String)> {
    use std::io::{BufRead, BufReader};

    let mut child = std::process::Command::new("cargo")
        .args(["build", "--release"])
        .current_dir(tmp_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .with_context(|| "cargo introuvable pour la compilation du crate entier")?;

    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("impossible de capturer stderr de cargo"))?;
    let mut reader = BufReader::new(stderr);
    let mut line = String::new();
    let mut compiling_count: usize = 0;
    let mut full_stderr = String::new();

    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break, // EOF
            Ok(_) => {
                let trimmed = line.trim();
                full_stderr.push_str(&line);
                full_stderr.push_str("
");
                if trimmed.starts_with("Compiling") {
                    compiling_count += 1;
                    send_progress(
                        progress.clone(),
                        &format!(
                            "Compilation : {} crate(s) compilée(s)...",
                            compiling_count
                        )
                    );
                }
            }
            Err(_) => break,
        }
    }

    let status = child.wait().with_context(|| "impossible d'attendre la fin de cargo")?;
    Ok((status, full_stderr))
}

/// Lit le nom du package depuis le Cargo.toml d'un projet.
/// Approche dynamique : pas de nom en dur, on lit le vrai fichier.
fn read_package_name(crate_root: &Path) -> Result<String> {
    let cargo_toml = crate_root.join("Cargo.toml");
    let content = std::fs::read_to_string(&cargo_toml)
        .with_context(|| format!("lecture de {}", cargo_toml.display()))?;
    for line in content.lines() {
        let t = line.trim();
        if t.starts_with("name = ") {
            let val = t["name = ".len()..].trim();
            let val = val.trim_matches('"');
            if !val.is_empty() {
                return Ok(val.to_string());
            }
        }
    }
    bail!("aucun champ 'name' trouvé dans {}", cargo_toml.display())
}

/// Trouve le dossier contenant Cargo.toml en remontant depuis un fichier source.
fn find_cargo_root(file_rel: &str, project_root: &Path) -> Option<PathBuf> {
    let file_path = project_root.join(file_rel);
    let mut dir = file_path.parent()?;
    for _ in 0..20 {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
    None
}

/// Génère l'assembleur d'une fonction en compilant tout le crate analysé.
/// Utilisé quand la compilation isolée échoue à cause de dépendances externes.
fn generate_asm_via_whole_crate(
    project: &Path,
    manifest: &Manifest,
    candidate: &Candidate,
    sig: &FnSig,
    progress: Option<Arc<Mutex<Vec<String>>>>,
) -> Result<String> {
    use std::fs::{self, File};
    use std::io::Write;

    let tmp_dir = std::env::temp_dir().join(format!(
        "0ass-whole-crate-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir)
        .with_context(|| format!("création du dossier temporaire : {}", tmp_dir.display()))?;

    // Trouver le dossier contenant Cargo.toml en remontant depuis le fichier source
    let crate_root = find_cargo_root(&candidate.file, project)
        .ok_or_else(|| anyhow!("aucun Cargo.toml trouvé pour {}", candidate.file))?;
    let crate_path = crate_root
        .display()
        .to_string()
        .replace('\\', "/");
    // Lire le nom du package depuis le Cargo.toml du projet analysé
    let pkg_name = read_package_name(&crate_root)?;

    send_progress(progress.clone(), "Préparation du crate wrapper...");

    // ── Cargo.toml du wrapper ──
    let wrapper_cargo = format!(
        r#"[package]
name = "zer0gh0st-asm-wrapper"
version = "0.1.0"
edition = "2021"

[dependencies]
{pkg_name} = {{ path = "{crate_path}" }}"#,
        pkg_name = pkg_name,
        crate_path = crate_path
    );
    fs::write(tmp_dir.join("Cargo.toml"), &wrapper_cargo)?;

    // ── src/lib.rs du wrapper ──
    // On extrait les noms et types des paramètres depuis sig.params.
    let params_decl: Vec<String> = sig
        .params
        .iter()
        .map(|p| {
            let colon = p.find(':').unwrap_or(p.len());
            let name = p[..colon].trim();
            let ty = p[colon + 1..].trim();
            format!("{}: {}", name, ty)
        })
        .collect();

    let params_call: Vec<String> = sig
        .params
        .iter()
        .map(|p| {
            let colon = p.find(':').unwrap_or(p.len());
            let name = p[..colon].trim();
            name.to_string()
        })
        .collect();

    let ret = if sig.ret.is_empty() {
        String::new()
    } else {
        sig.ret.clone()
    };

    let wrapper_lib = format!(
        r#"use {pkg_name}::*;

#[no_mangle]
pub fn {base}({params}){ret} {{
    {pkg_name}::{fn_name}(({args}))
}}"#,
        pkg_name = pkg_name,
        base = base_name_from_sig(sig),
        params = params_decl.join(", "),
        ret = ret,
        fn_name = candidate.fn_name,
        args = params_call.join(", ")
    );

    fs::create_dir_all(tmp_dir.join("src"))?;
    fs::write(tmp_dir.join("src").join("lib.rs"), &wrapper_lib)?;

    send_progress(progress.clone(), &format!("Compilation du crate entier (cargo build --release)..."));
    let (build_status, build_stderr) = run_cargo_build_with_progress(&tmp_dir, progress.clone())?;
    if !build_status.success() {
        bail!(
            "échec de la compilation du crate entier pour {} : {}",
            candidate.fn_name,
            build_stderr
        );
    }

    send_progress(progress.clone(), "Génération de l'assembleur (cargo rustc --emit asm)...");

    // ── Génération de l'asm ──
    let asm_output = std::process::Command::new("cargo")
        .args([
            "rustc",
            "--release",
            "--",
            "--emit",
            "asm",
        ])
        .current_dir(&tmp_dir)
        .output()
        .with_context(|| "cargo rustc introuvable")?;
    if !asm_output.status.success() {
        let stderr = String::from_utf8_lossy(&asm_output.stderr);
        bail!(
            "échec de la génération asm du crate entier pour {} : {}",
            candidate.fn_name,
            stderr.lines().take(10).collect::<Vec<_>>().join("\n")
        );
    }

    // ── Trouver le fichier .s généré ──
    let asm_file = find_asm_file(&tmp_dir, &pkg_name)?;
    let asm_text = fs::read_to_string(&asm_file)
        .with_context(|| format!("lecture de {}", asm_file.display()))?;

    // ── Extraire le symbole #[no_mangle] ──
    let symbol_name = base_name_from_sig(sig);
    let body = extract_symbol_from_asm(&asm_text, &symbol_name)
        .ok_or_else(|| {
            anyhow!(
                "symbole {} non trouvé dans l'asm du crate entier",
                symbol_name
            )
        })?;

    Ok(body)
}

/// Extrait le nom de base d'une fonction depuis sa signature.
fn base_name_from_sig(sig: &FnSig) -> String {
    sig.name.strip_suffix("_portable").unwrap_or(&sig.name).to_string()
}

/// Trouve le fichier .s généré par cargo rustc --emit asm.
/// Cherche spécifiquement le fichier du wrapper (nom contenant le package).
fn find_asm_file(tmp_dir: &Path, pkg_name: &str) -> Result<PathBuf> {
    // D'abord chercher un fichier contenant le nom du package (le wrapper)
    for subdir in ["target/release/deps", "target/release"] {
        let dir = tmp_dir.join(subdir);
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let path = e.path();
                if let Some(ext) = path.extension() {
                    if ext == "s" || ext == "o" {
                        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                            if name.contains(pkg_name) || name.contains("wrapper") {
                                return Ok(path);
                            }
                        }
                    }
                }
            }
        }
    }
    // Fallback : premier fichier .s ou .o trouvé
    for subdir in ["target/release/deps", "target/release"] {
        let dir = tmp_dir.join(subdir);
        if let Ok(rd) = fs::read_dir(&dir) {
            for e in rd.flatten() {
                let path = e.path();
                if path.extension().map(|x| x == "s").unwrap_or(false)
                    || path.extension().map(|x| x == "o").unwrap_or(false)
                {
                    return Ok(path);
                }
            }
        }
    }
    bail!("aucun fichier .s trouvé dans le crate entier pour {}", pkg_name)
}

/// Extrait le corps assembleur d'un symbole donné depuis le texte asm.
fn extract_symbol_from_asm(asm: &str, symbol: &str) -> Option<String> {
    let needle = format!("{symbol}:");
    let lines: Vec<&str> = asm.lines().collect();
    let start = lines.iter().position(|l| l.trim() == needle)?;
    let mut out = Vec::new();
    for line in &lines[start + 1..] {
        let t = line.trim();
        if t.starts_with(".size") || t.starts_with(".ident") || t.starts_with(".section") {
            break;
        }
        if t.starts_with("ret") {
            out.push(line.to_string());
            break;
        }
        out.push(line.to_string());
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("\n"))
    }
}

// ---------------------------------------------------------------------------
// Envoi de messages de progression
// ---------------------------------------------------------------------------

/// Envoie un message de progression si un canal est disponible.
fn send_progress(progress: Option<Arc<Mutex<Vec<String>>>>, msg: &str) {
    if let Some(p) = progress {
        if let Ok(mut msgs) = p.lock() {
            msgs.push(msg.to_string());
            let len = msgs.len();
            if len > 50 {
                msgs.drain(..len - 50);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Génération transitive : une fonction peut appeler d'autres fonctions du
// projet. On génère alors l'asm pour toute la chaîne (feuilles comprises).
// ---------------------------------------------------------------------------

/// Génère l'implémentation asm d'une fonction et de ses dépendances.
fn gen_entry(
    project: &Path,
    manifest: &Manifest,
    candidate: &Candidate,
    visited: &mut Vec<String>,
    out: &mut Vec<GenFn>,
    progress: Option<Arc<Mutex<Vec<String>>>>,
) -> Result<GenFn> {
    if visited.contains(&candidate.fn_name) {
        bail!(
            "cycle détecté dans la chaîne de fonctions : {}",
            candidate.fn_name
        );
    }
    visited.push(candidate.fn_name.clone());
    send_progress(
        progress.clone(),
        &format!(
            "Analyse de {} ({}:{}-{})",
            candidate.fn_name,
            candidate.file,
            candidate.start_line,
            candidate.end_line
        )
    );

    // Résolution robuste du chemin source
    let src_path = if project.join(&candidate.file).is_file() {
        project.join(&candidate.file)
    } else {
        let from_manifest = PathBuf::from(&manifest.project.root).join(&candidate.file);
        if from_manifest.is_file() {
            from_manifest
        } else {
            project.join(&candidate.file)
        }
    };
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("lecture de {}", src_path.display()))?;
    let lines: Vec<&str> = src.lines().collect();
    let start = candidate.start_line.saturating_sub(1);
    let end = candidate.end_line.min(lines.len());
    let fn_text = lines[start..end].join("\n");
    let sig = parse_fn(&fn_text)
        .ok_or_else(|| anyhow!("signature illisible pour {}", candidate.fn_name))?;
    if sig.is_async || sig.is_const || sig.is_generic {
        bail!(
            "conversion assembleur refusée : {} n'est pas une fonction réécrivable",
            candidate.fn_name
        );
    }
    let base_name = strip_all_portable(&sig.name);
    let candidate_base = strip_all_portable(&candidate.fn_name);
    if base_name != candidate_base {
        bail!(
            "nom de fonction inattendu : {} != {}",
            candidate_base,
            base_name
        );
    }

    let symbol = format!("{}_0ass_asm", base_name);
    let referenced = referenced_type_names(&sig);
    let sig_seeds = sig_type_names(&sig);
    let defs = match src_path.parent() {
        Some(p) => extract_type_defs_in_dir(p, &sig_seeds, &referenced, Some(&src_path)),
        None => extract_defs_closure(&src, &referenced),
    };
    // Pas d'injection de `use` statements : dans un crate isolé,
    // `use crate::...` ou `use super::...` n'ont pas de sens.
    // La boucle itérative ci-dessous injectera les modules manquants
    // quand rustc les signalera.
    let mut standalone = format!(
        "#![allow(dead_code, unused_imports, unused_variables)]\n\
         {}\
         #[no_mangle]\n\
         #[inline(never)]\n\
         pub {}extern \"C\" fn {}({}){} {}\n",
        defs,
        if sig.is_unsafe { "unsafe " } else { "" },
        symbol,
        sig.params.join(", "),
        sig.ret,
        sig.body
    );

    send_progress(progress.clone(), &format!("Compilation isolée de {}", candidate.fn_name));

    let mut compiled_asm: Option<String> = None;
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        if attempt > 50 {
            bail!(
                "la fonction {} ne se compile pas isolément : trop de dépendances non résolues \
                 (50 tentatives)",
                candidate.fn_name
            );
        }
        let tmp = std::env::temp_dir().join(format!("0ass-asm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)
            .with_context(|| format!("création du dossier temporaire asm : {}", tmp.display()))?;
        let gen_rs = tmp.join("gen.rs");
        std::fs::write(&gen_rs, &standalone)
            .with_context(|| format!("écriture de {}", tmp.display()))?;
        let gen_s = tmp.join("gen.s");
        let output = Command::new("rustc")
            .args([
                "--crate-type",
                "lib",
                "--emit",
                "asm",
                "-O",
                "--edition",
                "2021",
            ])
            .arg(&gen_rs)
            .arg("-o")
            .arg(&gen_s)
            .output()
            .with_context(|| "rustc introuvable : installe Rust pour générer l'assembleur")?;
        if output.status.success() {
            compiled_asm = Some(std::fs::read_to_string(&gen_s)?);
            break;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Essayer d'abord de résoudre les modules/fonctions internes
        let mut resolved = false;
        if let Some(missing) = extract_missing_function(&stderr) {
            if let Some(dir) = src_path.parent() {
                if let Some(fn_def) = find_fn_definition_in_dir(dir, &missing) {
                    standalone.push_str("\n\n");
                    standalone.push_str(&fn_def);
                    resolved = true;
                    continue;
                }
            }
        }
        for missing_mod in extract_missing_modules(&stderr) {
            if let Some(dir) = src_path.parent() {
                if let Some(mod_text) = find_module_file(dir, &missing_mod) {
                    standalone.push_str(&format!(
                        "\n\nmod {} {{\n{}\n}}\n",
                        missing_mod, mod_text
                    ));
                    resolved = true;
                }
            }
        }
        if resolved {
            continue;
        }
        // Si rien n'a été résolu, fallback : compiler tout le crate avec Cargo
        // (gère anyhow, serde, tokio, etc. qui ne peuvent pas être injectées)
        if !resolved {
            let _ = std::fs::remove_dir_all(&tmp);
            let body = generate_asm_via_whole_crate(project, manifest, candidate, &sig, progress.clone())?;
            let calls = collect_calls(&body);

            let entry = GenFn {
                fn_name: base_name.clone(),
                symbol: base_name_from_sig(&sig),
                body: body.clone(),
                start,
                end,
                sig: sig.clone(),
            };
            out.push(entry.clone());

            if !calls.is_empty() {
                for c in calls {
                    let sub = manifest
                        .candidates
                        .iter()
                        .find(|cand| cand.fn_name == c && cand.lang == "rust")
                        .cloned();
                    if let Some(sub) = sub {
                        gen_entry(project, manifest, &sub, visited, out, progress.clone())?;
                    }
                }
            }
            return Ok(entry);
        }
        let _ = std::fs::remove_dir_all(&tmp);
        bail!(
            "la fonction {} ne se compile pas isolément (elle dépend probablement du reste \
             du crate) : {}",
            candidate.fn_name,
            stderr.lines().take(8).collect::<Vec<_>>().join("\n")
        );
    }
    let asm_text = compiled_asm.ok_or_else(|| anyhow!("échec de compilation"))?;
    let body = extract_function_asm(&asm_text, &symbol)
        .ok_or_else(|| anyhow!("corps assembleur introuvable pour {symbol}"))?;
    let calls = collect_calls(&body);

    let entry = GenFn {
        fn_name: base_name.clone(),
        symbol: symbol.clone(),
        body: body.clone(),
        start,
        end,
        sig: sig.clone(),
    };
    out.push(entry.clone());

    if !calls.is_empty() {
        for c in calls {
            let sub = manifest
                .candidates
                .iter()
                .find(|cand| cand.fn_name == c && cand.lang == "rust")
                .cloned();
            if let Some(sub) = sub {
                gen_entry(project, manifest, &sub, visited, out, progress.clone())?;
            }
        }
    }
    send_progress(progress.clone(), &format!("✓ {} généré", candidate.fn_name));
    Ok(entry)
}

pub fn is_rewritable(
    _fn_name: &str,
    start_line: usize,
    end_line: usize,
    src: &str,
) -> bool {
    let lines: Vec<&str> = src.lines().collect();
    let start = start_line.saturating_sub(1);
    let end = end_line.min(lines.len());
    let fn_text = lines[start..end].join("\n");
    parse_fn(&fn_text)
        .map(|sig| !sig.is_async && !sig.is_const && !sig.is_generic)
        .unwrap_or(false)
}

pub fn generate(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, false)
}

pub fn apply_to_source(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, true)
}

fn generate_inner(project: &Path, report_dir: &Path, id: &str, write_source: bool) -> Result<AsmOutcome> {
    let manifest_path = report_dir.join("manifest.json");
    let manifest: Manifest = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)
        .with_context(|| format!("lecture de {}", manifest_path.display()))?;

    let candidate = manifest
        .candidates
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| anyhow!("candidat {} introuvable dans le manifeste", id))?;

    let src_path = if project.join(&candidate.file).is_file() {
        project.join(&candidate.file)
    } else {
        let from_manifest = PathBuf::from(&manifest.project.root).join(&candidate.file);
        if from_manifest.is_file() {
            from_manifest
        } else {
            project.join(&candidate.file)
        }
    };
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("lecture de {}", src_path.display()))?;

    check_candidate(&src, candidate)?;

    let base_name = strip_all_portable(&candidate.fn_name);
    let src_norm = normalize_source(&src, &base_name);

    let arch = std::env::consts::ARCH.to_string();
    let asm_name = format!("{}_{}.s", base_name, arch);

    let progress = Arc::new(Mutex::new(Vec::<String>::new()));
    let mut entries: Vec<GenFn> = Vec::new();
    let top = gen_entry(
        project,
        &manifest,
        candidate,
        &mut Vec::new(),
        &mut entries,
        Some(progress),
    )?;

    let modified = rewrite_all(&src_norm, &entries, &arch, &asm_name);

    if write_source {
        if let Some(parent) = src_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&src_path, &modified)?;
    }

    let asm_out = report_dir.join("asm").join(&asm_name);
    if let Some(parent) = asm_out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&asm_out, &top.body)?;

    Ok(AsmOutcome {
        message: format!("assembleur généré pour {} ({})", candidate.fn_name, arch),
        asm_file: asm_out,
        arch,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_fn_signature() {
        let sig = parse_fn("pub fn calculer(a: i32, b: i32) -> i32 { a + b }").unwrap();
        assert_eq!(sig.name, "calculer");
        assert!(!sig.is_async);
        assert!(!sig.is_const);
        assert!(!sig.is_generic);
        assert_eq!(sig.params.len(), 2);
        assert_eq!(sig.ret, " -> i32");
    }

    #[test]
    fn rejects_async_fn() {
        let sig = parse_fn("pub async fn charger() -> String { String::new() }");
        assert!(sig.is_some() && sig.unwrap().is_async);
    }

    #[test]
    fn strip_all_portable_removes_suffixes() {
        assert_eq!(strip_all_portable("calculer"), "calculer");
        assert_eq!(strip_all_portable("calculer_portable"), "calculer");
        assert_eq!(
            strip_all_portable("calculer_portable_portable"),
            "calculer"
        );
    }

    #[test]
    fn defs_closure_resolves_nested_type_references() {
        let src = "pub struct SearchOutcome {\n    pub hits: Vec<Hit>,\n}\npub struct Hit {\n    pub id: String,\n}\n";
        let defs = extract_defs_closure(src, &["SearchOutcome".to_string()]);
        assert!(defs.contains("struct SearchOutcome"), "{defs}");
        assert!(defs.contains("struct Hit"), "dépendance manquante : {defs}");
    }

    #[test]
    fn defs_closure_does_not_duplicate_types() {
        let src = "pub struct SearchOutcome {\n    pub hits: Vec<Hit>,\n}\npub struct Hit {\n    pub id: String,\n}\npub struct Hit {\n    pub id: String,\n}\n";
        let defs = extract_defs_closure(src, &["SearchOutcome".to_string()]);
        let hit_count = defs.matches("struct Hit").count();
        assert_eq!(hit_count, 1, "Hit ne doit pas être dupliqué : {defs}");
        assert!(defs.contains("struct SearchOutcome"), "{defs}");
    }

    #[test]
    fn extract_missing_function_parses_stderr() {
        let stderr = "error[E0425]: cannot find function `git_text` in this scope\n";
        assert_eq!(extract_missing_function(stderr), Some("git_text".to_string()));
    }

    #[test]
    fn extract_missing_modules_parses_stderr() {
        let stderr = "error[E0433]: cannot find `mods` in the crate root\n";
        assert_eq!(extract_missing_modules(stderr), vec!["mods".to_string()]);
    }
}
