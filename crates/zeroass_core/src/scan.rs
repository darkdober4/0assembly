//! Scan multi-langages : repère les fonctions susceptibles de gagner en vitesse.
//!
//! Le scanner est volontairement **générique** : il s'appuie sur les descripteurs
//! de [`crate::lang`] (commentaires, chaînes, motifs de définition, mots-clés)
//! et ne contient aucune logique propre à un langage. Ajouter un langage = ajouter
//! une entrée dans le registre.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use regex::Regex;

use crate::lang::{self, BodyStyle, LangProfile};

/// Répertoires ignorés par défaut.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "target",
    "node_modules",
    ".svn",
    ".hg",
    "vendor",
    "dist",
    "build",
    "out",
    ".venv",
    "venv",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".cargo",
    ".idea",
    ".vscode",
    "coverage",
    "bin",
    "obj",
];

/// Taille maximale d'un fichier analysé (octets).
pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Confiance dans le diagnostic d'un candidat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    Low,
    Medium,
    High,
}

/// Un candidat issu du scan statique.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ScanHit {
    /// Chemin relatif à la racine du projet.
    pub rel_path: String,
    /// Identifiant du langage.
    pub lang: String,
    /// Nom de la fonction.
    pub fn_name: String,
    /// Première ligne (1-based).
    pub start_line: usize,
    /// Dernière ligne (1-based).
    pub end_line: usize,
    /// Nombre de lignes.
    pub lines: usize,
    /// Score de « profitabilité » estimé (statique).
    pub score: f64,
    /// Confiance du diagnostic.
    pub confidence: Confidence,
    /// Signaux détectés, lisibles par un humain.
    pub signals: Vec<String>,
    /// Compteurs bruts derrière les signaux (utilisés pour choisir la stratégie).
    pub metrics: SignalMetrics,
}

/// Compteurs bruts des signaux, mesurés **dans** la boucle.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct SignalMetrics {
    /// Nombre de boucles dans la fonction.
    pub loops: usize,
    /// Nombre d'allocations après le début de la première boucle.
    pub allocs: usize,
    /// Nombre d'appels « sensibles » après le début de la première boucle.
    pub hot: usize,
    /// Nombre d'indexations de collection après le début de la première boucle.
    pub indexed: usize,
    /// Nombre d'accumulations numériques (`+=`, `-=`, ...) dans la boucle.
    pub numeric_accum: usize,
    /// Nombre de constructions de collection (`push`, `append`, ...) dans la boucle.
    pub collection_build: usize,
    /// Nombre d'opérations arithmétiques binaires dans la boucle.
    pub arith_ops: usize,
}

/// Options du scan.
#[derive(Debug, Clone)]
pub struct ScanOptions {
    /// Racines à parcourir (répertoires, ou fichiers).
    pub roots: Vec<PathBuf>,
    /// Noms de répertoires exclus.
    pub excludes: Vec<String>,
    /// Nombre maximal de candidats retournés.
    pub max_hits: usize,
}

impl Default for ScanOptions {
    fn default() -> Self {
        Self {
            roots: Vec::new(),
            excludes: DEFAULT_EXCLUDES.iter().map(|s| s.to_string()).collect(),
            max_hits: 500,
        }
    }
}

// ---------------------------------------------------------------------------
// Masquage : commentaires et chaînes sont remplacés par des espaces.
// ---------------------------------------------------------------------------
//
// Version **octets** : `out` conserve la longueur exacte du source, donc les
// offsets (regex, `LineIndex`, `body_end`) restent valides même en UTF-8.

fn starts_with(src: &str, at: usize, needle: &str) -> bool {
    src.get(at..).is_some_and(|s| s.starts_with(needle))
}

fn find_seq(src: &str, from: usize, needle: &str) -> Option<usize> {
    if needle.is_empty() {
        return None;
    }
    src.get(from..)?.find(needle).map(|p| from + p)
}

fn mask_range(out: &mut [u8], from: usize, to: usize) {
    let end = to.min(out.len());
    if from >= end {
        return;
    }
    // `fill` utilise `memset` (vectorisé) ; `memchr` saute les newlines.
    let mut start = from;
    while let Some(rel) = memchr::memchr(b'\n', &out[start..end]) {
        let nl = start + rel;
        out[start..nl].fill(b' ');
        start = nl + 1;
    }
    out[start..end].fill(b' ');
}

/// Délimiteur de fin d'une chaîne brute : `"` + les `#` d'ouverture.
fn raw_close(open: &str) -> String {
    let last = open.chars().last().unwrap_or('"');
    let hashes = open.chars().rev().skip(1).take_while(|c| *c == '#').count();
    format!("{last}{}", "#".repeat(hashes))
}

