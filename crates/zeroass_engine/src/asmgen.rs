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
use zeroass_core::profile::ProjectProfile;

/// Résultat de la génération.

/// Résultat de la génération.

/// Jeu d'instructions demandé pour l'extraction (`native`, `x86-64-v3`…).
/// `None` = générique (portable).
static ASM_TARGET_CPU: Mutex<Option<String>> = Mutex::new(None);

fn set_asm_target_cpu(value: Option<String>) {
    if let Ok(mut guard) = ASM_TARGET_CPU.lock() {
        *guard = value;
    }
}

fn asm_target_cpu() -> Option<String> {
    ASM_TARGET_CPU.lock().ok().and_then(|g| g.clone())
}

/// Repli portable conservé (compilé mais jamais exécuté) : garde en vie les
/// symboles appelés par l'assembleur.
static ASM_KEEP_FALLBACK: Mutex<bool> = Mutex::new(false);

fn set_asm_keep_fallback(value: bool) {
    if let Ok(mut guard) = ASM_KEEP_FALLBACK.lock() {
        *guard = value;
    }
}

fn keep_fallback_enabled() -> bool {
    ASM_KEEP_FALLBACK.lock().map(|g| *g).unwrap_or(false)
}

/// Vrai si l'asm est compilé pour un jeu d'instructions plus large que le
/// x86-64 générique (nécessite une détection à l'exécution + repli).
fn asm_native_enabled() -> bool {
    asm_target_cpu()
        .map(|v| v != "generic")
        .unwrap_or(false)
}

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
    /// Données référencées (pool de constantes : chaînes, tables de saut…),
    /// extraites séparément pour être émises via `global_asm!`.
    pub data: String,
    /// Appels externes restés non résolus (vide = fonction autonome).
    pub external: Vec<String>,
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

/// Directive de métadonnées (déroulement / debug) à **ne pas** recopier dans un
/// bloc `naked_asm!` : les cadres SEH (`.seh_*`) et CFI (`.cfi_*`) émis par
/// rustc pour la fonction d'origine seraient non fermés et feraient échouer
/// l'assembleur (« Unfinished frame! »).
fn is_meta_directive(t: &str) -> bool {
    t.starts_with(".seh_") || t.starts_with(".cfi_") || t.starts_with(".loc")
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
        // La fin de la fonction est marquée par `.size`/`.Lfunc_end` (ou un
        // nouveau bloc de directives). On ne s'arrête **jamais** sur `ret` :
        // une fonction peut contenir plusieurs `ret` (plusieurs blocs).
        if t.starts_with(".size")
            || t.starts_with(".Lfunc_end")
            || t.starts_with(".section")
            || t.starts_with(".ident")
            || t.starts_with(".globl")
            || (t.ends_with(':') && !t.starts_with(".L"))
        {
            break;
        }
        // On saute les métadonnées de déroulement / debug (cadre non fermé sinon).
        if is_meta_directive(t) {
            continue;
        }
        out.push(line.to_string());
    }
    if out.is_empty() {
        None
    } else {
        Some(out.join("\n"))
    }
}

/// Cibles brutes des instructions `call` d'un corps assembleur.
fn call_targets(body: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in body.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("call") else {
            continue;
        };
        // `callq`, `call` puis l'opérande.
        let rest = rest.trim_start_matches('q').trim();
        let sym = rest
            .trim_start_matches('*')
            .split(|c: char| c.is_whitespace() || c == '@' || c == '(')
            .next()
            .unwrap_or("")
            .trim();
        if !sym.is_empty() && !out.iter().any(|x| x == sym) {
            out.push(sym.to_string());
        }
    }
    out
}

/// Budgets de la fermeture d'appels : au-delà, on considère la fonction comme
/// non autonome (sinon on aspire tout le crate, exponentiellement).
const MAX_CLOSURE_SYMBOLS: usize = 300;
const MAX_CLOSURE_BYTES: usize = 2 * 1024 * 1024;

/// Index (colonne 0, terminé par `:`) des symboles définis dans les unités `.s`.
/// Une seule passe de lecture, puis des recherches O(1) : indispensable, sinon
/// chaque symbole rescannait des dizaines de mégaoctets.
struct AsmIndex<'a> {
    texts: &'a [&'a str],
    map: std::collections::HashMap<String, usize>,
}

impl<'a> AsmIndex<'a> {
    fn new(texts: &'a [&'a str]) -> Self {
        let mut map = std::collections::HashMap::new();
        for (i, t) in texts.iter().enumerate() {
            for line in t.lines() {
                if line.is_empty() || line.starts_with(|c: char| c.is_whitespace()) {
                    continue;
                }
                if let Some(name) = line.strip_suffix(':') {
                    if !name.contains(' ') {
                        map.entry(name.to_string()).or_insert(i);
                    }
                }
            }
        }
        AsmIndex { texts, map }
    }

    /// Texte contenant la définition du symbole.
    fn find(&self, symbol: &str) -> Option<&'a str> {
        self.map.get(symbol).map(|&i| self.texts[i])
    }
}

/// Assemble le corps et, transitivement, les définitions des symboles appelés
/// qui existent dans **n'importe quelle** unité `.s` du crate
/// (monomorphisations, drop glue, closures…). Renvoie le code réuni et la liste
/// des appels restés externes.
fn gather_local_closure(index: &AsmIndex, body: &str) -> (String, Vec<String>, bool) {
    use std::collections::HashSet;
    let mut code = String::from(body);
    let mut seen: HashSet<String> = HashSet::new();
    let mut queue: Vec<String> = call_targets(body);
    let mut truncated = false;
    while let Some(sym) = queue.pop() {
        if !seen.insert(sym.clone()) {
            continue;
        }
        // Budget : au-delà, la fonction dépend d'une chaîne d'appels trop
        // grande pour être transplantée (on ne peut pas aspirer tout le crate).
        if seen.len() > MAX_CLOSURE_SYMBOLS || code.len() > MAX_CLOSURE_BYTES {
            truncated = true;
            break;
        }
        let Some(asm_text) = index.find(&sym) else {
            continue;
        };
        let Some(b) = extract_symbol_from_asm(asm_text, &sym) else {
            continue;
        };
        for t in call_targets(&b) {
            if !seen.contains(&t) {
                queue.push(t);
            }
        }
        code.push('\n');
        code.push_str(&b);
    }
    // Symboles définis dans le code réuni.
    let mut defined: HashSet<String> = HashSet::new();
    for line in code.lines() {
        if let Some(name) = line.trim().strip_suffix(':') {
            if !name.starts_with('.') {
                defined.insert(name.to_string());
            }
        }
    }
    let mut external: Vec<String> = call_targets(&code)
        .into_iter()
        .filter(|c| !defined.contains(c))
        .collect();
    if truncated {
        external.push("(chaîne d'appels trop grande)".to_string());
    }
    (code, external, truncated)
}

/// Appels externes autorisés (bibliothèque C / runtime) : résolus à l'édition
/// de liens, ils ne bloquent pas la conversion.
fn is_allowed_external(sym: &str) -> bool {
    const ALLOWED: &[&str] = &[
        "memcpy",
        "memset",
        "memmove",
        "memcmp",
        "bcmp",
        "__rust_probestack",
        "__chkstk",
        "__chkstk_ms",
        "_alloca",
        "_Unwind_Resume",
    ];
    ALLOWED.contains(&sym)
}

fn is_label_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
}

