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

fn starts_with(chars: &[char], at: usize, needle: &str) -> bool {
    // Pas d'allocation : `needle` est parcouru directement. Cette fonction est
    // appelée pour chaque position et chaque délimiteur : le `Vec<char>` par
    // appel dominait le coût de `mask_source`.
    let mut i = at;
    for c in needle.chars() {
        if chars.get(i) != Some(&c) {
            return false;
        }
        i += 1;
    }
    true
}

fn find_seq(chars: &[char], from: usize, needle: &str) -> Option<usize> {
    let n = needle.chars().count();
    if n == 0 || from >= chars.len() {
        return None;
    }
    let last = chars.len().saturating_sub(n);
    if from > last {
        return None;
    }
    (from..=last).find(|&i| starts_with(chars, i, needle))
}

fn line_end(chars: &[char], from: usize) -> usize {
    (from..chars.len())
        .find(|&i| chars[i] == '\n')
        .unwrap_or(chars.len())
}

/// Délimiteur de fin d'une chaîne brute : `"` + les `#` d'ouverture.
fn raw_close(open: &str) -> String {
    let last = open.chars().last().unwrap_or('"');
    let hashes = open.chars().rev().skip(1).take_while(|c| *c == '#').count();
    format!("{last}{}", "#".repeat(hashes))
}

/// Fin d'un littéral de caractère : `'x'` (3 caractères) ou `'\n'` (4).
fn char_literal_end(chars: &[char], at: usize) -> Option<usize> {
    if at + 2 >= chars.len() || chars[at + 1] == '\'' {
        return None;
    }
    if chars[at + 1] == '\\' {
        // Séquence d'échappement : au plus 4 caractères au total.
        if at + 3 < chars.len() && chars[at + 3] == '\'' {
            return Some(at + 4);
        }
        return None;
    }
    if chars[at + 2] == '\'' {
        return Some(at + 3);
    }
    None
}

/// Longueur d'ouverture et délimiteur de fermeture d'une chaîne brute Rust.
fn rust_raw_string(chars: &[char], at: usize) -> Option<(usize, String)> {
    let mut i = at + 1;
    let mut hashes = 0usize;
    while i < chars.len() && chars[i] == '#' {
        hashes += 1;
        i += 1;
    }
    if i >= chars.len() || chars[i] != '"' {
        return None;
    }
    let close = format!("\"{}", "#".repeat(hashes));
    Some((i - at + 1, close))
}

// 0ass : repli portable (corps d'origine, inchangé) — utilisé si le chemin
// assembleur n'est pas pris (autre architecture, build portable).
#[cfg(not(target_arch = "x86_64"))]
fn mask_range(out: &mut [char], from: usize, to: usize) {
    let end = to.min(out.len());
    if from >= end {
        return;
    }
    for c in out[from..end].iter_mut() {
        if *c != '\n' {
            *c = ' ';
        }
    }
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn mask_range_0ass_asm(out: &mut [char], from: usize, to: usize) {
    core::arch::naked_asm!(
        "	pushq	%rsi",
        "	movq	8(%rcx), %rax",
        "	cmpq	%rax, %r8",
        "	cmovbq	%r8, %rax",
        "	cmpq	%rdx, %rax",
        "	jbe	_0ass_mask_range_0ass_asm_BB0_26",
        "	movq	(%rcx), %rcx",
        "	leaq	(%rcx,%rdx,4), %r8",
        "	notq	%rdx",
        "	addq	%rax, %rdx",
        "	movabsq	$4611686018427387903, %r9",
        "	andq	%rdx, %r9",
        "	cmpq	$7, %r9",
        "	jae	_0ass_mask_range_0ass_asm_BB0_3",
        "	movq	%r8, %rdx",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_22",
        "_0ass_mask_range_0ass_asm_BB0_3:",
        "	incq	%r9",
        "	movq	%r9, %r10",
        "	andq	$-8, %r10",
        "	leaq	(%r8,%r10,4), %rdx",
        "	xorl	%r11d, %r11d",
        "	movdqa	_0ass_mask_range_0ass_asm_CPI0_0(%rip), %xmm0",
        "	pcmpeqd	%xmm1, %xmm1",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_4",
        "	.p2align	4",
        "_0ass_mask_range_0ass_asm_BB0_20:",
        "	addq	$8, %r11",
        "	cmpq	%r11, %r10",
        "	je	_0ass_mask_range_0ass_asm_BB0_21",
        "_0ass_mask_range_0ass_asm_BB0_4:",
        "	movdqu	(%r8,%r11,4), %xmm2",
        "	pcmpeqd	%xmm0, %xmm2",
        "	movd	%xmm2, %esi",
        "	notl	%esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_5",
        "	pxor	%xmm1, %xmm2",
        "	pextrw	$2, %xmm2, %esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_7",
        "_0ass_mask_range_0ass_asm_BB0_8:",
        "	pextrw	$4, %xmm2, %esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_9",
        "_0ass_mask_range_0ass_asm_BB0_10:",
        "	pextrw	$6, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_12",
        "_0ass_mask_range_0ass_asm_BB0_11:",
        "	movl	$32, 12(%r8,%r11,4)",
        "_0ass_mask_range_0ass_asm_BB0_12:",
        "	movdqu	16(%r8,%r11,4), %xmm2",
        "	pcmpeqd	%xmm0, %xmm2",
        "	movd	%xmm2, %esi",
        "	notl	%esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_13",
        "	pxor	%xmm1, %xmm2",
        "	pextrw	$2, %xmm2, %esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_15",
        "_0ass_mask_range_0ass_asm_BB0_16:",
        "	pextrw	$4, %xmm2, %esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_17",
        "_0ass_mask_range_0ass_asm_BB0_18:",
        "	pextrw	$6, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_20",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_19",
        "	.p2align	4",
        "_0ass_mask_range_0ass_asm_BB0_5:",
        "	movl	$32, (%r8,%r11,4)",
        "	pxor	%xmm1, %xmm2",
        "	pextrw	$2, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_8",
        "_0ass_mask_range_0ass_asm_BB0_7:",
        "	movl	$32, 4(%r8,%r11,4)",
        "	pextrw	$4, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_10",
        "_0ass_mask_range_0ass_asm_BB0_9:",
        "	movl	$32, 8(%r8,%r11,4)",
        "	pextrw	$6, %xmm2, %esi",
        "	testb	$1, %sil",
        "	jne	_0ass_mask_range_0ass_asm_BB0_11",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_12",
        "	.p2align	4",
        "_0ass_mask_range_0ass_asm_BB0_13:",
        "	movl	$32, 16(%r8,%r11,4)",
        "	pxor	%xmm1, %xmm2",
        "	pextrw	$2, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_16",
        "_0ass_mask_range_0ass_asm_BB0_15:",
        "	movl	$32, 20(%r8,%r11,4)",
        "	pextrw	$4, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_18",
        "_0ass_mask_range_0ass_asm_BB0_17:",
        "	movl	$32, 24(%r8,%r11,4)",
        "	pextrw	$6, %xmm2, %esi",
        "	testb	$1, %sil",
        "	je	_0ass_mask_range_0ass_asm_BB0_20",
        "_0ass_mask_range_0ass_asm_BB0_19:",
        "	movl	$32, 28(%r8,%r11,4)",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_20",
        "_0ass_mask_range_0ass_asm_BB0_21:",
        "	cmpq	%r10, %r9",
        "	jne	_0ass_mask_range_0ass_asm_BB0_22",
        "_0ass_mask_range_0ass_asm_BB0_26:",
        "	popq	%rsi",
        "	retq",
        "_0ass_mask_range_0ass_asm_BB0_22:",
        "	leaq	(%rcx,%rax,4), %rax",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_23",
        "	.p2align	4",
        "_0ass_mask_range_0ass_asm_BB0_25:",
        "	addq	$4, %rdx",
        "	cmpq	%rax, %rdx",
        "	je	_0ass_mask_range_0ass_asm_BB0_26",
        "_0ass_mask_range_0ass_asm_BB0_23:",
        "	cmpl	$10, (%rdx)",
        "	je	_0ass_mask_range_0ass_asm_BB0_25",
        "	movl	$32, (%rdx)",
        "	jmp	_0ass_mask_range_0ass_asm_BB0_25",
        options(att_syntax),
    );
}

// 0ass : données référencées (pool de constantes).
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".section	.rdata,\"dr\"\n	.p2align	4\n_0ass_mask_range_0ass_asm_CPI0_0:\n	.long	10\n	.long	10\n	.long	10\n	.long	10\n.text\n"
);

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
fn mask_range(out: &mut [char], from: usize, to: usize) {
    mask_range_0ass_asm(out, from, to)
}