/// Fin d'un littéral de caractère : `'x'` (3 octets) ou `'\n'` (4).
fn char_literal_end(src: &str, at: usize) -> Option<usize> {
    let bytes = src.as_bytes();
    if at + 2 >= bytes.len() || bytes[at + 1] == b'\'' {
        return None;
    }
    if bytes[at + 1] == b'\\' {
        if at + 3 < bytes.len() && bytes[at + 3] == b'\'' {
            return Some(at + 4);
        }
        return None;
    }
    if bytes[at + 2] == b'\'' {
        return Some(at + 3);
    }
    None
}

/// Longueur d'ouverture et délimiteur de fermeture d'une chaîne brute Rust.
fn rust_raw_string(src: &str, at: usize) -> Option<(usize, String)> {
    let bytes = src.as_bytes();
    let mut i = at + 1;
    let mut hashes = 0usize;
    while i < bytes.len() && bytes[i] == b'#' {
        hashes += 1;
        i += 1;
    }
    if i >= bytes.len() || bytes[i] != b'"' {
        return None;
    }
    let close = format!("\"{}", "#".repeat(hashes));
    Some((i - at + 1, close))
}

/// Masque commentaires et contenus de chaînes par des espaces (octets).
pub fn mask_source(src: &str, language: &LangProfile) -> String {
    let mut out = src.as_bytes().to_vec();
    let n = src.len();
    let mut i = 0usize;

    while i < n {
        let c = out[i];
        if let Some((open, close)) = language.block_comment {
            if starts_with(src, i, open) {
                let start = i + open.len();
                let end = find_seq(src, start, close).unwrap_or(n);
                mask_range(&mut out, i, end);
                i = end;
                continue;
            }
        }
        let mut handled = false;
        for lc in language.line_comments {
            if starts_with(src, i, lc) {
                let end = line_end_bytes(src, i);
                mask_range(&mut out, i, end);
                i = end;
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        if language.char_literals && c == b'\'' {
            if let Some(end) = char_literal_end(src, i) {
                mask_range(&mut out, i, end);
                i = end;
                handled = true;
            }
        }
        if handled {
            continue;
        }
        if language.id == "rust" && c == b'r' {
            if let Some((open_len, close)) = rust_raw_string(src, i) {
                let end = find_seq(src, i + open_len, &close)
                    .map(|p| p + close.len())
                    .unwrap_or(n);
                mask_range(&mut out, i + open_len, end);
                i = end;
                handled = true;
            }
        }
        if handled {
            continue;
        }
        for open in language.raw_strings {
            if starts_with(src, i, open) {
                let start = i + open.len();
                let close = raw_close(open);
                let end = find_seq(src, start, &close).map(|p| p + close.len());
                let end = end.unwrap_or(n);
                mask_range(&mut out, i + open.len(), end);
                i = end;
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        for (delim, escape) in language.strings {
            if starts_with(src, i, delim) {
                let dlen = delim.len();
                let start = i + dlen;
                let mut j = start;
                let mut end = n;
                while j < n {
                    if !escape.is_empty() && out[j] == escape.as_bytes()[0] {
                        j += 2;
                        continue;
                    }
                    if starts_with(src, j, delim) {
                        end = j + dlen;
                        break;
                    }
                    j += 1;
                }
                mask_range(&mut out, start, end.saturating_sub(dlen));
                i = end.min(n);
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        i += 1;
    }

    String::from_utf8(out).expect("masked source must stay valid UTF-8")
}

#[cfg(test)]
mod mask_bytes_tests {
    use super::*;
    use crate::lang::by_extension;

    #[test]
    fn masks_comments_and_strings_without_moving_offsets() {
        let src = "fn f() {\n    // fn fake() {}\n    let s = \"fn fake2() {}\";\n    /* fn fake3() {} */\n}\n";
        let masked = mask_source(src, by_extension("rs").unwrap());
        assert_eq!(masked.len(), src.len());
        assert!(!masked.contains("fake"));
        assert!(masked.contains("fn f()"));
    }

    #[test]
    fn preserves_newlines_and_utf8_length() {
        let src = "// héllo\nfn f() {}\n";
        let masked = mask_source(src, by_extension("rs").unwrap());
        assert_eq!(masked.len(), src.len());
        assert_eq!(masked.lines().count(), src.lines().count());
        assert!(masked.contains("fn f()"));
    }
}

// ---------------------------------------------------------------------------

type RegexCache = Mutex<std::collections::HashMap<String, Option<Regex>>>;

fn regex_cache() -> &'static RegexCache {
    static CACHE: OnceLock<RegexCache> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

fn compile_cached(pattern: &str) -> Option<Regex> {
    let mut cache = regex_cache().lock().ok()?;
    cache
        .entry(pattern.to_string())
        .or_insert_with(|| Regex::new(pattern).ok())
        .clone()
}

/// Position (offset) d'une définition de fonction.
#[derive(Debug, Clone)]
struct FnDef {
    name: String,
    offset: usize,
}

/// Index des débuts de ligne d'un source : évite de compter les lignes en
/// rescannant tout le préfixe pour chaque fonction (O(n²) → O(log n)).
#[derive(Debug, Clone)]
struct LineIndex {
    starts: Vec<usize>,
}

impl LineIndex {
    fn new(s: &str) -> Self {
        let mut starts = Vec::with_capacity(s.len() / 32 + 1);
        starts.push(0);
        // `memchr` vectorise la recherche de `\n` (AVX2 à l'exécution).
        for pos in memchr::memchr_iter(b'\n', s.as_bytes()) {
            starts.push(pos + 1);
        }
        Self { starts }
    }

    /// Nombre de lignes avant `offset` (même valeur que
    /// `s[..offset].lines().count()`).
    fn line_count(&self, s: &str, offset: usize) -> usize {
        let newlines = self.starts.partition_point(|&p| p <= offset) - 1;
        newlines + usize::from(offset > 0 && s.as_bytes()[offset - 1] != b'\n')
    }

    /// Numéro de ligne 1-based de `offset`.
    fn line_number(&self, s: &str, offset: usize) -> usize {
        self.line_count(s, offset) + 1
    }

    /// Offset du début de la ligne contenant `offset`.
    fn line_start(&self, offset: usize) -> usize {
        let i = self.starts.partition_point(|&p| p <= offset) - 1;
        self.starts[i]
    }
}

/// Repère les définitions de fonctions dans un source déjà masqué.
fn find_functions(masked: &str, language: &LangProfile, lines: &LineIndex) -> Vec<FnDef> {
    let mut out: Vec<FnDef> = Vec::new();
    let mut seen: HashSet<(String, usize)> = HashSet::new();

    for pattern in language.fn_patterns {
        let Some(re) = compile_cached(pattern) else {
            continue;
        };
        for caps in re.captures_iter(masked) {
            let Some(name_match) = caps.get(1) else {
                continue;
            };
            let name = name_match.as_str().to_string();
            if lang::RESERVED_NAMES.contains(&name.as_str()) {
                continue;
            }
            // Artefacts laissés par une génération précédente : `<nom>_portable`
            // (repli portable) et `<nom>_0ass_asm` (implémentation assembleur) ne
            // sont pas des candidats à optimiser.
            if name.ends_with("_portable") || name.ends_with("_0ass_asm") {
                continue;
            }
            let line = lines.line_count(masked, name_match.start());
            if seen.insert((name.clone(), line)) {
                out.push(FnDef {
                    name,
                    offset: caps.get(0).unwrap().start(),
                });
            }
        }
    }
    out.sort_by_key(|f| f.offset);
    out.dedup_by(|a, b| a.offset == b.offset);
    out
}

/// Fin de ligne (offset du `\n`, ou longueur) en octets.
fn line_end_bytes(s: &str, from: usize) -> usize {
    s[from..].find('\n').map(|p| from + p).unwrap_or(s.len())
}

/// Détermine la fin du corps d'une fonction selon le style du langage.
///
/// Travail en **octets** : `masked` est déjà masqué, les accolades et les
/// retours à la ligne sont ASCII. Évite `Vec<char>` + `String` par fonction.
fn body_end(masked: &str, def_offset: usize, style: BodyStyle, lines: &LineIndex) -> usize {
    match style {
        BodyStyle::Braces => {
            let bytes = masked.as_bytes();
            let Some(open_rel) = masked[def_offset..].find('{') else {
                return masked.len();
            };
            let mut depth = 0i32;
            let mut i = def_offset + open_rel;
            while i < bytes.len() {
                match bytes[i] {
                    b'{' => depth += 1,
                    b'}' => {
                        depth -= 1;
                        if depth == 0 {
                            return i;
                        }
                    }
                    _ => {}
                }
                i += 1;
            }
            masked.len()
        }
        BodyStyle::Indent => {
            let def_line_start = lines.line_start(def_offset);
            let bytes = masked.as_bytes();
            let def_indent = bytes[def_line_start..def_offset]
                .iter()
                .take_while(|&&b| b == b' ' || b == b'\t')
                .count();
            let mut i = line_end_bytes(masked, def_offset) + 1;
            while i < masked.len() {
                let end = line_end_bytes(masked, i);
                let line = &masked[i..end];
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    let indent = line
                        .as_bytes()
                        .iter()
                        .take_while(|&&b| b == b' ' || b == b'\t')
                        .count();
                    if indent <= def_indent {
                        return i;
                    }
                }
                i = end + 1;
            }
            masked.len()
        }
        BodyStyle::End => {
            let def_line_start = lines.line_start(def_offset);
            let bytes = masked.as_bytes();
            let def_indent = bytes[def_line_start..def_offset]
                .iter()
                .take_while(|&&b| b == b' ' || b == b'\t')
                .count();
            let mut i = line_end_bytes(masked, def_offset) + 1;
            while i < masked.len() {
                let end = line_end_bytes(masked, i);
                let line = masked[i..end].trim();
                if line == "end" || line.starts_with("end ") || line.starts_with("end.") {
                    let indent = masked[i..end]
                        .as_bytes()
                        .iter()
                        .take_while(|&&b| b == b' ' || b == b'\t')
                        .count();
                    if indent <= def_indent {
                        return i;
                    }
                }
                i = end + 1;
            }
            masked.len()
        }
        BodyStyle::Expression => masked.len(),
    }
}

/// Compte les occurrences d'un mot-clé (frontière de mot respectée).
fn count_keyword(haystack: &str, keyword: &str) -> usize {
    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return 0;
    }
    let bytes = haystack.as_bytes();
    let needle = trimmed.as_bytes();
    let mut count = 0usize;
    // `memmem` vectorise la recherche (memchr/two-way) au lieu du scan octet
    // par octet précédent.
    for at in memchr::memmem::find_iter(bytes, needle) {
        let before_ok = at == 0 || !is_word_byte(bytes[at - 1]);
        let after = at + needle.len();
        let after_ok = after >= bytes.len() || !is_word_byte(bytes[after]);
        if before_ok && after_ok {
            count += 1;
        }
    }
    count
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Signaux de performance détectés dans un corps de fonction.
///
/// Les compteurs ne valent que pour ce qui suit le **début de la première
/// boucle** : une allocation faite après la boucle n'est pas une allocation
/// « dans une boucle ».
fn detect_signals(body: &str, language: &LangProfile) -> (Vec<String>, f64, SignalMetrics) {
    let mut signals = Vec::new();
    let mut score = 0.0;
    let mut metrics = SignalMetrics::default();

    let loop_positions: Vec<usize> = language
        .loops
        .iter()
        .flat_map(|k| keyword_positions(body, k).into_iter().map(|(p, _)| p))
        .collect();
    metrics.loops = loop_positions.len();
    let loops = metrics.loops;
    let region_start = loop_positions.iter().copied().min().unwrap_or(usize::MAX);

    let count_in_loop = |needle: &str| -> usize {
        keyword_positions(body, needle)
            .into_iter()
            .filter(|(p, _)| *p > region_start)
            .count()
    };

    if loops > 0 {
        signals.push(format!("boucle x{loops}"));
        score += 1.0;
        if loops > 1 {
            signals.push("boucles multiples (imbrication probable)".into());
            score += 2.0;
        }
    }

    let allocs: usize = language.alloc_calls.iter().map(|k| count_in_loop(k)).sum();
    metrics.allocs = allocs;
    if loops > 0 && allocs > 0 {
        signals.push(format!("allocation dans une boucle (x{allocs}, probable)"));
        score += 2.0;
    }

    let hot: usize = language.hot_calls.iter().map(|k| count_in_loop(k)).sum();
    metrics.hot = hot;
    if loops > 0 && hot > 0 {
        signals.push(format!("appel sensible dans une boucle (x{hot})"));
        score += 3.0;
    }

    let indexed = count_indexing(body, region_start);
    metrics.indexed = indexed;
    if loops > 0 && indexed > 0 {
        signals.push(format!(
            "indexation de collection dans une boucle (x{indexed})"
        ));
        score += 2.0;
    }

    // Accumulation : la boucle empile des elements dans un tampon.
    let accum = ACCUM_CALLS.iter().map(|k| count_in_loop(k)).sum::<usize>();
    let numeric = NUMERIC_ACCUM
        .iter()
        .map(|k| count_in_loop(k))
        .sum::<usize>();
    let build = COLLECTION_BUILD
        .iter()
        .map(|k| count_in_loop(k))
        .sum::<usize>();
    metrics.numeric_accum = numeric;
    metrics.collection_build = build;
    metrics.arith_ops = count_arith(body, region_start);
    if loops > 0 && accum > 0 {
        signals.push(format!("accumulation dans une boucle (x{accum})"));
        score += 2.0;
    }
    if loops > 0 && numeric > 0 {
        signals.push(format!(
            "accumulation numérique dans une boucle (x{numeric})"
        ));
        score += 2.0;
    }
    if loops > 0 && build > 0 {
        signals.push(format!(
            "construction de collection dans une boucle (x{build})"
        ));
        score += 2.0;
    }
    if loops > 0 && metrics.arith_ops >= 2 {
        signals.push(format!(
            "calcul élémentaire dans une boucle (x{})",
            metrics.arith_ops
        ));
        score += 1.0;
    }

    let bitwise = body.matches("<<").count()
        + body.matches(">>").count()
        + body.matches(" & ").count()
        + body.matches(" | ").count()
        + body.matches(" ^ ").count();
    if loops > 0 && bitwise > 0 {
        signals.push(format!("opérations bit à bit dans une boucle (x{bitwise})"));
        score += 1.0;
    }

    let branches: usize = language
        .branches
        .iter()
        .map(|k| count_keyword(body, k))
        .sum();
    let body_lines = body.lines().count().max(1);
    if branches as f64 / body_lines as f64 > 0.12 {
        signals.push(format!("branchements denses (x{branches})"));
        score += 1.0;
    }

    (signals, score, metrics)
}

/// Appels d'accumulation : la boucle empile dans un tampon.
const ACCUM_CALLS: &[&str] = &[
    "push_str",
    ".push(",
    ".append(",
    ".add(",
    "append(",
    "concat(",
    "strcat",
    "memcpy",
    "sprintf",
    "+=",
    "format!",
    "push_back",
    "emplace_back",
    ".insert(",
    ".extend(",
];

/// Accumulations numériques : la seule famille qui ouvre la voie au SIMD.
const NUMERIC_ACCUM: &[&str] = &["+=", "-=", "*=", "/="];

/// Construction d'une collection dans la boucle : candidate au hoisting.
const COLLECTION_BUILD: &[&str] = &[
    ".push(",
    ".append(",
    ".extend(",
    "push_str",
    "push_back",
    "emplace_back",
    ".insert(",
];

/// Seuil minimal de score pour qu'une fonction soit un candidat.
pub const MIN_CANDIDATE_SCORE: f64 = 3.0;

/// Positions (décalage, longueur) d'un mot-clé, hors Boundaries d'identifiant.
fn keyword_positions(body: &str, needle: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let bytes = body.as_bytes();
    let n = needle.len();
    let first_is_ident = is_ident_byte(needle.as_bytes()[0]);
    let last_is_ident = is_ident_byte(needle.as_bytes()[n - 1]);
    let mut start = 0usize;
    while start <= bytes.len() {
        let Some(p) = body[start..].find(needle) else {
            break;
        };
        let at = start + p;
        let before_ok = !first_is_ident || at == 0 || !is_ident_byte(bytes[at - 1]);
        let after = at + n;
        let after_ok = !last_is_ident || after >= bytes.len() || !is_ident_byte(bytes[after]);
        if before_ok && after_ok {
            out.push((at, n));
        }
        start = at + n;
    }
    out
}

/// Un octet peut-il faire partie d'un identifiant ?
fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Compte les opérations arithmétiques binaires (` + `, ` * `, ...) après `from`.
// 0ass : repli portable (corps d'origine, inchangé) — utilisé si le chemin
// assembleur n'est pas pris (autre architecture, build portable).
#[cfg(not(target_arch = "x86_64"))]
fn count_arith(body: &str, from: usize) -> usize {
    let mut count = 0usize;
    let bytes = body.as_bytes();
    for (i, b) in bytes.iter().enumerate() {
        if i <= from {
            continue;
        }
        if !matches!(b, b'+' | b'-' | b'*' | b'/') {
            continue;
        }
        let prev = if i == 0 { None } else { bytes.get(i - 1) };
        let next = bytes.get(i + 1);
        let spaced = prev.is_some_and(|p| p.is_ascii_whitespace())
            && next.is_some_and(|n| n.is_ascii_whitespace());
        let unary = prev.is_some_and(|p| !p.is_ascii_alphanumeric() && *p != b'_');
        if spaced && !unary {
            count += 1;
        }
    }
    count
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn count_arith_0ass_asm(body: &str, from: usize) -> usize {
    core::arch::naked_asm!(
        "	pushq	%r15",
        "	pushq	%r14",
        "	pushq	%r12",
        "	pushq	%rsi",
        "	pushq	%rdi",
        "	pushq	%rbp",
        "	pushq	%rbx",
        "	movq	8(%rcx), %r8",
        "	testq	%r8, %r8",
        "	je	_0ass_count_arith_0ass_asm_BB0_2",
        "	movq	(%rcx), %r9",
        "	leaq	(%r9,%r8), %r10",
        "	leaq	1(%r9), %r11",
        "	xorl	%eax, %eax",
        "	movabsq	$189115999977472, %rsi",
        "	movabsq	$4294981120, %rdi",
        "	xorl	%r14d, %r14d",
        "	jmp	_0ass_count_arith_0ass_asm_BB0_6",
        "_0ass_count_arith_0ass_asm_BB0_2:",
        "	xorl	%eax, %eax",
        "_0ass_count_arith_0ass_asm_BB0_3:",
        "	popq	%rbx",
        "	popq	%rbp",
        "	popq	%rdi",
        "	popq	%rsi",
        "	popq	%r12",
        "	popq	%r14",
        "	popq	%r15",
        "	retq",
        "_0ass_count_arith_0ass_asm_BB0_4:",
        "	incq	%rax",
        "_0ass_count_arith_0ass_asm_BB0_5:",
        "	addq	%rbx, %r9",
        "	incq	%r9",
        "	cmpq	%r10, %r9",
        "	je	_0ass_count_arith_0ass_asm_BB0_3",
        "_0ass_count_arith_0ass_asm_BB0_6:",
        "	movq	%r14, %rcx",
        "	xorl	%ebx, %ebx",
        "	jmp	_0ass_count_arith_0ass_asm_BB0_8",
        "	.p2align	4",
        "_0ass_count_arith_0ass_asm_BB0_7:",
        "	leaq	(%r9,%rbx), %r14",
        "	incq	%r14",
        "	incq	%rbx",
        "	cmpq	%r10, %r14",
        "	je	_0ass_count_arith_0ass_asm_BB0_3",
        "_0ass_count_arith_0ass_asm_BB0_8:",
        "	leaq	(%rcx,%rbx), %r14",
        "	cmpq	%rdx, %r14",
        "	jbe	_0ass_count_arith_0ass_asm_BB0_7",
        "	movzbl	(%r9,%rbx), %r14d",
        "	cmpq	$47, %r14",
        "	ja	_0ass_count_arith_0ass_asm_BB0_7",
        "	btq	%r14, %rsi",
        "	jae	_0ass_count_arith_0ass_asm_BB0_7",
        "	leaq	(%rcx,%rbx), %r15",
        "	decq	%r15",
        "	leaq	(%rcx,%rbx), %r14",
        "	incq	%r14",
        "	cmpq	%r8, %r15",
        "	jae	_0ass_count_arith_0ass_asm_BB0_5",
        "	addq	%r11, %rcx",
        "	movzbl	-2(%rbx,%rcx), %r15d",
        "	xorl	%r12d, %r12d",
        "	cmpq	$32, %r15",
        "	ja	_0ass_count_arith_0ass_asm_BB0_19",
        "	btq	%r15, %rdi",
        "	jae	_0ass_count_arith_0ass_asm_BB0_19",
        "	cmpq	%r8, %r14",
        "	jae	_0ass_count_arith_0ass_asm_BB0_18",
        "	movzbl	(%rcx,%rbx), %ecx",
        "	cmpb	$32, %cl",
        "	ja	_0ass_count_arith_0ass_asm_BB0_18",
        "	movq	%rdi, %r12",
        "	shrq	%cl, %r12",
        "	jmp	_0ass_count_arith_0ass_asm_BB0_19",
        "	.p2align	4",
        "_0ass_count_arith_0ass_asm_BB0_18:",
        "	xorl	%r12d, %r12d",
        "_0ass_count_arith_0ass_asm_BB0_19:",
        "	leal	-48(%r15), %ecx",
        "	xorl	%ebp, %ebp",
        "	cmpb	$10, %cl",
        "	setb	%bpl",
        "	xorl	%ecx, %ecx",
        "	cmpb	$91, %r15b",
        "	setb	%cl",
        "	cmpb	$65, %r15b",
        "	cmovael	%ecx, %ebp",
        "	xorl	%ecx, %ecx",
        "	cmpb	$123, %r15b",
        "	setb	%cl",
        "	cmpb	$97, %r15b",
        "	cmovbl	%ebp, %ecx",
        "	cmpb	$1, %cl",
        "	jne	_0ass_count_arith_0ass_asm_BB0_21",
        "	testb	$1, %r12b",
        "	jne	_0ass_count_arith_0ass_asm_BB0_4",
        "	jmp	_0ass_count_arith_0ass_asm_BB0_5",
        "_0ass_count_arith_0ass_asm_BB0_21:",
        "	cmpb	$95, %r15b",
        "	sete	%cl",
        "	testb	%cl, %r12b",
        "	je	_0ass_count_arith_0ass_asm_BB0_5",
        "	jmp	_0ass_count_arith_0ass_asm_BB0_4",
        options(att_syntax),
    );
}

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
fn count_arith(body: &str, from: usize) -> usize {
    count_arith_0ass_asm(body, from)
}

/// Compte les indexations de collection (`a[i]`) dans un corps, après `from`.
fn count_indexing(body: &str, from: usize) -> usize {
    let bytes = body.as_bytes();
    let mut count = 0usize;
    let mut search = from.saturating_add(1).min(bytes.len());
    while search < bytes.len() {
        // `memchr` saute directement au prochain `[` (AVX2 à l'exécution).
        let Some(rel) = memchr::memchr(b'[', &bytes[search..]) else {
            break;
        };
        let i = search + rel;
        let mut j = i + 1;
        let mut depth = 1i32;
        while j < bytes.len() && depth > 0 {
            match bytes[j] {
                b'[' => depth += 1,
                b']' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if depth == 0 && j - i > 2 {
            let inner = &body[i + 1..j - 1];
            if inner
                .bytes()
                .any(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
            {
                count += 1;
            }
        }
        search = i + 1;
    }
    count
}

/// Analyse un fichier et retourne ses candidats.
pub fn scan_file(path: &Path, rel_path: &str, language: &LangProfile) -> Vec<ScanHit> {
    let Ok(meta) = std::fs::metadata(path) else {
        return Vec::new();
    };
    if meta.len() > MAX_FILE_BYTES {
        return Vec::new();
    }
    let Ok(src) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    scan_source(&src, rel_path, language)
}

/// Analyse un contenu source et retourne ses candidats.
pub fn scan_source(src: &str, rel_path: &str, language: &LangProfile) -> Vec<ScanHit> {
    let masked = mask_source(src, language);
    let lines = LineIndex::new(&masked);
    let mut hits = Vec::new();

    for def in find_functions(&masked, language, &lines) {
        let end = body_end(&masked, def.offset, language.body, &lines);
        let body = &masked[def.offset..end.min(masked.len())];
        let (signals, score, metrics) = detect_signals(body, language);
        if score < MIN_CANDIDATE_SCORE {
            continue;
        }
        let start_line = lines.line_number(&masked, def.offset);
        let end_line = lines.line_number(&masked, end.min(masked.len()));
        let confidence = match signals.len() {
            0..=1 => Confidence::Low,
            2 => Confidence::Medium,
            _ => Confidence::High,
        };
        hits.push(ScanHit {
            rel_path: rel_path.to_string(),
            lang: language.id.to_string(),
            fn_name: def.name.clone(),
            start_line,
            end_line: end_line.max(start_line),
            lines: end_line.saturating_sub(start_line) + 1,
            score,
            confidence,
            signals,
            metrics,
        });
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
    });
    hits
}

/// Parcours un projet et retourne les candidats, triés par score décroissant.
pub fn scan_project(root: &Path, options: &ScanOptions) -> Vec<ScanHit> {
    let excludes: HashSet<&str> = options.excludes.iter().map(|s| s.as_str()).collect();
    let mut hits = Vec::new();
    // Répertoires déjà parcourus (canoniques) : évite les boucles de liens
    // symboliques et les doublons entre racines.
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

    for scan_root in &options.roots {
        let target = if scan_root.is_absolute() {
            scan_root.clone()
        } else {
            root.join(scan_root)
        };
        if target.is_file() {
            collect_file(&target, root, &mut hits);
            continue;
        }
        let mut stack = vec![target.clone()];
        seen_dirs.insert(target.canonicalize().unwrap_or_else(|_| target.clone()));
        while let Some(dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if path.is_dir() {
                    if !excludes.contains(name.as_str()) {
                        let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
                        if seen_dirs.insert(canonical) {
                            stack.push(path);
                        }
                    }
                } else {
                    collect_file(&path, root, &mut hits);
                }
            }
        }
    }

    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.rel_path.cmp(&b.rel_path))
            .then_with(|| a.start_line.cmp(&b.start_line))
    });
    hits.truncate(options.max_hits);
    hits
}

fn collect_file(path: &Path, root: &Path, hits: &mut Vec<ScanHit>) {
    let Some(ext) = path.extension().map(|e| e.to_string_lossy().to_string()) else {
        return;
    };
    let Some(language) = lang::by_extension(&ext) else {
        return;
    };
    let rel = path
        .strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/");
    hits.extend(scan_file(path, &rel, language));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::by_extension;

    fn hits(src: &str, ext: &str) -> Vec<ScanHit> {
        let lang = by_extension(ext).unwrap();
        scan_source(src, "test.rs", lang)
    }

    #[test]
    fn rust_loop_with_allocation_is_flagged() {
        let src = r#"
fn parse(lines: &[String]) -> usize {
    let mut total = 0;
    for line in lines {
        let mut parts = Vec::new();
        for p in line.split(',') {
            parts.push(p.to_string());
        }
        total += parts.len();
    }
    total
}
"#;
        let found = hits(src, "rs");
        assert!(!found.is_empty(), "aucun candidat");
        assert_eq!(found[0].fn_name, "parse");
        assert!(found[0].signals.iter().any(|s| s.contains("allocation")));
    }

    #[test]
    fn comments_and_strings_do_not_create_candidates() {
        let src = r#"
// fn fake() { for (;;) { let x = Vec::new(); } }
fn real() -> u32 {
    let s = "fn also_fake() { Vec::new(); }";
    let v: Vec<u32> = Vec::new();
    for i in 0..10 {
        let w = Vec::new();
        v.push(i);
        w.push(i);
    }
    v.len() as u32
}
"#;
        let found = hits(src, "rs");
        assert_eq!(found.len(), 1, "candidats inattendus : {found:?}");
        assert_eq!(found[0].fn_name, "real");
    }

    #[test]
    fn python_indentation_body() {
        let src = "def work(items):\n    out = []\n    for it in items:\n        out.append(it.strip())\n    return out\n";
        let found = hits(src, "py");
        assert!(!found.is_empty());
        assert_eq!(found[0].fn_name, "work");
        assert!(found[0].end_line >= 5);
    }

    #[test]
    fn c_function_detected() {
        let src = "int sum(const int *a, int n) {\n  int t = 0;\n  for (int i = 0; i < n; i++) { t += a[i]; }\n  return t;\n}\n";
        let found = hits(src, "c");
        assert!(!found.is_empty());
        assert_eq!(found[0].fn_name, "sum");
    }

    #[test]
    fn go_function_detected() {
        let src = "func Work(items []string) int {\n\ttotal := 0\n\tfor _, it := range items {\n\t\ttotal += len(it)\n\t}\n\treturn total\n}\n";
        let found = hits(src, "go");
        assert!(!found.is_empty());
        assert_eq!(found[0].fn_name, "Work");
    }

    #[test]
    fn masking_preserves_offsets_and_newlines() {
        let src = "a /* x\ny */ b\n";
        let masked = mask_source(src, by_extension("c").unwrap());
        assert_eq!(masked.lines().count(), src.lines().count());
        assert_eq!(masked.len(), src.len());
    }

    #[test]
    fn reserved_keywords_are_not_functions() {
        let src = "void f(void) {\n  if (x) { for (;;) {} }\n  while (y) { }\n}\n";
        let found = hits(src, "c");
        assert!(found.iter().all(|h| h.fn_name == "f"), "{found:?}");
    }
}

// Régression ABI : l'asm de `mask_source` doit produire exactement le même
// masquage que le repli portable. Les cibles `*_0ass_asm` sont appelées en
// `extern "C"` ; un shim en ABI Rust transmettait mal les slices (from/to
// inversés, slice vide) et le scan ne masquait plus les commentaires.

#[cfg(test)]
mod line_index_tests {
    use super::*;

    #[test]
    fn line_index_matches_str_lines() {
        let samples = [
            "", "a", "a\n", "a\nb", "a\nb\n", "a\n\nb", "a\r\nb", "a\nb\nc",
        ];
        for src in samples {
            let idx = LineIndex::new(src);
            for offset in (0..=src.len()).filter(|&o| src.is_char_boundary(o)) {
                assert_eq!(
                    idx.line_count(src, offset),
                    src[..offset].lines().count(),
                    "line_count: src={src:?} off={offset}"
                );
                assert_eq!(
                    idx.line_number(src, offset),
                    src[..offset].lines().count() + 1,
                    "line_number: src={src:?} off={offset}"
                );
            }
        }
    }

    #[test]
    fn line_start_is_the_current_line() {
        let src = "a\nbb\nccc";
        let idx = LineIndex::new(src);
        assert_eq!(idx.line_start(0), 0);
        assert_eq!(idx.line_start(2), 2);
        assert_eq!(idx.line_start(3), 2);
        assert_eq!(idx.line_start(5), 5);
        assert_eq!(idx.line_start(src.len()), 5);
    }
}

#[cfg(test)]
mod body_end_byte_tests {
    use super::*;
    use crate::lang::BodyStyle;

    #[test]
    fn byte_body_end_matches_expected() {
        let src = "fn f() {\n    let x = 1;\n}\n";
        let idx = LineIndex::new(src);
        assert_eq!(
            body_end(src, 0, BodyStyle::Braces, &idx),
            src.rfind('}').unwrap()
        );

        let py = "fn f():\n    x = 1\n    y = 2\nz = 3\n";
        let idx = LineIndex::new(py);
        assert_eq!(
            body_end(py, 0, BodyStyle::Indent, &idx),
            py.find("z = 3").unwrap()
        );

        let rb = "function f()\n  x = 1\nend\n";
        let idx = LineIndex::new(rb);
        assert_eq!(
            body_end(rb, 0, BodyStyle::End, &idx),
            rb.find("end").unwrap()
        );

        let expr = "a + b";
        let idx = LineIndex::new(expr);
        assert_eq!(body_end(expr, 0, BodyStyle::Expression, &idx), expr.len());
    }
}