/// Labels `.L…` référencés dans un texte asm (approximation lexicale).
fn referenced_labels(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 2 < b.len() {
        if b[i] == b'.' && b[i + 1] == b'L' && is_label_char(b[i + 2]) {
            let start = i;
            let mut j = i + 2;
            while j < b.len() && is_label_char(b[j]) {
                j += 1;
            }
            out.push(text[start..j].to_string());
            i = j;
        } else {
            i += 1;
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Labels `.L…` définis (ligne `label:`) dans un texte asm.
fn defined_labels(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let t = line.trim();
        if let Some(name) = t.strip_suffix(':') {
            if name.starts_with(".L") && !name.contains(' ') && name.len() > 2 {
                out.push(name.to_string());
            }
        }
    }
    out.sort();
    out.dedup();
    out
}

/// Extrait la définition d'un label (section + bloc de données) d'un asm complet.
fn extract_label_block(asm: &str, label: &str) -> Option<String> {
    let lines: Vec<&str> = asm.lines().collect();
    let idx = lines.iter().position(|l| l.trim() == format!("{label}:"))?;
    // Section courante : dernière directive `.section` avant le label.
    let mut section = String::new();
    for l in (0..idx).rev() {
        let t = lines[l].trim();
        if t.starts_with(".section") {
            section = t.to_string();
            break;
        }
        if t.starts_with(".text") {
            break;
        }
    }
    let mut block = String::new();
    for (k, l) in lines.iter().enumerate().skip(idx) {
        let t = l.trim();
        if k > idx
            && (t.ends_with(':')
                || t.starts_with(".size")
                || t.starts_with(".section")
                || t.starts_with(".globl")
                || t.starts_with(".ident")
                || t.starts_with(".def")
                || t.starts_with(".text")
                || t.starts_with(".seh_")
                || t.starts_with(".cfi_")
                || t.starts_with(".loc")
                || t.starts_with(".scl")
                || t.starts_with(".type")
                || t.starts_with(".endef"))
        {
            break;
        }
        block.push_str(l);
        block.push('\n');
    }
    let mut out = String::new();
    if !section.is_empty() {
        out.push_str(&section);
        out.push('\n');
    }
    // ALIGNEMENT OBLIGATOIRE : les constantes SIMD sont chargées par `movdqa`
    // (16 octets). L'alignement émis par rustc précède le label, donc il n'est
    // pas capturé par l'extraction : on le réémet ici.
    out.push_str("\t.p2align\t4\n");
    out.push_str(&block);
    Some(out)
}

/// Extrait, depuis l'ensemble des unités `.s` d'un crate, les définitions des
/// labels `.L…` référencés par `body` mais définis ailleurs (pool de
/// constantes), de façon transitive.
fn extract_referenced_data(index: &AsmIndex, body: &str) -> String {
    use std::collections::HashSet;
    let defined: HashSet<String> = defined_labels(body).into_iter().collect();
    let mut wanted: Vec<String> = referenced_labels(body)
        .into_iter()
        .filter(|l| !defined.contains(l))
        .collect();
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = String::new();
    let mut idx = 0usize;
    while idx < wanted.len() {
        let label = wanted[idx].clone();
        idx += 1;
        if !seen.insert(label.clone()) {
            continue;
        }
        let block = index.find(&label).and_then(|t| extract_label_block(t, &label));
        if let Some(block) = block {
            for r in referenced_labels(&block) {
                if !defined.contains(&r) && !wanted.contains(&r) {
                    wanted.push(r);
                }
            }
            out.push_str(&block);
            if !out.ends_with('\n') {
                out.push('\n');
            }
        }
    }
    if !out.is_empty() {
        // Revenir dans `.text` après les données.
        out.push_str(".text\n");
    }
    out
}

/// Préfixe tous les labels locaux `.L…` par `0ass_<symbol>_`. Le préfixe ne
/// commence pas par `.L` : les labels deviennent des symboles locaux, résolus
/// entre le bloc `naked_asm!` (code) et le bloc `global_asm!` (données).
fn prefix_labels(text: &str, symbol: &str) -> String {
    // Le préfixe commence par `_` : un symbole assembleur ne peut pas commencer
    // par un chiffre (d'où l'échec avec `0ass_…`).
    text.replace(".L", &format!("_0ass_{symbol}_"))
}

/// Encode un bloc asm en littéral de chaîne Rust (pour `global_asm!`).
fn asm_string_block(text: &str) -> String {
    // Les accolades sont des délimiteurs de gabarit dans `asm!`/`global_asm!` :
    // elles doivent être doublées, sinon « unmatched `}` found ».
    let escaped = text
        .replace('{', "{{")
        .replace('}', "}}")
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!("\"{escaped}\"")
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

/// Échappe une ligne d'assembleur pour l'insérer dans un littéral Rust.
fn asm_string_literal(line: &str) -> String {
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
fn naked_asm_block(body: &str, symbol: &str) -> String {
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

/// Construit le remplacement d'une fonction : repli portable (corps d'origine)
/// + implémentation `naked_asm!` pour l'architecture courante + wrapper qui
/// conserve la signature publique.
fn build_replacement(entry: &GenFn, arch: &str) -> String {
    let sig = &entry.sig;
    let name = &entry.fn_name;
    let symbol = &entry.symbol;
    let params = sig.params.join(", ");
    let args = sig.args.join(", ");
    // Les paramètres `mut` ne sont pas admis dans une fonction `naked`.
    let naked_params: Vec<String> = sig
        .params
        .iter()
        .map(|p| p.trim().strip_prefix("mut ").unwrap_or(p.trim()).to_string())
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
    let native = asm_native_enabled() && arch == "x86_64";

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

    if keep_fallback_enabled() {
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

/// Décalage (octet) du début de la ligne `line0` (0-based).
fn line_start(src: &str, line0: usize) -> usize {
    let bytes = src.as_bytes();
    let mut line = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if line == line0 {
            return i;
        }
        if bytes[i] == b'\n' {
            line += 1;
        }
        i += 1;
    }
    src.len()
}

/// Réécrit la source : chaque fonction générée est **remplacée** (jamais
/// dupliquée) par le bloc repli + assembleur + wrapper.
fn rewrite_all(src: &str, entries: &[GenFn], arch: &str) -> String {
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
        let block = build_replacement(entry, arch);
        out.replace_range(start..end, &block);
    }
    out
}

// ---------------------------------------------------------------------------
// Génération via le crate entier (fallback)
// ---------------------------------------------------------------------------

/// Lance `cargo build --release` en lisant stderr en temps réel
/// pour compter les crates compilées et envoyer la progression.
#[allow(dead_code)]
fn run_cargo_build_with_progress(
    tmp_dir: &Path,
    target_dir: Option<&Path>,
    progress: Option<Arc<Mutex<Vec<String>>>>,
) -> Result<(std::process::ExitStatus, String)> {
    use std::io::{BufRead, BufReader};

    let mut cmd = std::process::Command::new("cargo");
    cmd.args(["build", "--release"])
        .current_dir(tmp_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    // Réutiliser le cache de compilation du projet analysé (évite de
    // recompiler les 372 dépendances à chaque fois).
    if let Some(td) = target_dir {
        cmd.env("CARGO_TARGET_DIR", td);
    }
    let mut child = cmd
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
#[allow(dead_code)]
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

/// Trouve le dossier contenant `Cargo.toml` en remontant depuis un chemin donné
/// (fichier ou dossier). On part du **fichier source réellement résolu** plutôt
/// que du `project` fourni : cela reste correct même si le projet passé par
/// l'appelant diffère de la racine du manifeste (ex. dossiers imbriqués de même
/// nom).
fn find_cargo_root_from(path: &Path) -> Option<PathBuf> {
    let mut dir = if path.is_dir() { path } else { path.parent()? };
    for _ in 0..30 {
        if dir.join("Cargo.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
    None
}

/// Résout le chemin d'un fichier source : d'abord depuis le projet, puis depuis
/// la racine du manifeste (utile quand l'appelant et le manifeste divergent).
fn resolve_source_path(project: &Path, manifest_root: &str, file_rel: &str) -> Option<PathBuf> {
    let from_project = project.join(file_rel);
    if from_project.is_file() {
        return Some(from_project);
    }
    let from_manifest = PathBuf::from(manifest_root).join(file_rel);
    if from_manifest.is_file() {
        return Some(from_manifest);
    }
    None
}

/// Marqueurs d'identification des shims temporaires d'extraction.
///
/// Construits à l'exécution (concaténation de morceaux) : la chaîne complète
/// n'apparaît **jamais** dans le code source de 0ass lui-même. Sans cela,
/// exporter 0ass avec 0ass tronquerait ses propres fichiers (le marqueur
/// serait pris pour un shim).
fn shim_markers() -> [String; 2] {
    [
        format!("// 0ass ({}) : shim d'extraction asm", "temporaire"),
        format!("// 0ass ({}) : shim temporaire d'extraction.", "lot"),
    ]
}

/// Vrai si `src[pos..]` commence, **en début de ligne**, par un marqueur de shim.
/// Un marqueur à l'intérieur d'une chaîne ou d'un commentaire indenté est ignoré.
fn shim_starts_at(src: &str, pos: usize, marker: &str) -> bool {
    let bytes = src.as_bytes();
    let at_line_start = pos == 0 || bytes.get(pos - 1) == Some(&b'\n');
    at_line_start && src[pos..].starts_with(marker)
}

/// Retire un shim d'extraction éventuellement présent (idempotent : sans shim,
/// la source est renvoyée inchangée). Seuls les marqueurs en début de ligne
/// comptent, et l'on retire les deux sauts de ligne insérés avant le shim :
/// les fins de ligne (CRLF/LF) du fichier d'origine restent à l'octet près.
fn strip_shim(src: &str) -> String {
    let mut cut: Option<usize> = None;
    for marker in shim_markers() {
        let mut from = 0usize;
        while let Some(rel) = src[from..].find(&marker) {
            let abs = from + rel;
            if shim_starts_at(src, abs, &marker) {
                cut = Some(cut.map_or(abs, |c| c.min(abs)));
                break;
            }
            from = abs + marker.len();
        }
    }
    match cut {
        Some(pos) => {
            let bytes = src.as_bytes();
            let mut c = pos;
            for _ in 0..2 {
                if c > 0 && bytes[c - 1] == b'\n' {
                    c -= 1;
                } else {
                    break;
                }
            }
            src[..c].to_string()
        }
        None => src.to_string(),
    }
}

/// Génère l'assembleur d'une fonction en la compilant **dans son propre crate**.
///
/// La compilation isolée échoue dès que la fonction dépend du reste du crate
/// (modules, types, helpers privés). Un crate *wrapper* externe, lui, ne voit
/// que les items publics et au bon chemin — d'où des échecs. La méthode
/// robuste : injecter temporairement un `#[no_mangle] extern "C"` contenant
/// **le corps d'origine** dans le fichier de la fonction (donc avec tous ses
/// imports et types en portée), compiler le crate avec `--emit asm`, extraire
/// le symbole, puis **restaurer** le fichier.
fn generate_asm_via_whole_crate(
    project: &Path,
    manifest: &Manifest,
    candidate: &Candidate,
    sig: &FnSig,
    progress: Option<Arc<Mutex<Vec<String>>>>,
    strict: bool,
) -> Result<(String, String, Vec<String>)> {
    let src_path = resolve_source_path(project, &manifest.project.root, &candidate.file)
        .ok_or_else(|| {
            anyhow!(
                "fichier source introuvable : {} (projet : {}, racine du manifeste : {})",
                candidate.file,
                project.display(),
                manifest.project.root
            )
        })?;
    let crate_root = find_cargo_root_from(&src_path).ok_or_else(|| {
        anyhow!(
            "aucun Cargo.toml au-dessus de {} (pour {})",
            src_path.display(),
            candidate.file
        )
    })?;

    let raw = std::fs::read_to_string(&src_path)
        .with_context(|| format!("lecture de {}", src_path.display()))?;
    // Auto-réparation : retirer un éventuel shim laissé par une exécution
    // interrompue (sinon la compilation échoue sur un symbole dupliqué).
    let original = strip_shim(&raw);

    let base = base_name_from_sig(sig);
    let symbol = format!("{base}_0ass_asm");

    // Shim : le corps d'origine, compilé dans son module (items privés inclus).
    let shim = format!(
        "\n\n// 0ass (temporaire) : shim d'extraction asm, retiré après compilation.\n\
         #[allow(dead_code, unused_imports, unused_variables, improper_ctypes_definitions)]\n\
         #[no_mangle]\n\
         #[inline(never)]\n\
         pub {}extern \"C\" fn {symbol}({params}){ret} {body}\n",
        if sig.is_unsafe { "unsafe " } else { "" },
        symbol = symbol,
        params = sig.params.join(", "),
        ret = sig.ret,
        body = sig.body,
    );
    std::fs::write(&src_path, format!("{original}{shim}"))
        .with_context(|| format!("écriture du shim dans {}", src_path.display()))?;

    // Quoi qu'il arrive, on restaure le fichier d'origine.
    let outcome =
        build_crate_and_extract(&crate_root, &symbol, &candidate.fn_name, progress, strict);
    let _ = std::fs::write(&src_path, &original);
    outcome
}

/// Arguments `cargo rustc` **communs** aux deux chemins (export en lot et
/// conversion unitaire).
///
/// Indispensable : avec des réglages différents (LTO activé d'un côté, désactivé
/// de l'autre), le code généré diffère, les monomorphisations sont fusionnées ou
/// non, et le verdict de l'export ne correspond plus à ce que fait `Assembleur`.
fn cargo_rustc_args(target: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["rustc".to_string()];
    args.extend(target.iter().cloned());
    for a in [
        "--release",
        "--config",
        "profile.release.lto=false",
        "--",
        "--emit",
        "asm",
        "-C",
        "debuginfo=0",
    ] {
        args.push(a.to_string());
    }
    if let Some(cpu) = asm_target_cpu() {
        if cpu != "generic" {
            args.push("-C".to_string());
            args.push(format!("target-cpu={cpu}"));
        }
    }
    args
}

/// Compile chaque cible du crate (`--lib`, puis chaque `--bin`) avec
/// `--emit asm` et extrait le corps du symbole demandé.
fn build_crate_and_extract(
    crate_root: &Path,
    symbol: &str,
    fn_name: &str,
    progress: Option<Arc<Mutex<Vec<String>>>>,
    strict: bool,
) -> Result<(String, String, Vec<String>)> {
    send_progress(
        progress.clone(),
        "Compilation du crate pour extraire l'assembleur (cargo rustc --emit asm)...",
    );
    let mut last_err: Option<anyhow::Error> = None;
    for target in crate_targets(crate_root) {
        match build_and_extract_once(crate_root, symbol, fn_name, &target, strict) {
            Ok(res) => return Ok(res),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("extraction impossible pour {symbol}")))
}

fn build_and_extract_once(
    crate_root: &Path,
    symbol: &str,
    fn_name: &str,
    target: &[String],
    strict: bool,
) -> Result<(String, String, Vec<String>)> {
    let args = cargo_rustc_args(target);

    let mut cmd = std::process::Command::new("cargo");
    cmd.args(&args)
        .current_dir(crate_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = cmd
        .output()
        .with_context(|| "cargo introuvable pour compiler le crate")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(15).collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        bail!("échec de la compilation du crate pour {fn_name} :\n{tail}");
    }

    let target_dir = cargo_target_dir(crate_root).unwrap_or_else(|| crate_root.join("target"));
    // Toutes les unités `.s` du crate : les monomorphisations et le pool de
    // constantes peuvent vivre dans une autre unité que celle du symbole.
    let mut files = Vec::new();
    collect_asm_files(&target_dir, &mut files, 0);
    let mut texts: Vec<String> = Vec::new();
    for f in files {
        if let Ok(t) = std::fs::read_to_string(&f) {
            texts.push(t);
        }
    }
    let all: Vec<&str> = texts.iter().map(|s| s.as_str()).collect();
    let index = AsmIndex::new(&all);
    let asm_text = index.find(symbol).ok_or_else(|| {
        anyhow!(
            "symbole {symbol} introuvable dans l'asm du crate (recherché sous {})",
            target_dir.display()
        )
    })?;
    let body = extract_symbol_from_asm(asm_text, symbol)
        .ok_or_else(|| anyhow!("corps assembleur introuvable pour {symbol}"))?;
    finalize_asm(&index, &body, fn_name, strict)
}

/// Tronque un symbole manglé pour un message d'erreur lisible.
fn short_sym(s: &str) -> String {
    if s.chars().count() <= 34 {
        s.to_string()
    } else {
        let tail: String = s.chars().skip(s.chars().count() - 34).collect();
        format!("…{tail}")
    }
}

/// Finalise l'extraction : fermeture des appels locaux, vérification
/// d'autonomie, extraction des données. Renvoie `(code, données)` ou une
/// erreur claire si la fonction n'est pas convertible de façon autonome.
fn finalize_asm(
    index: &AsmIndex,
    body0: &str,
    fn_name: &str,
    strict: bool,
) -> Result<(String, String, Vec<String>)> {
    let (code, external, truncated) = gather_local_closure(index, body0);
    let blocking: Vec<String> = external
        .into_iter()
        .filter(|s| !is_allowed_external(s))
        .collect();
    if strict {
        if truncated {
            bail!(
                "{fn_name} non convertible en source : chaîne d'appels trop grande \
                 (>{MAX_CLOSURE_SYMBOLS} symboles ou >2 Mo). Utilise l'export non destructif."
            );
        }
        if !blocking.is_empty() {
            let sample = blocking
                .iter()
                .take(3)
                .map(|s| short_sym(s))
                .collect::<Vec<_>>()
                .join(", ");
            bail!(
                "{fn_name} non convertible en source : {} appel(s) externe(s) non résoluble(s) \
                 (ex. {sample}). Utilise l'export non destructif pour obtenir l'assembleur de \
                 référence sans modifier la source.",
                blocking.len()
            );
        }
        if code.contains(".refptr") {
            bail!(
                "{fn_name} non convertible en source : pointeurs d'import `.refptr` non \
                 supportés. Utilise l'export non destructif."
            );
        }
    }
    let data = extract_referenced_data(index, &code);
    Ok((code, data, blocking))
}

/// Répertoire `target` du crate (via `cargo metadata`).
fn cargo_target_dir(crate_root: &Path) -> Option<PathBuf> {
    let out = std::process::Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(crate_root)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("target_directory")
        .and_then(|t| t.as_str())
        .map(PathBuf::from)
}

/// Cherche, sous le répertoire `target`, le fichier `.s` contenant le symbole.
#[allow(dead_code)]
///
/// Selon le projet et la configuration, rustc peut écrire l'asm dans
/// `target/<profil>/deps/`, `target/<profil>/`, ou même dans
/// `target/<profil>/build/<crate>/<hash>/out/` : on parcourt donc récursivement.
fn find_asm_with_symbol(target_dir: &Path, symbol: &str) -> Option<PathBuf> {
    let needle = format!("\n{symbol}:");
    let mut candidates: Vec<PathBuf> = Vec::new();
    collect_asm_files(target_dir, &mut candidates, 0);
    // Les fichiers les plus récents d'abord.
    candidates.sort_by_key(|p| {
        std::cmp::Reverse(
            p.metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0),
        )
    });
    for path in candidates {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if text.contains(&needle) || text.starts_with(&format!("{symbol}:")) {
                return Some(path);
            }
        }
    }
    None
}

/// Collecte récursivement les fichiers `.s` (hors `incremental`).
fn collect_asm_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.is_dir() {
            if path.file_name().map(|n| n == "incremental").unwrap_or(false) {
                continue;
            }
            collect_asm_files(&path, out, depth + 1);
        } else if path.extension().map(|x| x == "s").unwrap_or(false) {
            out.push(path);
        }
    }
}

/// Extrait le nom de base d'une fonction depuis sa signature.
fn base_name_from_sig(sig: &FnSig) -> String {
    sig.name.strip_suffix("_portable").unwrap_or(&sig.name).to_string()
}

/// Extrait le corps assembleur d'un symbole donné depuis le texte asm.
fn extract_symbol_from_asm(asm: &str, symbol: &str) -> Option<String> {
    let needle = format!("{symbol}:");
    let lines: Vec<&str> = asm.lines().collect();
    let start = lines.iter().position(|l| l.trim() == needle)?;
    let mut out = Vec::new();
    for line in &lines[start + 1..] {
        let t = line.trim();
        // Fin de fonction uniquement : on garde tous les `ret` (plusieurs blocs).
        if t.starts_with(".size")
            || t.starts_with(".Lfunc_end")
            || t.starts_with(".ident")
            || t.starts_with(".section")
            || t.starts_with(".globl")
            || (t.ends_with(':') && !t.starts_with(".L"))
        {
            break;
        }
        // Métadonnées de déroulement / debug : exclues (cadre non fermé sinon).
        if is_meta_directive(t) {
            continue;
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
    strict: bool,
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

    // Résolution robuste du chemin source (projet, puis racine du manifeste).
    let src_path = resolve_source_path(project, &manifest.project.root, &candidate.file)
        .ok_or_else(|| anyhow!("fichier source introuvable : {}", candidate.file))?;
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
        // Trop de dépendances pour l'injection isolée : on bascule sur la
        // compilation du crate entier (traitement après la boucle).
        if attempt > 50 {
            break;
        }
        let tmp = std::env::temp_dir().join(format!("0ass-asm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp)
            .with_context(|| format!("création du dossier temporaire asm : {}", tmp.display()))?;
        let gen_rs = tmp.join("gen.rs");
        std::fs::write(&gen_rs, &standalone)
            .with_context(|| format!("écriture de {}", tmp.display()))?;
        let gen_s = tmp.join("gen.s");
        let mut rustc = Command::new("rustc");
        rustc.args([
            "--crate-type",
            "lib",
            "--emit",
            "asm",
            "-O",
            "--edition",
            "2021",
        ]);
        if let Some(cpu) = asm_target_cpu() {
            if cpu != "generic" {
                rustc.arg("-C").arg(format!("target-cpu={cpu}"));
            }
        }
        let output = rustc
            .arg(&gen_rs)
            .arg("-o")
            .arg(&gen_s)
            .output()
            .with_context(|| "rustc introuvable : installe Rust pour générer l'assembleur")?;
        if output.status.success() {
            compiled_asm = Some(std::fs::read_to_string(&gen_s)?);
            let _ = std::fs::remove_dir_all(&tmp);
            break;
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Essayer d'abord de résoudre les modules/fonctions internes.
        let mut resolved = false;
        if let Some(missing) = extract_missing_function(&stderr) {
            if let Some(dir) = src_path.parent() {
                if let Some(fn_def) = find_fn_definition_in_dir(dir, &missing) {
                    standalone.push_str("\n\n");
                    standalone.push_str(&fn_def);
                    resolved = true;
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
        let _ = std::fs::remove_dir_all(&tmp);
        if resolved {
            continue;
        }
        // Rien à résoudre : on passe au crate entier.
        break;
    }

    // ── Chemin A : compilation isolée réussie ──
    if let Some(asm_text) = compiled_asm {
        let body0 = extract_function_asm(&asm_text, &symbol)
            .ok_or_else(|| anyhow!("corps assembleur introuvable pour {symbol}"))?;
        let texts = [asm_text.as_str()];
        let index = AsmIndex::new(&texts);
        let (body, data, external) =
            finalize_asm(&index, &body0, &candidate.fn_name, strict)?;
        let calls = collect_calls(&body0);
        let entry = GenFn {
            fn_name: base_name.clone(),
            symbol: symbol.clone(),
            body: body.clone(),
            data,
            external,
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
                    gen_entry(project, manifest, &sub, visited, out, progress.clone(), strict)?;
                }
            }
        }
        send_progress(progress.clone(), &format!("✓ {} généré", candidate.fn_name));
        return Ok(entry);
    }

    // ── Chemin B : fallback, compilation du crate entier (items privés inclus) ──
    let (body, data, external) = generate_asm_via_whole_crate(
        project,
        manifest,
        candidate,
        &sig,
        progress.clone(),
        strict,
    )?;
    let calls = collect_calls(&body);
    let entry = GenFn {
        fn_name: base_name.clone(),
        symbol: format!("{}_0ass_asm", base_name),
        body: body.clone(),
        data,
        external,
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
                gen_entry(project, manifest, &sub, visited, out, progress.clone(), strict)?;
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
    // Les fonctions de test ne sont pas compilées en release : leur conversion
    // en assembleur n'a aucun sens (et casse la compilation du shim).
    if is_test_fn(&lines, start) {
        return false;
    }
    parse_fn(&fn_text)
        .map(|sig| !sig.is_async && !sig.is_const && !sig.is_generic)
        .unwrap_or(false)
}

/// Détecte une fonction de test via ses attributs (`#[test]`, `#[cfg(test)]`,
/// `#[tokio::test]`…) placés juste avant la définition.
fn is_test_fn(lines: &[&str], start: usize) -> bool {
    let mut i = start;
    while i > 0 {
        i -= 1;
        let t = lines[i].trim();
        if t.is_empty() || t.starts_with("///") || t.starts_with("//") {
            continue;
        }
        if t.starts_with("#[") {
            let lower = t.to_ascii_lowercase();
            if lower.contains("test") || lower.contains("bench") {
                return true;
            }
            continue;
        }
        break;
    }
    false
}

/// Localise une fonction par son nom dans une source et renvoie ses lignes
/// (1-based, bornes incluses). Indispensable pour enchaîner les conversions :
/// les numéros du manifeste deviennent périmés dès qu'un fichier est réécrit.
fn locate_function(src: &str, name: &str) -> Option<(usize, usize)> {
    let (start, end, _) = locate_function_full(src, name)?;
    Some((start, end))
}

/// Comme [`locate_function`], mais renvoie aussi l'offset (octet) **juste après**
/// l'accolade fermante : c'est là qu'on insère un shim pour rester dans le même
/// module (et donc garder `use`, types et helpers en portée).
fn locate_function_full(src: &str, name: &str) -> Option<(usize, usize, usize)> {
    let needle = format!("fn {name}");
    let bytes = src.as_bytes();
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut from = 0usize;
    while let Some(rel) = src[from..].find(&needle) {
        let abs = from + rel;
        let after = abs + needle.len();
        let before_ok = abs == 0 || !is_ident(bytes[abs - 1]);
        let after_ok = after >= bytes.len() || !is_ident(bytes[after]);
        if before_ok && after_ok {
            let open = src[after..].find('(')? + after;
            let close = matching_paren(src, open)?;
            let brace = src[close + 1..].find('{')? + close + 1;
            let mut depth = 0i32;
            let mut end = None;
            for (i, c) in src[brace..].char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => {
                        depth -= 1;
                        if depth == 0 {
                            end = Some(brace + i);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let end = end?;
            // Numéro de ligne (1-based) = nombre de sauts de ligne avant l'index.
            let start_line = src[..abs].matches('\n').count() + 1;
            let end_line = src[..=end].matches('\n').count() + 1;
            return Some((start_line, end_line, end + 1));
        }
        from = abs + needle.len();
    }
    None
}

/// Compile le crate (`cargo build`, profil dev) pour vérifier que le lien passe.
fn verify_link(crate_root: &Path) -> Result<()> {
    let out = std::process::Command::new("cargo")
        .arg("build")
        .current_dir(crate_root)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output()
        .with_context(|| "cargo introuvable pour vérifier le lien")?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    let tail: Vec<&str> = err.lines().rev().take(12).collect();
    let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    bail!("cargo build :\n{tail}")
}

/// Chemin du fichier source d'un candidat (résolu projet → racine du manifeste).
pub fn resolve_source_for(project: &Path, report_dir: &Path, id: &str) -> Result<PathBuf> {
    let manifest = crate::campaign::load_manifest(report_dir)?;
    let candidate = manifest
        .candidates
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| anyhow!("candidat {} introuvable dans le manifeste", id))?;
    resolve_source_path(project, &manifest.project.root, &candidate.file)
        .ok_or_else(|| anyhow!("fichier source introuvable : {}", candidate.file))
}

pub fn generate(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, false, true)
}

pub fn apply_to_source(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, true, true)
}

// ---------------------------------------------------------------------------
// Export en lot : une seule compilation pour tous les candidats
// ---------------------------------------------------------------------------

/// Autonomie d'un candidat, produite par l'export en lot.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct AutonomyInfo {
    /// La fonction est-elle convertible en source (aucun appel externe) ?
    pub autonomous: bool,
    /// Nombre d'appels externes non résolus.
    pub external: usize,
    /// Explication lisible.
    pub note: String,
}

impl AutonomyInfo {
    fn no(note: impl Into<String>) -> Self {
        AutonomyInfo {
            autonomous: false,
            external: 0,
            note: note.into(),
        }
    }
}

/// Résultat d'un export en lot.
#[derive(Debug, Clone, Default)]
pub struct BatchOutcome {
    pub total: usize,
    pub autonomous: usize,
    pub message: String,
}

fn batch_symbol(id: &str) -> String {
    format!("_0assx_{id}")
}

/// Blocs `impl` / `trait` d'une source (bornes de lignes 1-based, incluses).
fn impl_or_trait_spans(src: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut line_starts = vec![0usize];
    for (i, b) in src.as_bytes().iter().enumerate() {
        if *b == b'\n' {
            line_starts.push(i + 1);
        }
    }
    for (ln, &start) in line_starts.iter().enumerate() {
        let end = src[start..].find('\n').map(|p| start + p).unwrap_or(src.len());
        let t = src[start..end].trim_start();
        let is_block = t.starts_with("impl ")
            || t.starts_with("impl<")
            || t.starts_with("unsafe impl ")
            || t.starts_with("trait ");
        if !is_block {
            continue;
        }
        let Some(open_rel) = src[start..].find('{') else {
            continue;
        };
        let open = start + open_rel;
        let mut depth = 0i32;
        let mut close = None;
        for (i, c) in src[open..].char_indices() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(open + i);
                        break;
                    }
                }
                _ => {}
            }
        }
        if let Some(c) = close {
            let a = ln + 1;
            let b = src[..=c].matches('\n').count() + 1;
            spans.push((a, b));
        }
    }
    spans
}

/// Cibles compilables d'un crate, d'après `cargo metadata`.
///
/// `--bins` échoue si le crate n'a aucun binaire (« target filter `bins`
/// specified, but no targets matched »), et `cargo rustc` refuse les arguments
/// `rustc` s'ils visent plusieurs cibles : on énumère donc précisément
/// `--lib`, puis `--bin <nom>` pour chaque binaire.
fn crate_targets(crate_root: &Path) -> Vec<Vec<String>> {
    let fallback = vec![vec!["--lib".to_string()]];
    let out = std::process::Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .current_dir(crate_root)
        .output();
    let Ok(o) = out else { return fallback };
    if !o.status.success() {
        return fallback;
    }
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else {
        return fallback;
    };
    let manifest = crate_root.join("Cargo.toml");
    let canon = manifest.canonicalize().unwrap_or(manifest);
    let mut targets: Vec<Vec<String>> = Vec::new();
    let mut bins: Vec<Vec<String>> = Vec::new();
    for p in v["packages"].as_array().into_iter().flatten() {
        let mp = p["manifest_path"].as_str().unwrap_or("");
        let same = std::path::Path::new(mp)
            .canonicalize()
            .map(|c| c == canon)
            .unwrap_or(false);
        if !same {
            continue;
        }
        for t in p["targets"].as_array().into_iter().flatten() {
            let kinds: Vec<&str> = t["kind"]
                .as_array()
                .map(|a| a.iter().filter_map(|k| k.as_str()).collect())
                .unwrap_or_default();
            let name = t["name"].as_str().unwrap_or("");
            if kinds.iter().any(|k| k.starts_with("lib")) {
                targets.push(vec!["--lib".to_string()]);
            } else if kinds.iter().any(|k| *k == "bin") && !name.is_empty() {
                bins.push(vec!["--bin".to_string(), name.to_string()]);
            }
        }
    }
    targets.extend(bins);
    if targets.is_empty() {
        fallback
    } else {
        targets
    }
}

/// Compile le crate en `--emit asm` (toutes ses cibles, une par une).
/// En cas d'échec, renvoie la stderr **complète** (diagnostic par localisation).
fn build_crate_asm(crate_root: &Path) -> Result<(), String> {
    let mut last: Option<String> = None;
    for target in crate_targets(crate_root) {
        let args = cargo_rustc_args(&target);
        let out = std::process::Command::new("cargo")
            .args(&args)
            .current_dir(crate_root)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output();
        match out {
            Ok(o) if o.status.success() => return Ok(()),
            Ok(o) => {
                let e = String::from_utf8_lossy(&o.stderr).to_string();
                last = Some(e);
            }
            Err(e) => last = Some(format!("cargo introuvable : {e}")),
        }
    }
    Err(last.unwrap_or_else(|| "compilation impossible".to_string()))
}

/// Écrit les artefacts d'un candidat (asm, remplacement, note) et renvoie son
/// autonomie.
#[allow(clippy::too_many_arguments)]
fn write_one(
    asm_dir: &Path,
    base: &str,
    arch: &str,
    sig: &FnSig,
    body: String,
    data: String,
    external: Vec<String>,
    full: bool,
) -> Result<AutonomyInfo> {
    let symbol = format!("{base}_0ass_asm");
    let entry = GenFn {
        fn_name: base.to_string(),
        symbol,
        body: body.clone(),
        data: data.clone(),
        external: external.clone(),
        start: 0,
        end: 0,
        sig: sig.clone(),
    };
    let stem = format!("{base}_{arch}");
    let asm_text = if data.is_empty() {
        body
    } else {
        format!("{}\n{}", body, data)
    };
    std::fs::write(asm_dir.join(format!("{stem}.s")), asm_text)?;
    // Le remplacement Rust n'est utile que s'il peut se lier : on ne l'écrit
    // pour les fonctions non autonomes qu'en mode « export complet ».
    let write_replacement = full || external.is_empty();
    if write_replacement {
        std::fs::write(
            asm_dir.join(format!("{stem}_replacement.rs")),
            build_replacement(&entry, arch),
        )?;
    }
    let mut notes = format!(
        "Fonction          : {}\nArchitecture      : {}\n",
        base, arch
    );
    if external.is_empty() {
        notes.push_str("Autonomie         : OK (aucun appel externe non résolu)\n");
    } else {
        notes.push_str(&format!(
            "Autonomie         : NON AUTONOME — {} appel(s) externe(s)\n",
            external.len()
        ));
        for s in external.iter().take(25) {
            notes.push_str(&format!("  - {s}\n"));
        }
    }
    std::fs::write(asm_dir.join(format!("{stem}_notes.txt")), notes)?;
    Ok(AutonomyInfo {
        autonomous: external.is_empty(),
        external: external.len(),
        note: if external.is_empty() {
            "autonome".into()
        } else {
            format!("{} appel(s) externe(s)", external.len())
        },
    })
}

/// Candidat préparé pour l'export en lot.
struct BatchItem {
    id: String,
    name: String,
    file: PathBuf,
    sig: FnSig,
    shim: String,
    /// Offset d'insertion du shim (juste après la fonction, même module).
    insert: usize,
}

/// Injecte les shims, compile, puis restaure **toujours** les fichiers.
fn try_batch_build(
    root: &Path,
    items: &[&BatchItem],
    originals: &std::collections::BTreeMap<PathBuf, String>,
) -> Result<(), String> {
    let mut files: Vec<PathBuf> = Vec::new();
    for it in items {
        if !files.contains(&it.file) {
            files.push(it.file.clone());
        }
    }
    for file in &files {
        let mut text = originals.get(file).cloned().unwrap_or_default();
        // Insertion de la fin vers le début : les offsets restent valides, et le
        // shim se trouve dans le **même module** que la fonction (use/types en
        // portée), pas à la fin du fichier.
        let mut mine: Vec<&&BatchItem> = items.iter().filter(|i| &i.file == file).collect();
        mine.sort_by_key(|i| std::cmp::Reverse(i.insert));
        for it in mine {
            let at = it.insert.min(text.len());
            text.insert_str(at, &it.shim);
        }
        if let Err(e) = std::fs::write(file, text) {
            return Err(format!("écriture de {} : {e}", file.display()));
        }
    }
    let result = build_crate_asm(root);
    for file in &files {
        if let Some(orig) = originals.get(file) {
            let _ = std::fs::write(file, orig);
        }
    }
    result
}

/// Identifie le shim fautif à partir de l'erreur de rustc (`--> fichier:ligne`).
///
/// Bien plus efficace que la bissection : un seul build par shim fautif au lieu
/// de `log₂(N)`.
fn culprit_from_error(
    err: &str,
    items: &[&BatchItem],
    originals: &std::collections::BTreeMap<PathBuf, String>,
) -> Option<String> {
    // (id, fichier normalisé, première ligne du shim, dernière ligne)
    let mut spans: Vec<(String, String, usize, usize)> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for it in items {
        if !files.contains(&it.file) {
            files.push(it.file.clone());
        }
    }
    for file in &files {
        let Some(orig) = originals.get(file) else {
            continue;
        };
        // Reconstitue le fichier injecté exactement comme `try_batch_build`.
        let mut text = orig.clone();
        let mut mine: Vec<&&BatchItem> = items.iter().filter(|i| &i.file == file).collect();
        mine.sort_by_key(|i| std::cmp::Reverse(i.insert));
        for m in &mine {
            let at = m.insert.min(text.len());
            text.insert_str(at, &m.shim);
        }
        for it in mine {
            if let Some(p) = text.find(&batch_symbol(&it.id)) {
                let start = text[..p].matches('\n').count() + 1;
                let end = start + it.shim.matches('\n').count();
                spans.push((
                    it.id.clone(),
                    file.to_string_lossy().replace('/', "\\"),
                    start,
                    end,
                ));
            }
        }
    }

    for line in err.lines() {
        let t = line.trim();
        let Some(rest) = t.strip_prefix("--> ") else {
            continue;
        };
        // `chemin:ligne:colonne` (le chemin Windows contient `C:\`).
        let mut parts: Vec<&str> = rest.rsplitn(3, ':').collect();
        if parts.len() < 3 {
            continue;
        }
        let _col = parts[0];
        let line_no: usize = match parts[1].trim().parse() {
            Ok(n) => n,
            Err(_) => continue,
        };
        let path = parts[2].replace('/', "\\");
        for (id, file, start, end) in &spans {
            if file.ends_with(&path) && line_no >= *start && line_no <= *end {
                return Some(id.clone());
            }
        }
    }
    None
}

/// Extrait et écrit les artefacts des candidats **du build qui vient d'avoir
/// lieu** (les fichiers `.s` sont écrasés à chaque compilation).
fn batch_extract(
    root: &Path,
    items: &[&BatchItem],
    asm_dir: &Path,
    report_dir: &Path,
    arch: &str,
    full: bool,
    info: &mut std::collections::BTreeMap<String, AutonomyInfo>,
    processed: &mut usize,
    total: usize,
) {
    let target_dir = cargo_target_dir(root).unwrap_or_else(|| root.join("target"));
    let mut asm_texts: Vec<String> = Vec::new();
    {
        let mut files = Vec::new();
        collect_asm_files(&target_dir, &mut files, 0);
        for f in files {
            if let Ok(t) = std::fs::read_to_string(&f) {
                asm_texts.push(t);
            }
        }
    }
    let all: Vec<&str> = asm_texts.iter().map(|s| s.as_str()).collect();
    let index = AsmIndex::new(&all);
    for it in items {
        *processed += 1;
        send_progress(
            Some(progress_messages()),
            &format!("[{processed}/{total}] {}", it.name),
        );
        let symbol = batch_symbol(&it.id);
        let entry = match index.find(&symbol) {
            None => AutonomyInfo::no("symbole absent de l'asm"),
            Some(asm_text) => match extract_symbol_from_asm(asm_text, &symbol) {
                None => AutonomyInfo::no("corps asm introuvable"),
                Some(body0) => {
                    let (code, external, _truncated) = gather_local_closure(&index, &body0);
                    let external: Vec<String> = external
                        .into_iter()
                        .filter(|s| !is_allowed_external(s))
                        .collect();
                    let data = extract_referenced_data(&index, &code);
                    match write_one(asm_dir, &it.name, arch, &it.sig, code, data, external, full) {
                        Ok(i) => i,
                        Err(e) => AutonomyInfo::no(format!("écriture : {e}")),
                    }
                }
            },
        };
        info.insert(it.id.clone(), entry);
        // Persistance incrémentale : une interruption ne perd plus le travail.
        persist_autonomy(report_dir, info);
    }
}

/// Première(s) ligne(s) utile(s) d'une erreur de compilation, pour la note.
fn short_error(text: &str) -> String {
    let text = text.to_string();
    let mut picked: Vec<&str> = text
        .lines()
        .map(|l| l.trim())
        .filter(|l| {
            !l.is_empty()
                && (l.starts_with("error")
                    || l.contains("-->")
                    || l.starts_with("cannot")
                    || l.starts_with("expected")
                    || l.starts_with("unresolved")
                    || l.starts_with("mismatched")
                    || l.starts_with("no method"))
        })
        .take(3)
        .collect();
    if picked.is_empty() {
        picked = text.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).take(2).collect();
    }
    let joined = picked.join(" | ");
    let joined = joined.replace('\n', " ");
    if joined.chars().count() > 220 {
        let trunc: String = joined.chars().take(220).collect();
        format!("{trunc}…")
    } else {
        joined
    }
}

/// Écrit `autonomy.json` (best effort, ne bloque pas l'export).
fn persist_autonomy(report_dir: &Path, info: &std::collections::BTreeMap<String, AutonomyInfo>) {
    if let Ok(text) = serde_json::to_string_pretty(info) {
        let _ = std::fs::write(report_dir.join("autonomy.json"), text);
    }
}

/// Bissection : isole les shims qui empêchent la compilation.
///
/// Renvoie `(lot sain, [(id, raison)])`. Le dernier build effectué peut être un
/// sous-ensemble : l'appelant doit **reconstruire** le lot sain avant d'extraire
/// (les fichiers `.s` sont écrasés à chaque compilation).
fn bisect_good<'a>(
    root: &Path,
    items: &[&'a BatchItem],
    originals: &std::collections::BTreeMap<PathBuf, String>,
) -> (Vec<&'a BatchItem>, Vec<(String, String)>) {
    let mut good: Vec<&BatchItem> = Vec::new();
    let mut bad: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<Vec<&BatchItem>> = vec![items.to_vec()];
    while let Some(set) = stack.pop() {
        if set.is_empty() {
            continue;
        }
        match try_batch_build(root, &set, originals) {
            Ok(()) => good.extend(set),
            Err(e) => {
                if set.len() == 1 {
                    bad.push((set[0].id.clone(), short_error(&e)));
                } else {
                    let mid = set.len() / 2;
                    let (a, b) = set.split_at(mid);
                    stack.push(a.to_vec());
                    stack.push(b.to_vec());
                }
            }
        }
    }
    (good, bad)
}

/// Exporte **tous** les candidats du manifeste en une seule compilation.
///
/// Non destructif (shims temporaires retirés) ; écrit `autonomy.json` dans le
/// rapport et les artefacts par fonction. En cas d'échec de la compilation
/// groupée, on retombe fichier par fichier, puis candidat par candidat.
pub fn export_all(project: &Path, report_dir: &Path) -> Result<BatchOutcome> {
    use std::collections::BTreeMap;

    let manifest = crate::campaign::load_manifest(report_dir)?;
    let arch = std::env::consts::ARCH.to_string();
    let asm_dir = report_dir.join("asm");
    std::fs::create_dir_all(&asm_dir)?;
    let total = manifest.candidates.len();
    // Jeu d'instructions demandé par le profil du projet.
    let profile = ProjectProfile::load_or_default(project);
    set_asm_target_cpu(profile.asm.target_cpu.clone());
    set_asm_keep_fallback(profile.asm.keep_fallback);
    let full_export = profile.asm.full_export;

    // Regroupement par crate.
    let mut groups: BTreeMap<PathBuf, Vec<BatchItem>> = BTreeMap::new();
    let mut info: BTreeMap<String, AutonomyInfo> = BTreeMap::new();

    for cand in &manifest.candidates {
        let base = strip_all_portable(&cand.fn_name);
        let Some(src_path) = resolve_source_path(project, &manifest.project.root, &cand.file)
        else {
            info.insert(cand.id.clone(), AutonomyInfo::no("fichier source introuvable"));
            continue;
        };
        let Some(root) = find_cargo_root_from(&src_path) else {
            info.insert(cand.id.clone(), AutonomyInfo::no("aucun Cargo.toml"));
            continue;
        };
        let Ok(src) = std::fs::read_to_string(&src_path) else {
            info.insert(cand.id.clone(), AutonomyInfo::no("fichier illisible"));
            continue;
        };
        if src.contains(&format!("fn {base}_0ass_asm")) {
            info.insert(
                cand.id.clone(),
                AutonomyInfo::no("déjà convertie"),
            );
            continue;
        }
        let Some((start, end, insert)) = locate_function_full(&src, &base) else {
            info.insert(cand.id.clone(), AutonomyInfo::no("fonction introuvable"));
            continue;
        };
        if impl_or_trait_spans(&src)
            .into_iter()
            .any(|(a, b)| start >= a && start <= b)
        {
            info.insert(
                cand.id.clone(),
                AutonomyInfo::no("méthode de type/trait (contexte de classe)"),
            );
            continue;
        }
        let lines: Vec<&str> = src.lines().collect();
        let fn_text = lines[(start - 1)..end.min(lines.len())].join("\n");
        let Some(sig) = parse_fn(&fn_text) else {
            info.insert(cand.id.clone(), AutonomyInfo::no("signature illisible"));
            continue;
        };
        if sig.is_async || sig.is_const || sig.is_generic {
            info.insert(
                cand.id.clone(),
                AutonomyInfo::no("async/const/générique"),
            );
            continue;
        }
        let symbol = batch_symbol(&cand.id);
        let shim = format!(
            "\n\n// 0ass (lot) : shim temporaire d'extraction.\n\
             #[allow(dead_code, unused_imports, unused_variables, improper_ctypes_definitions)]\n\
             #[no_mangle]\n\
             #[inline(never)]\n\
             pub {}extern \"C\" fn {symbol}({params}){ret} {body}\n",
            if sig.is_unsafe { "unsafe " } else { "" },
            symbol = symbol,
            params = sig.params.join(", "),
            ret = sig.ret,
            body = sig.body,
        );
        groups.entry(root).or_default().push(BatchItem {
            id: cand.id.clone(),
            name: base,
            file: src_path,
            sig,
            shim,
            insert,
        });
    }

    // Origine de chaque fichier (pour restauration exacte).
    let mut originals: BTreeMap<PathBuf, String> = BTreeMap::new();
    for items in groups.values() {
        for it in items {
            if !originals.contains_key(&it.file) {
                if let Ok(text) = std::fs::read_to_string(&it.file) {
                    originals.insert(it.file.clone(), strip_shim(&text));
                }
            }
        }
    }

    let mut processed = 0usize;
    let mut error_log = String::new();
    for (root, items) in groups {
        // 1) Build groupé, puis retrait **ciblé** des shims fautifs d'après la
        //    localisation donnée par rustc : un seul build par shim fautif
        //    (au lieu de log₂(N) avec la bissection).
        let mut remaining: Vec<&BatchItem> = items.iter().collect();
        let mut bad: Vec<(String, String)> = Vec::new();
        let mut grouped_error: Option<String> = None;
        // Vrai si le dernier build réussi porte exactement sur `remaining`
        // (évite une recompilation inutile avant extraction).
        let mut last_built_ok = false;
        let mut guard = 0usize;
        while !remaining.is_empty() && guard <= items.len() + 2 {
            guard += 1;
            match try_batch_build(&root, &remaining, &originals) {
                Ok(()) => {
                    last_built_ok = true;
                    break;
                }
                Err(err) => {
                    if grouped_error.is_none() {
                        grouped_error = Some(err.clone());
                    }
                    if let Some(id) = culprit_from_error(&err, &remaining, &originals) {
                        bad.push((id.clone(), short_error(&err)));
                        remaining.retain(|i| i.id != id);
                        continue;
                    }
                    // Pas de localisation exploitable : bissection du reste.
                    let (good, more_bad) = bisect_good(&root, &remaining, &originals);
                    bad.extend(more_bad);
                    remaining = good;
                    last_built_ok = false;
                    break;
                }
            }
        }

        if let Some(err) = &grouped_error {
            let _ = std::fs::write(asm_dir.join("grouped-error.log"), err);
            if std::env::var_os("0ASS_BATCH_STOP").is_some() {
                persist_autonomy(report_dir, &info);
                return Ok(BatchOutcome {
                    total,
                    autonomous: 0,
                    message: format!("arrêt diagnostic : {}", short_error(err)),
                });
            }
        }

        // 2) Un seul build avec **tout** le lot sain, puis extraction : les
        //    fichiers `.s` sont écrasés à chaque compilation, donc le dernier
        //    build doit couvrir exactement ce qu'on veut extraire.
        if !remaining.is_empty() {
            let build = if last_built_ok {
                Ok(())
            } else {
                try_batch_build(&root, &remaining, &originals)
            };
            match build {
                Ok(()) => batch_extract(
                    &root,
                    &remaining,
                    &asm_dir,
                    report_dir,
                    &arch,
                    full_export,
                    &mut info,
                    &mut processed,
                    total,
                ),
                Err(e) => {
                    for it in &remaining {
                        processed += 1;
                        info.insert(
                            it.id.clone(),
                            AutonomyInfo::no(format!("compilation en échec : {}", short_error(&e))),
                        );
                    }
                }
            }
        }

        for (id, reason) in bad {
            processed += 1;
            info.insert(
                id.clone(),
                AutonomyInfo::no(format!("compilation en échec : {reason}")),
            );
            error_log.push_str(&format!("{id}\t{reason}\n"));
        }
    }

    // Journal des erreurs de compilation des shims (diagnostic).
    if !error_log.is_empty() {
        let _ = std::fs::write(asm_dir.join("batch-errors.log"), &error_log);
    }

    // 4) Consignation.
    let autonomous = info.values().filter(|i| i.autonomous).count();
    persist_autonomy(report_dir, &info);
    let message = format!(
        "export en lot : {} autonome(s) / {} candidat(s) — artefacts dans {}",
        autonomous,
        total,
        asm_dir.display()
    );
    Ok(BatchOutcome {
        total,
        autonomous,
        message,
    })
}

/// Export **non destructif** : écrit l'assembleur de référence, le remplacement
/// Rust prêt à coller et une note, sans jamais modifier la source du projet.
/// Fonctionne même pour les fonctions non autonomes (exportées alors comme
/// référence, avec la liste des symboles externes manquants).
pub fn export_artifacts(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, false, false)
}

fn generate_inner(
    project: &Path,
    report_dir: &Path,
    id: &str,
    write_source: bool,
    strict: bool,
) -> Result<AsmOutcome> {
    let manifest_path = report_dir.join("manifest.json");
    let manifest: Manifest = serde_json::from_str(&std::fs::read_to_string(&manifest_path)?)
        .with_context(|| format!("lecture de {}", manifest_path.display()))?;
    // Réglages demandés par le profil du projet.
    let profile = ProjectProfile::load_or_default(project);
    set_asm_target_cpu(profile.asm.target_cpu.clone());
    set_asm_keep_fallback(profile.asm.keep_fallback);
    // Repli conservé : on accepte des appels externes (le repli les garde dans
    // le binaire) et on vérifie le lien après écriture.
    let allow_external = profile.asm.keep_fallback;
    let strict = strict && !(write_source && allow_external);

    let candidate = manifest
        .candidates
        .iter()
        .find(|c| c.id == id)
        .ok_or_else(|| anyhow!("candidat {} introuvable dans le manifeste", id))?;

    let src_path = resolve_source_path(project, &manifest.project.root, &candidate.file)
        .ok_or_else(|| anyhow!("fichier source introuvable : {}", candidate.file))?;
    let src = std::fs::read_to_string(&src_path)
        .with_context(|| format!("lecture de {}", src_path.display()))?;

    let base_name = strip_all_portable(&candidate.fn_name);

    // Déjà convertie ? La fonction existe alors sous `<nom>_0ass_asm`.
    if src.contains(&format!("fn {base_name}_0ass_asm")) {
        bail!(
            "{} est déjà convertie en assembleur — supprime le bloc 0ass pour recommencer",
            candidate.fn_name
        );
    }

    // Relocalisation : les numéros de ligne du manifeste sont périmés dès qu'une
    // conversion précédente a réécrit ce fichier.
    let (start_line, end_line) =
        locate_function(&src, &base_name).unwrap_or((candidate.start_line, candidate.end_line));
    let mut eff = candidate.clone();
    eff.start_line = start_line;
    eff.end_line = end_line;
    let candidate = &eff;

    check_candidate(&src, candidate)?;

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
        strict,
    )?;

    let modified = rewrite_all(&src_norm, &entries, &arch);

    if write_source {
        // Garde-fou : sans repli conservé, on n'écrit jamais une source qui ne
        // se lierait pas.
        if !top.external.is_empty() && !allow_external {
            bail!(
                "{} non convertible en source : {} appel(s) externe(s) non résoluble(s).",
                candidate.fn_name,
                top.external.len()
            );
        }
        if let Some(parent) = src_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&src_path, &modified)?;

        // Avec repli conservé : le lien doit être vérifié. En cas d'échec, on
        // restaure la source (aucune modification laissée derrière).
        if !top.external.is_empty() {
            let crate_root = find_cargo_root_from(&src_path)
                .ok_or_else(|| anyhow!("aucun Cargo.toml pour vérifier le lien"))?;
            if let Err(e) = verify_link(&crate_root) {
                let _ = std::fs::write(&src_path, &src);
                bail!("conversion rejetée (lien en échec), source restaurée : {e}");
            }
        }
    }

    let asm_dir = report_dir.join("asm");
    if let Some(parent) = (asm_dir.join(&asm_name)).parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Fichier assembleur complet : code puis données référencées.
    let asm_out = asm_dir.join(&asm_name);
    let asm_text = if top.data.is_empty() {
        top.body.clone()
    } else {
        format!("{}\n{}", top.body, top.data)
    };
    std::fs::write(&asm_out, &asm_text)?;

    // Export non destructif : snippet prêt à coller + note d'autonomie.
    if !write_source {
        let stem = format!("{}_{}", base_name, arch);
        let snippet = build_replacement(&top, &arch);
        std::fs::write(asm_dir.join(format!("{stem}_replacement.rs")), &snippet)?;

        let mut notes = format!(
            "Fonction          : {}\nFichier           : {} (lignes {}-{})\nArchitecture      : {}\n",
            candidate.fn_name, candidate.file, candidate.start_line, candidate.end_line, arch
        );
        if top.external.is_empty() {
            notes.push_str("Autonomie         : OK (aucun appel externe non résolu)\n");
            notes.push_str("\nCe bloc peut être collé tel quel (voir *_replacement.rs).\n");
        } else {
            notes.push_str(&format!(
                "Autonomie         : NON AUTONOME — {} appel(s) externe(s) non résoluble(s)\n",
                top.external.len()
            ));
            notes.push_str("\nRéférence uniquement : le bloc ne se liera pas tel quel.\n");
            notes.push_str("Symboles externes (extrait) :\n");
            for s in top.external.iter().take(25) {
                notes.push_str(&format!("  - {s}\n"));
            }
            if top.external.len() > 25 {
                notes.push_str(&format!("  … et {} autre(s)\n", top.external.len() - 25));
            }
        }
        std::fs::write(asm_dir.join(format!("{stem}_notes.txt")), notes)?;
    }

    let message = if write_source {
        format!("assembleur appliqué à {} ({})", candidate.fn_name, arch)
    } else if top.external.is_empty() {
        format!("export non destructif de {} ({}) : autonome", candidate.fn_name, arch)
    } else {
        format!(
            "export non destructif de {} ({}) : référence ({} appel(s) externe(s))",
            candidate.fn_name,
            arch,
            top.external.len()
        )
    };

    Ok(AsmOutcome {
        message,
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

    #[test]
    fn asm_braces_are_escaped_for_templates() {
        // `asm!`/`global_asm!` interprètent `{` et `}` : elles doivent être doublées.
        assert_eq!(asm_string_literal("mov {rax}"), "\"mov {{rax}}\"");
        assert_eq!(asm_string_block("a{b}c"), "\"a{{b}}c\"");
    }

    #[test]
    fn culprit_is_located_from_rustc_error() {
        use std::collections::BTreeMap;
        let dir = std::env::temp_dir().join(format!("0ass-culprit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        let original = "fn a() {}\n\nfn b() {}\n".to_string();
        std::fs::write(&file, &original).unwrap();
        let sig = parse_fn("fn b() {}").unwrap();
        let shim = "\n\n// 0ass (lot) : shim temporaire d'extraction.\n#[no_mangle]\npub extern \"C\" fn _0assx_A1() {}\n";
        let item = BatchItem {
            id: "A1".into(),
            name: "b".into(),
            file: file.clone(),
            sig,
            shim: shim.to_string(),
            insert: original.len(),
        };
        let mut originals = BTreeMap::new();
        originals.insert(file.clone(), original.clone());

        // Ligne de l'erreur au cœur du shim.
        let injected = format!("{original}{shim}");
        let pos = injected.find("_0assx_A1").unwrap();
        let line = injected[..pos].matches('\n').count() + 1;
        let err = format!(
            "error: expected one of `!`\n  --> {}:{line}:5\n",
            file.display()
        );
        assert_eq!(
            culprit_from_error(&err, &[&item], &originals),
            Some("A1".to_string())
        );
        // Une ligne hors du shim ne désigne personne.
        let err2 = format!("error: x\n  --> {}:1:1\n", file.display());
        assert_eq!(culprit_from_error(&err2, &[&item], &originals), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_keeps_all_return_blocks() {
        let asm = "sym:\n\tjne .LBB0_2\n\txorl %eax, %eax\n\tretq\n.LBB0_2:\n\tmovq $1, %rax\n\tretq\n.size sym, .-sym\n";
        let body = extract_function_asm(asm, "sym").unwrap();
        assert!(body.contains(".LBB0_2"), "{body}");
        assert_eq!(body.matches("retq").count(), 2, "{body}");
        assert!(!body.contains(".size"), "{body}");
    }

    #[test]
    fn naked_block_uniquifies_labels_and_flags_att() {
        let block =
            naked_asm_block("\tje .LBB0_1\n\txorl %eax, %eax\n.LBB0_1:\n\tretq", "foo_0ass_asm");
        assert!(block.contains("_0ass_foo_0ass_asm_BB0_1"), "{block}");
        assert!(block.contains("options(att_syntax)"), "{block}");
    }

    #[test]
    fn line_start_is_byte_accurate_with_crlf() {
        // a \r \n b b \r \n c c c \r \n
        let src = "a\r\nbb\r\nccc\r\n";
        assert_eq!(line_start(src, 0), 0);
        assert_eq!(line_start(src, 1), 3);
        assert_eq!(line_start(src, 2), 7);
    }

    #[test]
    fn replacement_is_well_formed_and_has_no_pubfn() {
        let sig = parse_fn("pub fn f(a: i32) -> i32 { a + 1 }").unwrap();
        let entry = GenFn {
            fn_name: "f".into(),
            symbol: "f_0ass_asm".into(),
            body: "\tmovl %edi, %eax\n\tretq".into(),
            data: String::new(),
            external: Vec::new(),
            start: 0,
            end: 1,
            sig,
        };
        let out = build_replacement(&entry, "x86_64");
        assert!(!out.contains("pubfn"), "{out}");
        assert!(out.contains("pub fn f("), "{out}");
        assert!(out.contains("#[unsafe(naked)]"), "{out}");
        assert!(out.contains("core::arch::naked_asm!"), "{out}");
        assert!(out.contains("f_0ass_asm(a)"), "{out}");
        assert!(out.contains("#[cfg(not(target_arch = \"x86_64\"))]"), "{out}");
    }

    #[test]
    fn test_functions_are_not_rewritable() {
        let src = "#[test]\nfn t() { let mut x = 0; for i in 0..3 { x += i; } }\n\npub fn f() { let mut x = 0; for i in 0..3 { x += i; } }\n";
        assert!(!is_rewritable("t", 2, 2, src), "la fonction de test doit être exclue");
        assert!(is_rewritable("f", 4, 4, src), "la fonction normale doit rester");
    }

    #[test]
    fn cfg_test_attribute_is_detected() {
        let src = "#[cfg(test)]\nfn helper() { let mut x = 0; for i in 0..3 { x += i; } }\n";
        assert!(is_test_fn(&src.lines().collect::<Vec<_>>(), 1));
    }

    #[test]
    fn strip_shim_restores_bytes_exactly() {
        let original = "pub fn f() -> u32 {\r\n    1\r\n}\r\n";
        let marker = &shim_markers()[0];
        let with_shim = format!("{original}\n\n{marker} x\n#[no_mangle]\npub extern \"C\" fn f() {{}}\n");
        assert_eq!(strip_shim(&with_shim), original, "CRLF doit être préservé");
        assert_eq!(strip_shim(original), original, "sans shim, inchangé");
    }

    #[test]
    fn strip_shim_ignores_marker_inside_source_string() {
        // Régression : le marqueur apparaissant dans une chaîne ne doit JAMAIS
        // tronquer le fichier (incident lors d'un export de 0ass par lui-même).
        let marker = &shim_markers()[0];
        let src = format!("const M: &str = \"{marker}\";\n\npub fn f() {{}}\n");
        assert_eq!(strip_shim(&src), src);
    }

    #[test]
    fn strip_shim_removes_batch_marker_too() {
        let original = "pub fn f() {}\n";
        let marker = &shim_markers()[1];
        let with_shim = format!("{original}\n\n{marker}\n#[no_mangle]\npub extern \"C\" fn _0assx_A1() {{}}\n");
        assert_eq!(strip_shim(&with_shim), original);
    }

    #[test]
    fn extraction_strips_unwind_directives() {
        let asm = "sym:\n\t.seh_proc sym\n\t.seh_pushreg %rbx\n\tpushq %rbx\n\t.seh_endprologue\n\tretq\n\t.cfi_endproc\n\t.loc 1 2 0\n.Lfunc_end0:\n\t.size sym, .-sym\n";
        let body = extract_function_asm(asm, "sym").unwrap();
        assert!(!body.contains(".seh_"), "{body}");
        assert!(!body.contains(".cfi_"), "{body}");
        assert!(!body.contains(".loc"), "{body}");
        assert!(body.contains("pushq %rbx"), "{body}");
        assert!(body.contains("retq"), "{body}");
        assert!(!body.contains(".size"), "{body}");
    }
}