/// Remplace commentaires et contenus de chaînes par des espaces (les délimiteurs
/// sont conservés, les offsets restent valides).
// 0ass : repli portable (corps d'origine) pour les autres architectures.
#[cfg(not(target_arch = "x86_64"))]
pub fn mask_source(src: &str, language: &LangProfile) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = chars.clone();
    let n = chars.len();
    let mut i = 0usize;

    while i < n {
        let c = chars[i];
        if let Some((open, close)) = language.block_comment {
            if starts_with(&chars, i, open) {
                let start = i + open.chars().count();
                let end = find_seq(&chars, start, close).unwrap_or(n);
                mask_range(&mut out, i, end);
                i = end;
                continue;
            }
        }
        let mut handled = false;
        for lc in language.line_comments {
            if starts_with(&chars, i, lc) {
                let end = line_end(&chars, i);
                mask_range(&mut out, i, end);
                i = end;
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        // Littéral de caractère : `'x'` ou `'\n'`. En Rust, un `'` qui n'est
        // pas suivi d'un caractère refermé est une durée de vie : on l'ignore.
        if language.char_literals && c == '\'' {
            if let Some(end) = char_literal_end(&chars, i) {
                mask_range(&mut out, i, end);
                i = end;
                handled = true;
            }
        }
        if handled {
            continue;
        }
        // Chaîne brute Rust : r"…", r#"…"#, r##"…"## (nombre de `#` libre).
        if language.id == "rust" && c == 'r' {
            if let Some((open_len, close)) = rust_raw_string(&chars, i) {
                let end = find_seq(&chars, i + open_len, &close)
                    .map(|p| p + close.chars().count())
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
            if starts_with(&chars, i, open) {
                let start = i + open.chars().count();
                let close = raw_close(open);
                let end = find_seq(&chars, start, &close).map(|p| p + close.chars().count());
                let end = end.unwrap_or(n);
                mask_range(&mut out, i + open.chars().count(), end);
                i = end;
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        for (delim, escape) in language.strings {
            if starts_with(&chars, i, delim) {
                let dlen = delim.chars().count();
                let start = i + dlen;
                let mut j = start;
                let mut end = n;
                while j < n {
                    if !escape.is_empty() && chars[j] == escape.chars().next().unwrap_or('\\') {
                        j += 2;
                        continue;
                    }
                    if starts_with(&chars, j, delim) {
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

    out.into_iter().collect()
}

// 0ass : repli conservé, compilé ici mais jamais exécuté — il garde en vie
// les symboles appelés par l'assembleur (dépendances, monomorphisations).
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn mask_source_portable(src: &str, language: &LangProfile) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = chars.clone();
    let n = chars.len();
    let mut i = 0usize;

    while i < n {
        let c = chars[i];
        if let Some((open, close)) = language.block_comment {
            if starts_with(&chars, i, open) {
                let start = i + open.chars().count();
                let end = find_seq(&chars, start, close).unwrap_or(n);
                mask_range(&mut out, i, end);
                i = end;
                continue;
            }
        }
        let mut handled = false;
        for lc in language.line_comments {
            if starts_with(&chars, i, lc) {
                let end = line_end(&chars, i);
                mask_range(&mut out, i, end);
                i = end;
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        // Littéral de caractère : `'x'` ou `'\n'`. En Rust, un `'` qui n'est
        // pas suivi d'un caractère refermé est une durée de vie : on l'ignore.
        if language.char_literals && c == '\'' {
            if let Some(end) = char_literal_end(&chars, i) {
                mask_range(&mut out, i, end);
                i = end;
                handled = true;
            }
        }
        if handled {
            continue;
        }
        // Chaîne brute Rust : r"…", r#"…"#, r##"…"## (nombre de `#` libre).
        if language.id == "rust" && c == 'r' {
            if let Some((open_len, close)) = rust_raw_string(&chars, i) {
                let end = find_seq(&chars, i + open_len, &close)
                    .map(|p| p + close.chars().count())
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
            if starts_with(&chars, i, open) {
                let start = i + open.chars().count();
                let close = raw_close(open);
                let end = find_seq(&chars, start, &close).map(|p| p + close.chars().count());
                let end = end.unwrap_or(n);
                mask_range(&mut out, i + open.chars().count(), end);
                i = end;
                handled = true;
                break;
            }
        }
        if handled {
            continue;
        }
        for (delim, escape) in language.strings {
            if starts_with(&chars, i, delim) {
                let dlen = delim.chars().count();
                let start = i + dlen;
                let mut j = start;
                let mut end = n;
                while j < n {
                    if !escape.is_empty() && chars[j] == escape.chars().next().unwrap_or('\\') {
                        j += 2;
                        continue;
                    }
                    if starts_with(&chars, j, delim) {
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

    out.into_iter().collect()
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn mask_source_0ass_asm(src: &str, language: &LangProfile) -> String {
    core::arch::naked_asm!(
        "_0ass_mask_source_0ass_asm_func_begin146:",
        "	pushq	%r15",
        "	pushq	%r14",
        "	pushq	%r13",
        "	pushq	%r12",
        "	pushq	%rsi",
        "	pushq	%rdi",
        "	pushq	%rbp",
        "	pushq	%rbx",
        "	subq	$264, %rsp",
        "	movq	%r8, %rdi",
        "	movq	%rcx, %rbx",
        "	movq	(%rdx), %rax",
        "	movq	8(%rdx), %r8",
        "	addq	%rax, %r8",
        "_0ass_mask_source_0ass_asm_tmp3430:",
        "	leaq	240(%rsp), %rcx",
        "	movq	%rax, %rdx",
        "	callq	mask_source_0ass_asm_shim_from_iter_chars",
        "_0ass_mask_source_0ass_asm_tmp3431:",
        "	movq	248(%rsp), %rsi",
        "	movq	256(%rsp), %r15",
        "	testq	%r15, %r15",
        "	je	_0ass_mask_source_0ass_asm_BB348_2",
        "	movq	%rbx, 144(%rsp)",
        "	leaq	(,%r15,4), %rbx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc35___rust_no_alloc_shim_is_unstable_v2",
        "	movl	$4, %edx",
        "	movq	%rbx, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc12___rust_alloc",
        "	testq	%rax, %rax",
        "	je	_0ass_mask_source_0ass_asm_BB348_8",
        "	movq	%rax, %r14",
        "	movq	%rax, %rcx",
        "	movq	%rsi, %rdx",
        "	movq	%rbx, 96(%rsp)",
        "	movq	%rbx, %r8",
        "	callq	memcpy",
        "	movq	(%rdi), %rax",
        "	movq	%rax, 112(%rsp)",
        "	movq	8(%rdi), %rax",
        "	movq	%rax, 120(%rsp)",
        "	movq	16(%rdi), %rax",
        "	movq	%rax, 176(%rsp)",
        "	movq	24(%rdi), %rax",
        "	movq	%rax, 168(%rsp)",
        "	movq	80(%rdi), %rax",
        "	movq	88(%rdi), %rcx",
        "	movq	%rcx, 208(%rsp)",
        "	shlq	$4, %rcx",
        "	movq	%rax, 192(%rsp)",
        "	addq	%rax, %rcx",
        "	movq	%rcx, 232(%rsp)",
        "	movzbl	209(%rdi), %eax",
        "	movb	%al, 47(%rsp)",
        "	movq	40(%rdi), %rax",
        "	movq	%rax, 200(%rsp)",
        "	movq	32(%rdi), %rax",
        "	movq	%rax, 152(%rsp)",
        "	movq	112(%rdi), %r13",
        "	movq	120(%rdi), %rax",
        "	movq	%rax, 184(%rsp)",
        "	shlq	$4, %rax",
        "	movq	%rax, 224(%rsp)",
        "	movq	96(%rdi), %rax",
        "	movq	%rax, 104(%rsp)",
        "	movq	104(%rdi), %rax",
        "	movq	%rax, 160(%rsp)",
        "	shlq	$5, %rax",
        "	movq	%rax, 216(%rsp)",
        "	xorl	%ebp, %ebp",
        "	movq	%r14, 48(%rsp)",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_18",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_113:",
        "	incq	%rbp",
        "	movq	%rbp, %rdi",
        "_0ass_mask_source_0ass_asm_BB348_114:",
        "	movq	%rdi, %rbp",
        "	cmpq	%r15, %rdi",
        "	jae	_0ass_mask_source_0ass_asm_BB348_115",
        "_0ass_mask_source_0ass_asm_BB348_18:",
        "	movl	(%rsi,%rbp,4), %eax",
        "	movl	%eax, 56(%rsp)",
        "	cmpq	$0, 112(%rsp)",
        "	je	_0ass_mask_source_0ass_asm_BB348_21",
        "_0ass_mask_source_0ass_asm_tmp3433:",
        "	movq	120(%rsp), %rax",
        "	movq	%rax, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rbp, %r8",
        "	movq	112(%rsp), %r9",
        "	callq	mask_source_0ass_asm_shim_starts_with",
        "_0ass_mask_source_0ass_asm_tmp3434:",
        "	testb	%al, %al",
        "	je	_0ass_mask_source_0ass_asm_BB348_21",
        "	movq	120(%rsp), %rdx",
        "	cmpq	$32, %rdx",
        "	jae	_0ass_mask_source_0ass_asm_BB348_28",
        "_0ass_mask_source_0ass_asm_tmp3437:",
        "	movq	112(%rsp), %rcx",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count23char_count_general_case",
        "_0ass_mask_source_0ass_asm_tmp3438:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_30",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_21:",
        "	cmpq	$0, 208(%rsp)",
        "	je	_0ass_mask_source_0ass_asm_BB348_36",
        "	leaq	(%rsi,%rbp,4), %rdi",
        "	movq	192(%rsp), %rbx",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_23",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_34:",
        "	testl	%r12d, %r12d",
        "	je	_0ass_mask_source_0ass_asm_BB348_54",
        "_0ass_mask_source_0ass_asm_BB348_35:",
        "	addq	$16, %rbx",
        "	cmpq	232(%rsp), %rbx",
        "	je	_0ass_mask_source_0ass_asm_BB348_36",
        "_0ass_mask_source_0ass_asm_BB348_23:",
        "	movq	(%rbx), %rdx",
        "	movq	8(%rbx), %r8",
        "	addq	%rdx, %r8",
        "_0ass_mask_source_0ass_asm_tmp3441:",
        "	leaq	64(%rsp), %rcx",
        "	callq	mask_source_0ass_asm_shim_from_iter_chars",
        "_0ass_mask_source_0ass_asm_tmp3442:",
        "	movq	80(%rsp), %r8",
        "	leaq	(%r8,%rbp), %rax",
        "	cmpq	%r15, %rax",
        "	jbe	_0ass_mask_source_0ass_asm_BB348_32",
        "	movq	64(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_mask_source_0ass_asm_BB348_35",
        "	movq	72(%rsp), %rcx",
        "	shlq	$2, %rdx",
        "	movl	$4, %r8d",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_35",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_32:",
        "	movq	72(%rsp), %r14",
        "	shlq	$2, %r8",
        "	movq	%rdi, %rcx",
        "	movq	%r14, %rdx",
        "	callq	memcmp",
        "	movl	%eax, %r12d",
        "	movq	64(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_mask_source_0ass_asm_BB348_34",
        "	shlq	$2, %rdx",
        "	movl	$4, %r8d",
        "	movq	%r14, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_34",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_36:",
        "	cmpl	$39, 56(%rsp)",
        "	jne	_0ass_mask_source_0ass_asm_BB348_43",
        "	cmpb	$0, 47(%rsp)",
        "	je	_0ass_mask_source_0ass_asm_BB348_43",
        "	leaq	2(%rbp), %rax",
        "	cmpq	%r15, %rax",
        "	jae	_0ass_mask_source_0ass_asm_BB348_43",
        "	movl	4(%rsi,%rbp,4), %ecx",
        "	cmpl	$39, %ecx",
        "	je	_0ass_mask_source_0ass_asm_BB348_43",
        "	movl	$3, %edi",
        "	cmpl	$92, %ecx",
        "	jne	_0ass_mask_source_0ass_asm_BB348_42",
        "	leaq	3(%rbp), %rax",
        "	movl	$4, %edi",
        "	cmpq	%r15, %rax",
        "	jae	_0ass_mask_source_0ass_asm_BB348_43",
        "_0ass_mask_source_0ass_asm_BB348_42:",
        "	cmpl	$39, (%rsi,%rax,4)",
        "	jne	_0ass_mask_source_0ass_asm_BB348_43",
        "	addq	%rbp, %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_57",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_43:",
        "	cmpq	$4, 200(%rsp)",
        "	jne	_0ass_mask_source_0ass_asm_BB348_67",
        "	xorl	%eax, %eax",
        "	movq	152(%rsp), %rcx",
        "	cmpl	$1953723762, (%rcx)",
        "	setne	%cl",
        "	cmpl	$114, 56(%rsp)",
        "	jne	_0ass_mask_source_0ass_asm_BB348_67",
        "	movb	%cl, %al",
        "	testl	%eax, %eax",
        "	jne	_0ass_mask_source_0ass_asm_BB348_67",
        "_0ass_mask_source_0ass_asm_tmp3444:",
        "	leaq	64(%rsp), %rcx",
        "	movq	%rsi, %rdx",
        "	movq	%r15, %r8",
        "	movq	%rbp, %r9",
        "	callq	mask_source_0ass_asm_shim_rust_raw_string",
        "_0ass_mask_source_0ass_asm_tmp3445:",
        "	movq	72(%rsp), %rbx",
        "	cmpq	$-1, %rbx",
        "	je	_0ass_mask_source_0ass_asm_BB348_67",
        "	movq	80(%rsp), %r9",
        "	movq	88(%rsp), %r14",
        "	addq	64(%rsp), %rbp",
        "_0ass_mask_source_0ass_asm_tmp3446:",
        "	movq	%r14, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rbp, %r8",
        "	movq	%r9, 56(%rsp)",
        "	callq	mask_source_0ass_asm_shim_find_seq",
        "_0ass_mask_source_0ass_asm_tmp3447:",
        "	movq	%r15, %rdi",
        "	cmpq	$1, %rax",
        "	jne	_0ass_mask_source_0ass_asm_BB348_65",
        "	movq	%rdx, %r12",
        "	cmpq	$32, %r14",
        "	jae	_0ass_mask_source_0ass_asm_BB348_51",
        "_0ass_mask_source_0ass_asm_tmp3450:",
        "	movq	56(%rsp), %rcx",
        "	movq	%r14, %rdx",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count23char_count_general_case",
        "_0ass_mask_source_0ass_asm_tmp3451:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_64",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_67:",
        "	cmpq	$0, 184(%rsp)",
        "	je	_0ass_mask_source_0ass_asm_BB348_72",
        "	xorl	%r14d, %r14d",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_69:",
        "	movq	(%r13,%r14), %r9",
        "	movq	8(%r13,%r14), %rax",
        "_0ass_mask_source_0ass_asm_tmp3453:",
        "	movq	%rax, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rbp, %r8",
        "	callq	mask_source_0ass_asm_shim_starts_with",
        "_0ass_mask_source_0ass_asm_tmp3454:",
        "	testb	%al, %al",
        "	jne	_0ass_mask_source_0ass_asm_BB348_74",
        "	addq	$16, %r14",
        "	cmpq	%r14, 224(%rsp)",
        "	jne	_0ass_mask_source_0ass_asm_BB348_69",
        "_0ass_mask_source_0ass_asm_BB348_72:",
        "	cmpq	$0, 160(%rsp)",
        "	je	_0ass_mask_source_0ass_asm_BB348_113",
        "	xorl	%r12d, %r12d",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_92:",
        "	movq	104(%rsp), %rax",
        "	movq	(%rax,%r12), %r9",
        "	movq	8(%rax,%r12), %rax",
        "_0ass_mask_source_0ass_asm_tmp3473:",
        "	movq	%rax, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rbp, %r8",
        "	callq	mask_source_0ass_asm_shim_starts_with",
        "_0ass_mask_source_0ass_asm_tmp3474:",
        "	testb	%al, %al",
        "	jne	_0ass_mask_source_0ass_asm_BB348_94",
        "	addq	$32, %r12",
        "	cmpq	%r12, 216(%rsp)",
        "	jne	_0ass_mask_source_0ass_asm_BB348_92",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_113",
        "_0ass_mask_source_0ass_asm_BB348_28:",
        "_0ass_mask_source_0ass_asm_tmp3435:",
        "	movq	112(%rsp), %rcx",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count14do_count_chars",
        "_0ass_mask_source_0ass_asm_tmp3436:",
        "_0ass_mask_source_0ass_asm_BB348_30:",
        "	addq	%rbp, %rax",
        "_0ass_mask_source_0ass_asm_tmp3439:",
        "	movq	168(%rsp), %rcx",
        "	movq	%rcx, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rax, %r8",
        "	movq	176(%rsp), %r9",
        "	callq	mask_source_0ass_asm_shim_find_seq",
        "_0ass_mask_source_0ass_asm_tmp3440:",
        "	movq	%rdx, %rdi",
        "	testb	$1, %al",
        "	cmoveq	%r15, %rdi",
        "_0ass_mask_source_0ass_asm_BB348_57:",
        "	movq	48(%rsp), %rax",
        "	movq	%rax, 64(%rsp)",
        "	movq	%r15, 72(%rsp)",
        "	leaq	64(%rsp), %rcx",
        "	movq	%rbp, %rdx",
        "	movq	%rdi, %r8",
        "	callq	mask_source_0ass_asm_shim_mask_range",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_114",
        "_0ass_mask_source_0ass_asm_BB348_54:",
        "	movq	%rbp, %rax",
        "	movq	%r15, %rdi",
        "	cmpq	%r15, %rbp",
        "	je	_0ass_mask_source_0ass_asm_BB348_57",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_55:",
        "	cmpl	$10, (%rsi,%rax,4)",
        "	je	_0ass_mask_source_0ass_asm_BB348_56",
        "	incq	%rax",
        "	cmpq	%rax, %r15",
        "	jne	_0ass_mask_source_0ass_asm_BB348_55",
        "	movq	%r15, %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_57",
        "_0ass_mask_source_0ass_asm_BB348_74:",
        "	movq	(%r13,%r14), %rcx",
        "	movq	8(%r13,%r14), %rdx",
        "	cmpq	$32, %rdx",
        "	jae	_0ass_mask_source_0ass_asm_BB348_75",
        "_0ass_mask_source_0ass_asm_tmp3458:",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count23char_count_general_case",
        "_0ass_mask_source_0ass_asm_tmp3459:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_77",
        "_0ass_mask_source_0ass_asm_BB348_94:",
        "	movq	104(%rsp), %rax",
        "	movq	(%rax,%r12), %rcx",
        "	movq	8(%rax,%r12), %rdx",
        "	cmpq	$32, %rdx",
        "	jae	_0ass_mask_source_0ass_asm_BB348_95",
        "_0ass_mask_source_0ass_asm_tmp3478:",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count23char_count_general_case",
        "_0ass_mask_source_0ass_asm_tmp3479:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_97",
        "_0ass_mask_source_0ass_asm_BB348_75:",
        "_0ass_mask_source_0ass_asm_tmp3456:",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count14do_count_chars",
        "_0ass_mask_source_0ass_asm_tmp3457:",
        "_0ass_mask_source_0ass_asm_BB348_77:",
        "	movq	%rax, %rdi",
        "	movq	(%r13,%r14), %rdx",
        "	movq	8(%r13,%r14), %r8",
        "_0ass_mask_source_0ass_asm_tmp3460:",
        "	leaq	64(%rsp), %rcx",
        "	callq	mask_source_0ass_asm_shim_raw_close",
        "_0ass_mask_source_0ass_asm_tmp3461:",
        "	addq	%rbp, %rdi",
        "	movq	72(%rsp), %r9",
        "	movq	80(%rsp), %r12",
        "_0ass_mask_source_0ass_asm_tmp3462:",
        "	movq	%r12, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rdi, %r8",
        "	movq	%r9, %rbx",
        "	callq	mask_source_0ass_asm_shim_find_seq",
        "_0ass_mask_source_0ass_asm_tmp3463:",
        "	movq	%rdx, 56(%rsp)",
        "	movq	%r15, %rdi",
        "	cmpq	$1, %rax",
        "	jne	_0ass_mask_source_0ass_asm_BB348_83",
        "	cmpq	$32, %r12",
        "	jae	_0ass_mask_source_0ass_asm_BB348_81",
        "_0ass_mask_source_0ass_asm_tmp3466:",
        "	movq	%rbx, %rcx",
        "	movq	%r12, %rdx",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count23char_count_general_case",
        "_0ass_mask_source_0ass_asm_tmp3467:",
        "	movq	56(%rsp), %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_82",
        "_0ass_mask_source_0ass_asm_BB348_95:",
        "_0ass_mask_source_0ass_asm_tmp3476:",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count14do_count_chars",
        "_0ass_mask_source_0ass_asm_tmp3477:",
        "_0ass_mask_source_0ass_asm_BB348_97:",
        "	movq	%rax, %r14",
        "	addq	%rax, %rbp",
        "	movq	%r15, %rdi",
        "	cmpq	%r15, %rbp",
        "	jae	_0ass_mask_source_0ass_asm_BB348_112",
        "	movq	%rbp, %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_99",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_110:",
        "	addq	%rcx, %rdi",
        "	cmpq	%r15, %rdi",
        "	jae	_0ass_mask_source_0ass_asm_BB348_111",
        "_0ass_mask_source_0ass_asm_BB348_99:",
        "	movq	104(%rsp), %rax",
        "	cmpq	$0, 24(%rax,%r12)",
        "	je	_0ass_mask_source_0ass_asm_BB348_100",
        "	movq	104(%rsp), %rax",
        "	movq	16(%rax,%r12), %rdx",
        "	movzbl	(%rdx), %eax",
        "	testb	%al, %al",
        "	jns	_0ass_mask_source_0ass_asm_BB348_109",
        "	movl	%eax, %ecx",
        "	andl	$31, %ecx",
        "	movzbl	1(%rdx), %r9d",
        "	andl	$63, %r9d",
        "	cmpb	$-33, %al",
        "	jbe	_0ass_mask_source_0ass_asm_BB348_105",
        "	movzbl	2(%rdx), %r8d",
        "	shll	$6, %r9d",
        "	andl	$63, %r8d",
        "	orl	%r9d, %r8d",
        "	cmpb	$-16, %al",
        "	jb	_0ass_mask_source_0ass_asm_BB348_107",
        "	movzbl	3(%rdx), %eax",
        "	andl	$7, %ecx",
        "	shll	$18, %ecx",
        "	shll	$6, %r8d",
        "	andl	$63, %eax",
        "	orl	%r8d, %eax",
        "	orl	%ecx, %eax",
        "	movl	$2, %ecx",
        "	cmpl	%eax, (%rsi,%rdi,4)",
        "	je	_0ass_mask_source_0ass_asm_BB348_110",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_100",
        "_0ass_mask_source_0ass_asm_BB348_105:",
        "	shll	$6, %ecx",
        "	orl	%r9d, %ecx",
        "	movl	%ecx, %eax",
        "	.p2align	4",
        "_0ass_mask_source_0ass_asm_BB348_109:",
        "	movl	$2, %ecx",
        "	cmpl	%eax, (%rsi,%rdi,4)",
        "	je	_0ass_mask_source_0ass_asm_BB348_110",
        "_0ass_mask_source_0ass_asm_BB348_100:",
        "	movq	104(%rsp), %rax",
        "	movq	(%rax,%r12), %r9",
        "	movq	8(%rax,%r12), %rax",
        "_0ass_mask_source_0ass_asm_tmp3481:",
        "	movq	%rax, 32(%rsp)",
        "	movq	%rsi, %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rdi, %r8",
        "	callq	mask_source_0ass_asm_shim_starts_with",
        "_0ass_mask_source_0ass_asm_tmp3482:",
        "	movl	$1, %ecx",
        "	testb	%al, %al",
        "	je	_0ass_mask_source_0ass_asm_BB348_110",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_102",
        "_0ass_mask_source_0ass_asm_BB348_107:",
        "	shll	$12, %ecx",
        "	orl	%ecx, %r8d",
        "	movl	%r8d, %eax",
        "	movl	$2, %ecx",
        "	cmpl	%eax, (%rsi,%rdi,4)",
        "	je	_0ass_mask_source_0ass_asm_BB348_110",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_100",
        "_0ass_mask_source_0ass_asm_BB348_56:",
        "	movq	%rax, %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_57",
        "_0ass_mask_source_0ass_asm_BB348_81:",
        "_0ass_mask_source_0ass_asm_tmp3464:",
        "	movq	%rbx, %rcx",
        "	movq	%r12, %rdx",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count14do_count_chars",
        "_0ass_mask_source_0ass_asm_tmp3465:",
        "	movq	56(%rsp), %rdi",
        "_0ass_mask_source_0ass_asm_BB348_82:",
        "	addq	%rax, %rdi",
        "_0ass_mask_source_0ass_asm_BB348_83:",
        "	movq	(%r13,%r14), %rcx",
        "	movq	8(%r13,%r14), %rdx",
        "	cmpq	$32, %rdx",
        "	jae	_0ass_mask_source_0ass_asm_BB348_84",
        "_0ass_mask_source_0ass_asm_tmp3470:",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count23char_count_general_case",
        "_0ass_mask_source_0ass_asm_tmp3471:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_89",
        "_0ass_mask_source_0ass_asm_BB348_84:",
        "_0ass_mask_source_0ass_asm_tmp3468:",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count14do_count_chars",
        "_0ass_mask_source_0ass_asm_tmp3469:",
        "_0ass_mask_source_0ass_asm_BB348_89:",
        "	addq	%rbp, %rax",
        "	movq	48(%rsp), %rcx",
        "	movq	%rcx, 128(%rsp)",
        "	movq	%r15, 136(%rsp)",
        "	leaq	128(%rsp), %rcx",
        "	movq	%rax, %rdx",
        "	movq	%rdi, %r8",
        "	callq	mask_source_0ass_asm_shim_mask_range",
        "	movq	64(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_mask_source_0ass_asm_BB348_114",
        "	movl	$1, %r8d",
        "	movq	%rbx, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_114",
        "_0ass_mask_source_0ass_asm_BB348_111:",
        "	movq	%r15, %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_112",
        "_0ass_mask_source_0ass_asm_BB348_51:",
        "_0ass_mask_source_0ass_asm_tmp3448:",
        "	movq	56(%rsp), %rcx",
        "	movq	%r14, %rdx",
        "	callq	_RNvNtNtCshMZDxP1FGp6_4core3str5count14do_count_chars",
        "_0ass_mask_source_0ass_asm_tmp3449:",
        "_0ass_mask_source_0ass_asm_BB348_64:",
        "	addq	%rax, %r12",
        "	movq	%r12, %rdi",
        "_0ass_mask_source_0ass_asm_BB348_65:",
        "	movq	48(%rsp), %rax",
        "	movq	%rax, 128(%rsp)",
        "	movq	%r15, 136(%rsp)",
        "	leaq	128(%rsp), %rcx",
        "	movq	%rbp, %rdx",
        "	movq	%rdi, %r8",
        "	callq	mask_source_0ass_asm_shim_mask_range",
        "	testq	%rbx, %rbx",
        "	je	_0ass_mask_source_0ass_asm_BB348_114",
        "	movl	$1, %r8d",
        "	movq	56(%rsp), %rcx",
        "	movq	%rbx, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_114",
        "_0ass_mask_source_0ass_asm_BB348_102:",
        "	addq	%r14, %rdi",
        "_0ass_mask_source_0ass_asm_BB348_112:",
        "	movq	%rdi, %rax",
        "	subq	%r14, %rax",
        "	movl	$0, %r8d",
        "	cmovaeq	%rax, %r8",
        "	movq	48(%rsp), %rax",
        "	movq	%rax, 64(%rsp)",
        "	movq	%r15, 72(%rsp)",
        "	leaq	64(%rsp), %rcx",
        "	movq	%rbp, %rdx",
        "	callq	mask_source_0ass_asm_shim_mask_range",
        "	cmpq	%r15, %rdi",
        "	cmovaeq	%r15, %rdi",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_114",
        "_0ass_mask_source_0ass_asm_BB348_115:",
        "	movq	48(%rsp), %rcx",
        "	movq	144(%rsp), %rbx",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_3",
        "_0ass_mask_source_0ass_asm_BB348_2:",
        "	movl	$4, %ecx",
        "_0ass_mask_source_0ass_asm_BB348_3:",
        "	leaq	(%rcx,%r15,4), %rax",
        "	movq	%rcx, 64(%rsp)",
        "	movq	%r15, 80(%rsp)",
        "	movq	%rcx, 72(%rsp)",
        "	movq	%rax, 88(%rsp)",
        "_0ass_mask_source_0ass_asm_tmp3486:",
        "	leaq	64(%rsp), %rdx",
        "	movq	%rbx, %rcx",
        "	callq	mask_source_0ass_asm_shim_string_from_iter_chars",
        "_0ass_mask_source_0ass_asm_tmp3487:",
        "	movq	240(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_mask_source_0ass_asm_BB348_6",
        "	shlq	$2, %rdx",
        "	movl	$4, %r8d",
        "	movq	%rsi, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_mask_source_0ass_asm_BB348_6:",
        "	movq	%rbx, %rax",
        "	addq	$264, %rsp",
        "	popq	%rbx",
        "	popq	%rbp",
        "	popq	%rdi",
        "	popq	%rsi",
        "	popq	%r12",
        "	popq	%r13",
        "	popq	%r14",
        "	popq	%r15",
        "	retq",
        "_0ass_mask_source_0ass_asm_BB348_8:",
        "_0ass_mask_source_0ass_asm_tmp3484:",
        "	movl	$4, %ecx",
        "	movq	%rbx, %rdx",
        "	callq	_RNvNtCs7O965yhFJjN_5alloc7raw_vec12handle_error",
        "_0ass_mask_source_0ass_asm_tmp3485:",
        "	ud2",
        "_0ass_mask_source_0ass_asm_BB348_116:",
        "_0ass_mask_source_0ass_asm_tmp3432:",
        "	callq	mask_source_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        "_0ass_mask_source_0ass_asm_BB348_16:",
        "_0ass_mask_source_0ass_asm_tmp3488:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_62",
        "_0ass_mask_source_0ass_asm_BB348_59:",
        "_0ass_mask_source_0ass_asm_tmp3452:",
        "	testq	%rbx, %rbx",
        "	movq	96(%rsp), %rdi",
        "	movq	48(%rsp), %rcx",
        "	je	_0ass_mask_source_0ass_asm_BB348_61",
        "	movq	%rbx, %rdx",
        "	movl	$1, %r8d",
        "	movq	%rcx, %rbx",
        "	movq	56(%rsp), %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	movq	%rbx, %rcx",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_61",
        "_0ass_mask_source_0ass_asm_BB348_85:",
        "_0ass_mask_source_0ass_asm_tmp3472:",
        "	movq	64(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	movq	96(%rsp), %rdi",
        "	movq	48(%rsp), %rcx",
        "	je	_0ass_mask_source_0ass_asm_BB348_61",
        "	movl	$1, %r8d",
        "	movq	%rcx, %r14",
        "	movq	%rbx, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	movq	%r14, %rcx",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_61",
        "_0ass_mask_source_0ass_asm_BB348_10:",
        "_0ass_mask_source_0ass_asm_tmp3483:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_11",
        "_0ass_mask_source_0ass_asm_BB348_15:",
        "_0ass_mask_source_0ass_asm_tmp3480:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_11",
        "_0ass_mask_source_0ass_asm_BB348_12:",
        "_0ass_mask_source_0ass_asm_tmp3475:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_11",
        "_0ass_mask_source_0ass_asm_BB348_13:",
        "_0ass_mask_source_0ass_asm_tmp3455:",
        "	jmp	_0ass_mask_source_0ass_asm_BB348_11",
        "_0ass_mask_source_0ass_asm_BB348_14:",
        "_0ass_mask_source_0ass_asm_tmp3443:",
        "_0ass_mask_source_0ass_asm_BB348_11:",
        "	movq	96(%rsp), %rdi",
        "	movq	48(%rsp), %rcx",
        "_0ass_mask_source_0ass_asm_BB348_61:",
        "	movl	$4, %r8d",
        "	movq	%rdi, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_mask_source_0ass_asm_BB348_62:",
        "	movq	240(%rsp), %rcx",
        "	movq	%rsi, %rdx",
        "	callq	mask_source_0ass_asm_shim_drop_vec_char",
        "	callq	mask_source_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        options(att_syntax),
    );
}

// 0ass : données référencées (pool de constantes).
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".section	.rdata,\"dr\"\n	.p2align	4\n_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.181:\n	.quad	_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.180\n	.asciz	\"\\037\\000\\000\\000\\000\\000\\000\\000\\205\\000\\000\\000A\\000\\000\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.760:\n	.quad	_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.180\n	.asciz	\"\\037\\000\\000\\000\\000\\000\\000\\000}}\\000\\000\\000\\n\\000\\000\"\n\n	.p2align	3, 0x0\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.860:\n	.asciz	\"\\001\\\"\\300\"\n\n	.p2align	3, 0x0\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.871:\n	.asciz	\"\\300\\300\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_mask_source_0ass_asm_anon.79f9dbbd14c2aeec0522b172c4990c0c.180:\n	.asciz	\"crates\\\\zeroass_core\\\\src\\\\scan.rs\"\n\n	.p2align	3, 0x0\n.text\n"
);

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
pub fn mask_source(src: &str, language: &LangProfile) -> String {
    if std::hint::black_box(false) {
        mask_source_portable(src, language)
    } else {
        mask_source_0ass_asm(src, language)
    }
}

// 0ass : couche de shims pour les appels externes de l'assembleur.
// Chaque shim est un point d'entrée stable qui retranscrit l'appel std.
#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn mask_source_0ass_asm_shim_drop_vec_char(p: *mut std::vec::Vec<char>) {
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_from_iter_chars(it: core::str::Chars<'_>) -> std::vec::Vec<char> {
    let mut out: std::vec::Vec<char> = std::vec::Vec::new();
    for c in it {
        out.push(c);
    }
    out
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_panic_cannot_unwind() -> ! {
    std::process::abort()
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_string_from_iter_chars(
    it: std::vec::IntoIter<char>,
) -> std::string::String {
    let mut out = std::string::String::new();
    for c in it {
        out.push(c);
    }
    out
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_starts_with(chars: &[char], at: usize, needle: &str) -> bool {
    starts_with(chars, at, needle)
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_rust_raw_string(
    chars: &[char],
    at: usize,
) -> Option<(usize, String)> {
    rust_raw_string(chars, at)
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_find_seq(
    chars: &[char],
    from: usize,
    needle: &str,
) -> Option<usize> {
    find_seq(chars, from, needle)
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
#[allow(improper_ctypes_definitions)]
pub extern "C" fn mask_source_0ass_asm_shim_mask_range(out: &mut [char], from: usize, to: usize) {
    mask_range(out, from, to)
}
#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn mask_source_0ass_asm_shim_raw_close(open: &str) -> String {
    raw_close(open)
}

// ---------------------------------------------------------------------------
// Détection des fonctions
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
        for (i, b) in s.bytes().enumerate() {
            if b == b'\n' {
                starts.push(i + 1);
            }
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
    let mut i = 0usize;
    while i + needle.len() <= bytes.len() {
        if &bytes[i..i + needle.len()] == needle {
            let before_ok = i == 0 || !is_word_byte(bytes[i - 1]);
            let after = i + needle.len();
            let after_ok = after >= bytes.len() || !is_word_byte(bytes[after]);
            if before_ok && after_ok {
                count += 1;
                i = after;
                continue;
            }
        }
        i += 1;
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
    let chars: Vec<char> = body.chars().collect();
    let mut count = 0usize;
    for (i, c) in chars.iter().enumerate() {
        if *c != '[' || i <= from {
            continue;
        }
        let mut j = i + 1;
        let mut depth = 1i32;
        while j < chars.len() && depth > 0 {
            match chars[j] {
                '[' => depth += 1,
                ']' => depth -= 1,
                _ => {}
            }
            j += 1;
        }
        if depth == 0 && j - i > 2 {
            let inner: String = chars[i + 1..j - 1].iter().collect();
            if inner
                .chars()
                .any(|c| c.is_alphanumeric() || c == '_' || c == '.')
            {
                count += 1;
            }
        }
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
#[cfg(all(test, target_arch = "x86_64"))]
mod asm_mask_regression {
    use super::*;
    use crate::lang::by_extension;

    #[test]
    fn asm_mask_matches_portable_on_tricky_sources() {
        let lang = by_extension("rs").unwrap();
        let samples: &[&str] = &[
            "//! x\nfn f() {}\n",
            "/* a\n b */ fn g() {}\n",
            "fn h() { let s = \"fn fake() {}\"; }\n",
            "fn i() { let s = r#\"fn raw() {}\"#; }\n",
            "fn j() { let c = '\\''; }\n",
            "fn k() { let x = 'a'; let y = 1; }\n",
            include_str!("../../zeroass_engine/src/asmgen/rewrite.rs"),
        ];
        for (i, src) in samples.iter().enumerate() {
            let asm = mask_source(src, lang);
            let portable = mask_source_portable(src, lang);
            assert_eq!(asm, portable, "divergence sur l'echantillon {i}");
        }
    }
}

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
