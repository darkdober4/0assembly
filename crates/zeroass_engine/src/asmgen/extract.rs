//! Extraction de l'assembleur et des types référencés.

use std::path::{Path, PathBuf};

use super::parse::{matching_paren, RUST_KEYWORDS};

/// Directive de métadonnées (déroulement / debug) à **ne pas** recopier dans un
/// bloc `naked_asm!` : les cadres SEH (`.seh_*`) et CFI (`.cfi_*`) émis par
/// rustc pour la fonction d'origine seraient non fermés et feraient échouer
/// l'assembleur (« Unfinished frame! »).
pub fn is_meta_directive(t: &str) -> bool {
    t.starts_with(".seh_") || t.starts_with(".cfi_") || t.starts_with(".loc")
}

/// Extrait le corps assembleur d'un symbole.
pub fn extract_function_asm(asm: &str, symbol: &str) -> Option<String> {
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
pub fn call_targets(body: &str) -> Vec<String> {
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
pub const MAX_CLOSURE_SYMBOLS: usize = 300;

pub const MAX_CLOSURE_BYTES: usize = 2 * 1024 * 1024;

/// Index (colonne 0, terminé par `:`) des symboles définis dans les unités `.s`.
/// Une seule passe de lecture, puis des recherches O(1) : indispensable, sinon
/// chaque symbole rescannait des dizaines de mégaoctets.
pub struct AsmIndex<'a> {
    texts: &'a [&'a str],
    map: std::collections::HashMap<String, usize>,
}

impl<'a> AsmIndex<'a> {
    pub fn new(texts: &'a [&'a str]) -> Self {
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
    pub fn find(&self, symbol: &str) -> Option<&'a str> {
        self.map.get(symbol).map(|&i| self.texts[i])
    }
}

/// Marqueur inséré devant chaque corps de fonction ajouté par
/// `gather_local_closure`. Il sert de frontière : le remplacement
/// (`build_replacement`) ne garde que le corps principal, car ces ajouts sont
/// des références (leurs appels ne sont pas réécrits vers un label local).
pub const CLOSURE_MARKER: &str = "# 0ass:closure";

/// Assemble le corps et, transitivement, les définitions des symboles appelés
/// qui existent dans **n'importe quelle** unité `.s` du crate
/// (monomorphisations, drop glue, closures…). Renvoie le code réuni et la liste
/// des appels restés externes.
pub fn gather_local_closure(index: &AsmIndex, body: &str) -> (String, Vec<String>, bool) {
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
        code.push_str(CLOSURE_MARKER);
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
pub fn is_allowed_external(sym: &str) -> bool {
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

// 0ass : repli portable (corps d'origine) pour les autres architectures.
#[cfg(not(target_arch = "x86_64"))]
pub fn is_label_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
}

// 0ass : repli conservé, compilé ici mais jamais exécuté — il garde en vie
// les symboles appelés par l'assembleur (dépendances, monomorphisations).
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn is_label_char_portable(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn is_label_char_0ass_asm(b: u8) -> bool {
    core::arch::naked_asm!(
        "	leal	-48(%rcx), %eax",
        "	xorl	%edx, %edx",
        "	cmpb	$10, %al",
        "	setb	%dl",
        "	xorl	%eax, %eax",
        "	cmpb	$91, %cl",
        "	setb	%al",
        "	cmpb	$65, %cl",
        "	cmovael	%eax, %edx",
        "	xorl	%r8d, %r8d",
        "	cmpb	$123, %cl",
        "	setb	%r8b",
        "	cmpb	$97, %cl",
        "	cmovbl	%edx, %r8d",
        "	cmpb	$95, %cl",
        "	sete	%dl",
        "	cmpb	$46, %cl",
        "	sete	%al",
        "	orb	%dl, %al",
        "	orb	%r8b, %al",
        "	retq",
        options(att_syntax),
    );
}

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
pub fn is_label_char(b: u8) -> bool {
    if std::hint::black_box(false) {
        is_label_char_portable(b)
    } else {
        is_label_char_0ass_asm(b)
    }
}

/// Labels `.L…` référencés dans un texte asm (approximation lexicale).
pub fn referenced_labels(text: &str) -> Vec<String> {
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
pub fn defined_labels(text: &str) -> Vec<String> {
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
pub fn extract_label_block(asm: &str, label: &str) -> Option<String> {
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
pub fn extract_referenced_data(index: &AsmIndex, body: &str) -> String {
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
        let block = index
            .find(&label)
            .and_then(|t| extract_label_block(t, &label));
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
pub fn prefix_labels(text: &str, symbol: &str) -> String {
    // Le préfixe commence par `_` : un symbole assembleur ne peut pas commencer
    // par un chiffre (d'où l'échec avec `0ass_…`).
    text.replace(".L", &format!("_0ass_{symbol}_"))
}

/// Encode un bloc asm en littéral de chaîne Rust (pour `global_asm!`).
pub fn asm_string_block(text: &str) -> String {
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
pub fn collect_calls(body: &str) -> Vec<String> {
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
pub fn camel_type_tokens(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for tok in s.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
        if tok.len() >= 2
            && tok
                .chars()
                .next()
                .map(|c| c.is_uppercase())
                .unwrap_or(false)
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
// 0ass : repli portable (corps d'origine) pour les autres architectures.
#[cfg(not(target_arch = "x86_64"))]
pub fn extract_type_defs(src: &str, names: &[String]) -> String {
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

// 0ass : repli conservé, compilé ici mais jamais exécuté — il garde en vie
// les symboles appelés par l'assembleur (dépendances, monomorphisations).
#[cfg(target_arch = "x86_64")]
#[allow(dead_code)]
pub fn extract_type_defs_portable(src: &str, names: &[String]) -> String {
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

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn extract_type_defs_0ass_asm(src: &str, names: &[String]) -> String {
    core::arch::naked_asm!(
        "_0ass_extract_type_defs_0ass_asm_func_begin0:",
        "	pushq	%r15",
        "	pushq	%r14",
        "	pushq	%r13",
        "	pushq	%r12",
        "	pushq	%rsi",
        "	pushq	%rdi",
        "	pushq	%rbp",
        "	pushq	%rbx",
        "	subq	$376, %rsp",
        "	movq	%r8, %rdi",
        "	movq	%rcx, %rsi",
        "	movq	(%rdx), %rax",
        "	movq	8(%rdx), %rcx",
        "	movq	$0, 248(%rsp)",
        "	movq	%rcx, 256(%rsp)",
        "	movq	%rax, 264(%rsp)",
        "	movq	%rcx, 272(%rsp)",
        "	movq	$0, 280(%rsp)",
        "	movq	%rcx, 288(%rsp)",
        "	movabsq	$42949672970, %rax",
        "	movq	%rax, 296(%rsp)",
        "	movb	$1, 304(%rsp)",
        "	movw	$0, 312(%rsp)",
        "_0ass_extract_type_defs_0ass_asm_tmp0:",
        "	leaq	248(%rsp), %rcx",
        "	callq	extract_type_defs_0ass_asm_shim_lines_next",
        "_0ass_extract_type_defs_0ass_asm_tmp1:",
        "	movq	%rax, %rbx",
        "	testq	%rax, %rax",
        "	movq	%rsi, 320(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_2",
        "	movq	%rdx, %r14",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc35___rust_no_alloc_shim_is_unstable_v2",
        "	movl	$64, %ecx",
        "	movl	$8, %edx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc12___rust_alloc",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_8",
        "	movq	%rax, %r12",
        "	movq	%rbx, (%rax)",
        "	movq	%r14, 8(%rax)",
        "	movq	$4, 80(%rsp)",
        "	movq	%rax, 88(%rsp)",
        "	movq	$1, 96(%rsp)",
        "	movq	312(%rsp), %rax",
        "	movq	%rax, 208(%rsp)",
        "	movups	248(%rsp), %xmm0",
        "	movups	264(%rsp), %xmm1",
        "	movups	280(%rsp), %xmm2",
        "	movups	296(%rsp), %xmm3",
        "	movaps	%xmm3, 192(%rsp)",
        "	movaps	%xmm2, 176(%rsp)",
        "	movaps	%xmm1, 160(%rsp)",
        "	movaps	%xmm0, 144(%rsp)",
        "_0ass_extract_type_defs_0ass_asm_tmp2:",
        "	leaq	144(%rsp), %rcx",
        "	callq	extract_type_defs_0ass_asm_shim_lines_next",
        "_0ass_extract_type_defs_0ass_asm_tmp3:",
        "	movq	%rax, %rbx",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_12",
        "	movq	%rdx, %r14",
        "	movq	%rdi, 48(%rsp)",
        "	movq	%r12, %rsi",
        "	movl	$1, %ebp",
        "	movl	$4, %r13d",
        "	movl	$24, %edi",
        "	leaq	80(%rsp), %r15",
        "	leaq	144(%rsp), %r12",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_14:",
        "	cmpq	%r13, %rbp",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_15",
        "_0ass_extract_type_defs_0ass_asm_tmp5:",
        "	movq	$16, 32(%rsp)",
        "	movl	$1, %r8d",
        "	movl	$8, %r9d",
        "	movq	%r15, %rcx",
        "	movq	%r13, %rdx",
        "	callq	extract_type_defs_0ass_asm_shim_reserve_and_handle",
        "_0ass_extract_type_defs_0ass_asm_tmp6:",
        "	movq	80(%rsp), %r13",
        "	movq	88(%rsp), %rax",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_18",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_15:",
        "	movq	%rsi, %rax",
        "_0ass_extract_type_defs_0ass_asm_BB6_18:",
        "	movq	%rbx, -8(%rax,%rdi)",
        "	movq	%rax, %rsi",
        "	movq	%r14, (%rax,%rdi)",
        "	incq	%rbp",
        "	movq	%rbp, 96(%rsp)",
        "_0ass_extract_type_defs_0ass_asm_tmp7:",
        "	movq	%r12, %rcx",
        "	callq	extract_type_defs_0ass_asm_shim_lines_next",
        "_0ass_extract_type_defs_0ass_asm_tmp8:",
        "	movq	%rax, %rbx",
        "	movq	%rdx, %r14",
        "	addq	$16, %rdi",
        "	testq	%rax, %rax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_14",
        "	movq	80(%rsp), %rdx",
        "	movq	88(%rsp), %r12",
        "	movq	48(%rsp), %rdi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_3",
        "_0ass_extract_type_defs_0ass_asm_BB6_2:",
        "	movl	$8, %r12d",
        "	xorl	%ebp, %ebp",
        "	xorl	%edx, %edx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_3",
        "_0ass_extract_type_defs_0ass_asm_BB6_12:",
        "	movl	$4, %edx",
        "	movl	$1, %ebp",
        "_0ass_extract_type_defs_0ass_asm_BB6_3:",
        "	movq	$0, 104(%rsp)",
        "	movq	$1, 112(%rsp)",
        "	movq	$0, 120(%rsp)",
        "	movq	$0, 80(%rsp)",
        "	movq	$8, 88(%rsp)",
        "	movq	$0, 96(%rsp)",
        "	testq	%rbp, %rbp",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_4",
        "	movq	%rdx, 232(%rsp)",
        "	movq	(%rdi), %r14",
        "	movq	8(%rdi), %rax",
        "	movq	%rax, 336(%rsp)",
        "	leaq	(,%rax,8), %rax",
        "	leaq	(%rax,%rax,2), %rax",
        "	movq	%rax, 360(%rsp)",
        "	leaq	248(%rsp), %r13",
        "	xorl	%esi, %esi",
        "	movq	%r12, 64(%rsp)",
        "	movq	%r14, 224(%rsp)",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_37",
        "_0ass_extract_type_defs_0ass_asm_BB6_4:",
        "	movq	120(%rsp), %rax",
        "	movq	320(%rsp), %r14",
        "	movq	%rax, 16(%r14)",
        "	movq	104(%rsp), %rax",
        "	movq	%rax, (%r14)",
        "	movq	112(%rsp), %rax",
        "	movq	%rax, 8(%r14)",
        "	movl	$8, %edi",
        "	movq	80(%rsp), %rax",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_33",
        "_0ass_extract_type_defs_0ass_asm_BB6_32:",
        "	shlq	$3, %rax",
        "	movq	%rdx, %rsi",
        "	leaq	(%rax,%rax,2), %rdx",
        "	movl	$8, %r8d",
        "	movq	%rdi, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	movq	%rsi, %rdx",
        "_0ass_extract_type_defs_0ass_asm_BB6_33:",
        "	testq	%rdx, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_35",
        "	shlq	$4, %rdx",
        "	movl	$8, %r8d",
        "	movq	%r12, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_35:",
        "	movq	%r14, %rax",
        "	addq	$376, %rsp",
        "	popq	%rbx",
        "	popq	%rbp",
        "	popq	%rdi",
        "	popq	%rsi",
        "	popq	%r12",
        "	popq	%r13",
        "	popq	%r14",
        "	popq	%r15",
        "	retq",
        "_0ass_extract_type_defs_0ass_asm_BB6_166:",
        "	movq	48(%rsp), %rsi",
        "	movq	56(%rsp), %rdi",
        "	movq	64(%rsp), %r12",
        "_0ass_extract_type_defs_0ass_asm_BB6_152:",
        "	testq	%rdi, %rdi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_255",
        "_0ass_extract_type_defs_0ass_asm_BB6_254:",
        "	shlq	$4, %rdi",
        "	movl	$8, %r8d",
        "	movq	%r13, %rcx",
        "	movq	%rdi, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_255:",
        "	leaq	248(%rsp), %r13",
        "_0ass_extract_type_defs_0ass_asm_BB6_256:",
        "	incq	%rsi",
        "	cmpq	%rbp, %rsi",
        "	jae	_0ass_extract_type_defs_0ass_asm_BB6_25",
        "_0ass_extract_type_defs_0ass_asm_BB6_37:",
        "	movq	%rsi, %rcx",
        "	shlq	$4, %rcx",
        "	movq	(%r12,%rcx), %rax",
        "	movq	8(%r12,%rcx), %rcx",
        "	leaq	(%rax,%rcx), %rdx",
        "	testq	%rcx, %rcx",
        "	movq	%rsi, 48(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_38",
        "	xorl	%r9d, %r9d",
        "	movq	%rax, %r8",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_43",
        "_0ass_extract_type_defs_0ass_asm_BB6_62:",
        "	movzbl	%r10b, %r10d",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %r11",
        "	movzbl	(%r11,%r10), %r10d",
        "	shrb	%r10b",
        "_0ass_extract_type_defs_0ass_asm_BB6_63:",
        "	testb	$1, %r10b",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_39",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_64:",
        "	cmpq	%rdx, %r8",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_65",
        "_0ass_extract_type_defs_0ass_asm_BB6_43:",
        "	movq	%r8, %r11",
        "	movq	%r9, %rcx",
        "	movzbl	(%r8), %r10d",
        "	testb	%r10b, %r10b",
        "	js	_0ass_extract_type_defs_0ass_asm_BB6_45",
        "	leaq	1(%r11), %r8",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_51",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_45:",
        "	movl	%r10d, %r9d",
        "	andl	$31, %r9d",
        "	movzbl	1(%r11), %edi",
        "	andl	$63, %edi",
        "	cmpb	$-33, %r10b",
        "	jbe	_0ass_extract_type_defs_0ass_asm_BB6_46",
        "	movzbl	2(%r11), %esi",
        "	shll	$6, %edi",
        "	andl	$63, %esi",
        "	orl	%edi, %esi",
        "	cmpb	$-16, %r10b",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_48",
        "	leaq	4(%r11), %r8",
        "	movzbl	3(%r11), %r10d",
        "	andl	$7, %r9d",
        "	shll	$18, %r9d",
        "	shll	$6, %esi",
        "	andl	$63, %r10d",
        "	orl	%esi, %r10d",
        "	orl	%r9d, %r10d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_50",
        "_0ass_extract_type_defs_0ass_asm_BB6_46:",
        "	leaq	2(%r11), %r8",
        "	shll	$6, %r9d",
        "	orl	%edi, %r9d",
        "	movl	%r9d, %r10d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_51",
        "_0ass_extract_type_defs_0ass_asm_BB6_48:",
        "	leaq	3(%r11), %r8",
        "	shll	$12, %r9d",
        "	orl	%r9d, %esi",
        "	movl	%esi, %r10d",
        "_0ass_extract_type_defs_0ass_asm_BB6_50:",
        "	movq	48(%rsp), %rsi",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_51:",
        "	movq	%r8, %r9",
        "	subq	%r11, %r9",
        "	addq	%rcx, %r9",
        "	leal	-9(%r10), %r11d",
        "	cmpl	$5, %r11d",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_64",
        "	cmpl	$32, %r10d",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_64",
        "	cmpl	$133, %r10d",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_39",
        "	movl	%r10d, %r11d",
        "	shrl	$8, %r11d",
        "	cmpl	$31, %r11d",
        "	jg	_0ass_extract_type_defs_0ass_asm_BB6_58",
        "	testl	%r11d, %r11d",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_61",
        "	cmpl	$22, %r11d",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_39",
        "	cmpl	$5760, %r10d",
        "	sete	%r10b",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_63",
        "_0ass_extract_type_defs_0ass_asm_BB6_58:",
        "	cmpl	$32, %r11d",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_62",
        "	cmpl	$48, %r11d",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_39",
        "	cmpl	$12288, %r10d",
        "	sete	%r10b",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_63",
        "_0ass_extract_type_defs_0ass_asm_BB6_61:",
        "	movzbl	%r10b, %r10d",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %r11",
        "	movzbl	(%r11,%r10), %r10d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_63",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_65:",
        "	xorl	%ecx, %ecx",
        "	xorl	%r9d, %r9d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_90",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_38:",
        "	movq	%rax, %r8",
        "	xorl	%r9d, %r9d",
        "	xorl	%ecx, %ecx",
        "_0ass_extract_type_defs_0ass_asm_BB6_39:",
        "	cmpq	%rdx, %r8",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_40",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_90",
        "_0ass_extract_type_defs_0ass_asm_BB6_84:",
        "	movzbl	%r11b, %r11d",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %rsi",
        "	movzbl	(%rsi,%r11), %r11d",
        "	shrb	%r11b",
        "_0ass_extract_type_defs_0ass_asm_BB6_85:",
        "	testb	$1, %r11b",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_88",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_86:",
        "	cmpq	%rdx, %r8",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_89",
        "_0ass_extract_type_defs_0ass_asm_BB6_40:",
        "	movq	%rdx, %r10",
        "	movzbl	-1(%rdx), %r11d",
        "	testb	%r11b, %r11b",
        "	js	_0ass_extract_type_defs_0ass_asm_BB6_66",
        "	leaq	-1(%r10), %rdx",
        "	leal	-9(%r11), %esi",
        "	cmpl	$5, %esi",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_86",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_74",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_66:",
        "	movzbl	-2(%r10), %esi",
        "	cmpb	$-64, %sil",
        "	jge	_0ass_extract_type_defs_0ass_asm_BB6_67",
        "	movzbl	-3(%r10), %edi",
        "	cmpb	$-64, %dil",
        "	jge	_0ass_extract_type_defs_0ass_asm_BB6_69",
        "	leaq	-4(%r10), %rdx",
        "	movzbl	-4(%r10), %ebx",
        "	andl	$7, %ebx",
        "	shll	$6, %ebx",
        "	andl	$63, %edi",
        "	orl	%ebx, %edi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_71",
        "_0ass_extract_type_defs_0ass_asm_BB6_67:",
        "	leaq	-2(%r10), %rdx",
        "	andl	$31, %esi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_72",
        "_0ass_extract_type_defs_0ass_asm_BB6_69:",
        "	leaq	-3(%r10), %rdx",
        "	andl	$15, %edi",
        "_0ass_extract_type_defs_0ass_asm_BB6_71:",
        "	shll	$6, %edi",
        "	andl	$63, %esi",
        "	orl	%edi, %esi",
        "_0ass_extract_type_defs_0ass_asm_BB6_72:",
        "	shll	$6, %esi",
        "	andl	$63, %r11d",
        "	orl	%esi, %r11d",
        "	leal	-9(%r11), %esi",
        "	cmpl	$5, %esi",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_86",
        "_0ass_extract_type_defs_0ass_asm_BB6_74:",
        "	cmpl	$32, %r11d",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_86",
        "	cmpl	$133, %r11d",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_88",
        "	movl	%r11d, %esi",
        "	shrl	$8, %esi",
        "	cmpl	$31, %esi",
        "	jg	_0ass_extract_type_defs_0ass_asm_BB6_80",
        "	testl	%esi, %esi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_83",
        "	cmpl	$22, %esi",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_88",
        "	cmpl	$5760, %r11d",
        "	sete	%r11b",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_85",
        "_0ass_extract_type_defs_0ass_asm_BB6_80:",
        "	cmpl	$32, %esi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_84",
        "	cmpl	$48, %esi",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_88",
        "	cmpl	$12288, %r11d",
        "	sete	%r11b",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_85",
        "_0ass_extract_type_defs_0ass_asm_BB6_83:",
        "	movzbl	%r11b, %r11d",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %rsi",
        "	movzbl	(%rsi,%r11), %r11d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_85",
        "_0ass_extract_type_defs_0ass_asm_BB6_88:",
        "	subq	%r8, %r9",
        "	addq	%r10, %r9",
        "_0ass_extract_type_defs_0ass_asm_BB6_89:",
        "	movq	48(%rsp), %rsi",
        "_0ass_extract_type_defs_0ass_asm_BB6_90:",
        "	movq	%r9, %rdx",
        "	subq	%rcx, %rdx",
        "	addq	%rax, %rcx",
        "	addq	%r9, %rax",
        "	movq	$0, 248(%rsp)",
        "	movq	%rdx, 256(%rsp)",
        "	movq	%rcx, 264(%rsp)",
        "	movq	%rdx, 272(%rsp)",
        "	movq	%rcx, 280(%rsp)",
        "	movq	%rax, 288(%rsp)",
        "	movq	$0, 296(%rsp)",
        "	movw	$1, 304(%rsp)",
        "	movq	%r13, %rcx",
        "	callq	extract_type_defs_0ass_asm_shim_split_next",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_256",
        "	movq	%rax, %rdi",
        "	movq	%rdx, %rbx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc35___rust_no_alloc_shim_is_unstable_v2",
        "	movl	$64, %ecx",
        "	movl	$8, %edx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc12___rust_alloc",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_92",
        "	movq	%rax, %r13",
        "	movq	%rdi, (%rax)",
        "	movq	%rbx, 8(%rax)",
        "	movups	248(%rsp), %xmm0",
        "	movups	264(%rsp), %xmm1",
        "	movups	280(%rsp), %xmm2",
        "	movups	296(%rsp), %xmm3",
        "	movaps	%xmm3, 192(%rsp)",
        "	movaps	%xmm2, 176(%rsp)",
        "	movaps	%xmm1, 160(%rsp)",
        "	movaps	%xmm0, 144(%rsp)",
        "	leaq	144(%rsp), %rcx",
        "	callq	extract_type_defs_0ass_asm_shim_split_next",
        "	movl	$1, %r14d",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_94",
        "	movl	$1, %r10d",
        "	movl	$4, %edi",
        "	movq	%r13, %r9",
        "	movl	$4, %r8d",
        "	movabsq	$9223372036854775800, %rcx",
        "	movq	%r15, 72(%rsp)",
        "	cmpq	%r8, %r10",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_102",
        "_0ass_extract_type_defs_0ass_asm_BB6_103:",
        "	incq	%r8",
        "	leaq	(%rdi,%rdi), %r9",
        "	cmpq	%r8, %r9",
        "	cmovaq	%r9, %r8",
        "	cmpq	$5, %r8",
        "	movl	$4, %r9d",
        "	cmovaeq	%r8, %r9",
        "	movq	%r9, %rbx",
        "	shlq	$4, %rbx",
        "	shrq	$60, %r8",
        "	setne	%r8b",
        "	cmpq	%rcx, %rbx",
        "	seta	%cl",
        "	orb	%r8b, %cl",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_104",
        "	movq	%r10, %r12",
        "	movq	%r9, 56(%rsp)",
        "	movq	%rdx, %rsi",
        "	movq	%rax, %r15",
        "	testq	%rdi, %rdi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_107",
        "	movq	%rdi, %rdx",
        "	shlq	$4, %rdx",
        "	movl	$8, %r8d",
        "	movq	%r13, %rcx",
        "	movq	%rbx, %r9",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_realloc",
        "	movq	%rax, %r9",
        "	testq	%rax, %rax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_111",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_109",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_102:",
        "	movq	%rdi, 56(%rsp)",
        "	movq	%r13, 128(%rsp)",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_112",
        "_0ass_extract_type_defs_0ass_asm_BB6_107:",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc35___rust_no_alloc_shim_is_unstable_v2",
        "	movl	$8, %edx",
        "	movq	%rbx, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc12___rust_alloc",
        "	movq	%rax, %r9",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_109",
        "_0ass_extract_type_defs_0ass_asm_BB6_111:",
        "	movq	%r15, %rax",
        "	movq	%rsi, %rdx",
        "	movq	%r12, %r10",
        "	movq	%r9, 128(%rsp)",
        "	movq	56(%rsp), %r8",
        "_0ass_extract_type_defs_0ass_asm_BB6_112:",
        "	movq	%r10, %rcx",
        "	shlq	$4, %rcx",
        "	movq	%rax, (%r9,%rcx)",
        "	movq	%r9, 344(%rsp)",
        "	movq	%rdx, 8(%r9,%rcx)",
        "	incq	%r10",
        "	movq	%r10, 240(%rsp)",
        "	movzbl	201(%rsp), %r13d",
        "	movq	144(%rsp), %rdi",
        "	movq	152(%rsp), %r10",
        "	movq	160(%rsp), %rax",
        "	movq	%rax, 352(%rsp)",
        "	movq	184(%rsp), %r11",
        "	movzbl	200(%rsp), %eax",
        "	movb	%al, 136(%rsp)",
        "	movq	176(%rsp), %rsi",
        "	movq	192(%rsp), %r9",
        "	movq	%rdi, %r12",
        "	movl	%r13d, %r15d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_113",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_126:",
        "	xorl	%r15d, %r15d",
        "	movq	%r9, %rdi",
        "	movq	%r9, %r12",
        "_0ass_extract_type_defs_0ass_asm_BB6_141:",
        "	subq	%rcx, %rdx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_142",
        "_0ass_extract_type_defs_0ass_asm_BB6_113:",
        "	testb	$1, %r15b",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_114",
        "	movq	%r12, %rcx",
        "_0ass_extract_type_defs_0ass_asm_BB6_116:",
        "	cmpq	%r11, %rsi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_138",
        "	movq	%rsi, %r12",
        "	movq	%r9, %rdx",
        "	movzbl	(%rsi), %r15d",
        "	testb	%r15b, %r15b",
        "	js	_0ass_extract_type_defs_0ass_asm_BB6_119",
        "	leaq	1(%r12), %rsi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_124",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_119:",
        "	movl	%r15d, %r9d",
        "	andl	$31, %r9d",
        "	movzbl	1(%r12), %eax",
        "	andl	$63, %eax",
        "	cmpb	$-33, %r15b",
        "	jbe	_0ass_extract_type_defs_0ass_asm_BB6_120",
        "	movzbl	2(%r12), %ebx",
        "	shll	$6, %eax",
        "	andl	$63, %ebx",
        "	orl	%eax, %ebx",
        "	cmpb	$-16, %r15b",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_122",
        "	leaq	4(%r12), %rsi",
        "	movzbl	3(%r12), %r15d",
        "	andl	$7, %r9d",
        "	shll	$18, %r9d",
        "	shll	$6, %ebx",
        "	andl	$63, %r15d",
        "	orl	%ebx, %r15d",
        "	orl	%r9d, %r15d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_124",
        "_0ass_extract_type_defs_0ass_asm_BB6_120:",
        "	leaq	2(%r12), %rsi",
        "	shll	$6, %r9d",
        "	orl	%eax, %r9d",
        "	movl	%r9d, %r15d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_124",
        "_0ass_extract_type_defs_0ass_asm_BB6_122:",
        "	leaq	3(%r12), %rsi",
        "	shll	$12, %r9d",
        "	orl	%r9d, %ebx",
        "	movl	%ebx, %r15d",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_124:",
        "	movq	%rsi, %r9",
        "	subq	%r12, %r9",
        "	addq	%rdx, %r9",
        "	cmpl	$32, %r15d",
        "	ja	_0ass_extract_type_defs_0ass_asm_BB6_127",
        "	movl	%r15d, %eax",
        "	movabsq	$4294983168, %rbx",
        "	btq	%rax, %rbx",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_126",
        "_0ass_extract_type_defs_0ass_asm_BB6_127:",
        "	cmpl	$133, %r15d",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	movl	%r15d, %eax",
        "	shrl	$8, %eax",
        "	cmpl	$31, %eax",
        "	jg	_0ass_extract_type_defs_0ass_asm_BB6_132",
        "	testl	%eax, %eax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_135",
        "	cmpl	$22, %eax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	cmpl	$5760, %r15d",
        "	sete	%al",
        "	testb	$1, %al",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_126",
        "_0ass_extract_type_defs_0ass_asm_BB6_132:",
        "	cmpl	$32, %eax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_136",
        "	cmpl	$48, %eax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	cmpl	$12288, %r15d",
        "	sete	%al",
        "	testb	$1, %al",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_126",
        "_0ass_extract_type_defs_0ass_asm_BB6_135:",
        "	movzbl	%r15b, %eax",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %rbx",
        "	movzbl	(%rbx,%rax), %eax",
        "	testb	$1, %al",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_126",
        "_0ass_extract_type_defs_0ass_asm_BB6_136:",
        "	movzbl	%r15b, %eax",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %rbx",
        "	movzbl	(%rbx,%rax), %eax",
        "	shrb	%al",
        "	testb	$1, %al",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_116",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_126",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_138:",
        "	movb	$1, %r13b",
        "	cmpb	$0, 136(%rsp)",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_139",
        "	movq	%rcx, %r12",
        "	movb	$1, %r15b",
        "	movq	%r10, %rdx",
        "	cmpq	%rcx, %r10",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_141",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_114",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_139:",
        "	movq	%rcx, %r12",
        "	movb	$1, %r15b",
        "	movq	%r10, %rdx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_141",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_142:",
        "	movq	%rsi, 176(%rsp)",
        "	movq	%r9, 192(%rsp)",
        "	movq	%rdi, 144(%rsp)",
        "	movb	%r13b, 201(%rsp)",
        "	movq	352(%rsp), %rax",
        "	addq	%rcx, %rax",
        "	movq	56(%rsp), %rdi",
        "	movq	128(%rsp), %r13",
        "	movq	64(%rsp), %r12",
        "	movabsq	$9223372036854775800, %rcx",
        "	movq	240(%rsp), %r10",
        "	movq	344(%rsp), %r9",
        "	cmpq	%r8, %r10",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_102",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_103",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_114:",
        "	movq	128(%rsp), %r13",
        "	movq	64(%rsp), %r12",
        "	movq	72(%rsp), %r15",
        "	movq	48(%rsp), %rsi",
        "	movq	56(%rsp), %rdi",
        "	movq	240(%rsp), %r10",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_95",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_94:",
        "	movl	$4, %edi",
        "	movl	$1, %r10d",
        "_0ass_extract_type_defs_0ass_asm_BB6_95:",
        "	movq	%r10, %rcx",
        "	negq	%rcx",
        "	movq	%r13, %rax",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_96",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_153:",
        "	movq	(%rax), %rdx",
        "	cmpl	$1836412517, (%rdx)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_154",
        "_0ass_extract_type_defs_0ass_asm_BB6_151:",
        "	addq	$16, %rax",
        "	leaq	(%rcx,%r14), %rdx",
        "	incq	%rdx",
        "	incq	%r14",
        "	cmpq	$1, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_152",
        "_0ass_extract_type_defs_0ass_asm_BB6_96:",
        "	movq	8(%rax), %rdx",
        "	cmpq	$4, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_153",
        "	cmpq	$5, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_149",
        "	cmpq	$6, %rdx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_151",
        "	movq	(%rax), %rdx",
        "	movl	(%rdx), %r8d",
        "	movl	$1970435187, %r9d",
        "	xorl	%r9d, %r8d",
        "	movzwl	4(%rdx), %edx",
        "	xorl	$29795, %edx",
        "	orl	%r8d, %edx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_151",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_154",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_149:",
        "	movq	(%rax), %rdx",
        "	movl	(%rdx), %r8d",
        "	movl	$1767993972, %r9d",
        "	xorl	%r9d, %r8d",
        "	movzbl	4(%rdx), %edx",
        "	xorl	$116, %edx",
        "	orl	%r8d, %edx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_151",
        "_0ass_extract_type_defs_0ass_asm_BB6_154:",
        "	cmpq	%r10, %r14",
        "	jae	_0ass_extract_type_defs_0ass_asm_BB6_155",
        "	movq	24(%rax), %rsi",
        "	testq	%rsi, %rsi",
        "	js	_0ass_extract_type_defs_0ass_asm_BB6_157",
        "	movq	%rdi, 56(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_159",
        "	movq	16(%rax), %rdi",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc35___rust_no_alloc_shim_is_unstable_v2",
        "	movl	$1, %edx",
        "	movq	%rsi, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc12___rust_alloc",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_168",
        "	movq	%rax, %r15",
        "	movq	%rax, %rcx",
        "	movq	%rdi, %rdx",
        "	movq	%rsi, %r8",
        "	callq	memcpy",
        "	movq	%rsi, %rax",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_160",
        "_0ass_extract_type_defs_0ass_asm_BB6_155:",
        "	movq	%rdi, 56(%rsp)",
        "_0ass_extract_type_defs_0ass_asm_BB6_159:",
        "	movl	$1, %r15d",
        "	xorl	%eax, %eax",
        "_0ass_extract_type_defs_0ass_asm_BB6_160:",
        "	movq	224(%rsp), %r14",
        "	cmpq	$0, 336(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_165",
        "	xorl	%esi, %esi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_162",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_164:",
        "	addq	$24, %rsi",
        "	cmpq	%rsi, 360(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_165",
        "_0ass_extract_type_defs_0ass_asm_BB6_162:",
        "	cmpq	%rax, 16(%r14,%rsi)",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_164",
        "	movq	8(%r14,%rsi), %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rax, %r8",
        "	movq	%rax, %r12",
        "	callq	memcmp",
        "	testl	%eax, %eax",
        "	movq	%r12, %rax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_164",
        "	movq	96(%rsp), %rax",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_176",
        "	movq	88(%rsp), %rsi",
        "	shlq	$3, %rax",
        "	leaq	(%rax,%rax,2), %rdi",
        "	xorl	%ebx, %ebx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_173",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_175:",
        "	addq	$24, %rbx",
        "	cmpq	%rbx, %rdi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_176",
        "_0ass_extract_type_defs_0ass_asm_BB6_173:",
        "	cmpq	%r12, 16(%rsi,%rbx)",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_175",
        "	movq	%r12, %r8",
        "	movq	8(%rsi,%rbx), %rcx",
        "	movq	%r15, %rdx",
        "	callq	memcmp",
        "	testl	%eax, %eax",
        "	movq	%r12, %rax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_175",
        "_0ass_extract_type_defs_0ass_asm_BB6_165:",
        "	testq	%rax, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_166",
        "	movl	$1, %r8d",
        "	movq	%r15, %rcx",
        "	movq	%rax, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_166",
        "_0ass_extract_type_defs_0ass_asm_BB6_176:",
        "	movq	%r15, 72(%rsp)",
        "	movq	$0, 144(%rsp)",
        "	movq	$1, 152(%rsp)",
        "	movq	$0, 160(%rsp)",
        "	movq	48(%rsp), %rsi",
        "	xorl	%r15d, %r15d",
        "	cmpq	%rbp, %rsi",
        "	jae	_0ass_extract_type_defs_0ass_asm_BB6_177",
        "	movl	$1, %edx",
        "	xorl	%r14d, %r14d",
        "	movq	$0, 136(%rsp)",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_180",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_203:",
        "	incq	%rsi",
        "	cmpq	%rbp, %rsi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_204",
        "_0ass_extract_type_defs_0ass_asm_BB6_180:",
        "	movq	%rsi, %rax",
        "	shlq	$4, %rax",
        "	movq	64(%rsp), %rcx",
        "	movq	(%rcx,%rax), %rbx",
        "	movq	8(%rcx,%rax), %rdi",
        "	movq	144(%rsp), %rax",
        "	testq	%r15, %r15",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_181",
        "	cmpq	%r15, %rax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_190",
        "_0ass_extract_type_defs_0ass_asm_BB6_192:",
        "	movb	$10, (%rdx,%r15)",
        "	incq	%r15",
        "	movq	%r15, 160(%rsp)",
        "	movq	144(%rsp), %rax",
        "	subq	%r15, %rax",
        "	cmpq	%rax, %rdi",
        "	ja	_0ass_extract_type_defs_0ass_asm_BB6_194",
        "_0ass_extract_type_defs_0ass_asm_BB6_199:",
        "	testq	%rdi, %rdi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_200",
        "_0ass_extract_type_defs_0ass_asm_BB6_196:",
        "	movq	152(%rsp), %rax",
        "	movq	%rax, 48(%rsp)",
        "	leaq	(%rax,%r15), %rcx",
        "	movq	%rbx, %rdx",
        "	movq	%rdi, %r8",
        "	callq	memcpy",
        "	addq	%rdi, %r15",
        "	movq	%r15, 160(%rsp)",
        "	addq	%rbx, %rdi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_197",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_259:",
        "	incl	%r14d",
        "	movb	$1, %al",
        "	movq	%rax, 136(%rsp)",
        "_0ass_extract_type_defs_0ass_asm_BB6_260:",
        "	cmpq	%rdi, %rbx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_261",
        "_0ass_extract_type_defs_0ass_asm_BB6_197:",
        "	movzbl	(%rbx), %eax",
        "	testb	%al, %al",
        "	js	_0ass_extract_type_defs_0ass_asm_BB6_205",
        "	incq	%rbx",
        "	cmpl	$123, %eax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_211",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_259",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_205:",
        "	movl	%eax, %ecx",
        "	andl	$31, %ecx",
        "	movzbl	1(%rbx), %r8d",
        "	andl	$63, %r8d",
        "	cmpb	$-33, %al",
        "	jbe	_0ass_extract_type_defs_0ass_asm_BB6_206",
        "	movzbl	2(%rbx), %edx",
        "	shll	$6, %r8d",
        "	andl	$63, %edx",
        "	orl	%r8d, %edx",
        "	cmpb	$-16, %al",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_208",
        "	movzbl	3(%rbx), %eax",
        "	addq	$4, %rbx",
        "	andl	$7, %ecx",
        "	shll	$18, %ecx",
        "	shll	$6, %edx",
        "	andl	$63, %eax",
        "	orl	%edx, %eax",
        "	orl	%ecx, %eax",
        "	cmpl	$123, %eax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_211",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_259",
        "_0ass_extract_type_defs_0ass_asm_BB6_206:",
        "	addq	$2, %rbx",
        "	shll	$6, %ecx",
        "	orl	%r8d, %ecx",
        "	movl	%ecx, %eax",
        "	cmpl	$123, %eax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_211",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_259",
        "_0ass_extract_type_defs_0ass_asm_BB6_208:",
        "	addq	$3, %rbx",
        "	shll	$12, %ecx",
        "	orl	%ecx, %edx",
        "	movl	%edx, %eax",
        "	cmpl	$123, %eax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_259",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_211:",
        "	cmpl	$125, %eax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_260",
        "	decl	%r14d",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_260",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_261:",
        "	movq	48(%rsp), %rdx",
        "	testb	$1, 136(%rsp)",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_202",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_203",
        "_0ass_extract_type_defs_0ass_asm_BB6_181:",
        "	xorl	%r15d, %r15d",
        "	subq	%r15, %rax",
        "	cmpq	%rax, %rdi",
        "	jbe	_0ass_extract_type_defs_0ass_asm_BB6_199",
        "_0ass_extract_type_defs_0ass_asm_BB6_194:",
        "_0ass_extract_type_defs_0ass_asm_tmp18:",
        "	movq	$1, 32(%rsp)",
        "	movl	$1, %r9d",
        "	leaq	144(%rsp), %rcx",
        "	movq	%r15, %rdx",
        "	movq	%rdi, %r8",
        "	callq	extract_type_defs_0ass_asm_shim_reserve_and_handle",
        "_0ass_extract_type_defs_0ass_asm_tmp19:",
        "	movq	160(%rsp), %r15",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_196",
        "_0ass_extract_type_defs_0ass_asm_BB6_200:",
        "	movq	%r15, 160(%rsp)",
        "	testb	$1, 136(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_203",
        "_0ass_extract_type_defs_0ass_asm_BB6_202:",
        "	testl	%r14d, %r14d",
        "	jg	_0ass_extract_type_defs_0ass_asm_BB6_203",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_177",
        "_0ass_extract_type_defs_0ass_asm_BB6_190:",
        "_0ass_extract_type_defs_0ass_asm_tmp16:",
        "	movq	$1, 32(%rsp)",
        "	movl	$1, %r8d",
        "	movl	$1, %r9d",
        "	leaq	144(%rsp), %rcx",
        "	movq	%r15, %rdx",
        "	callq	extract_type_defs_0ass_asm_shim_reserve_and_handle",
        "_0ass_extract_type_defs_0ass_asm_tmp17:",
        "	movq	152(%rsp), %rdx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_192",
        "_0ass_extract_type_defs_0ass_asm_BB6_204:",
        "	movq	%rbp, %rsi",
        "_0ass_extract_type_defs_0ass_asm_BB6_177:",
        "	movq	120(%rsp), %r10",
        "	testq	%r10, %r10",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_178",
        "	movq	104(%rsp), %rax",
        "	subq	%r10, %rax",
        "	cmpq	$1, %rax",
        "	jbe	_0ass_extract_type_defs_0ass_asm_BB6_214",
        "_0ass_extract_type_defs_0ass_asm_BB6_216:",
        "	movq	112(%rsp), %rax",
        "	movw	$2570, (%rax,%r10)",
        "	addq	$2, %r10",
        "	movq	%r10, 120(%rsp)",
        "	movq	152(%rsp), %rbx",
        "	testq	%r15, %r15",
        "	movq	%rsi, 48(%rsp)",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_219",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_218",
        "_0ass_extract_type_defs_0ass_asm_BB6_178:",
        "	xorl	%r10d, %r10d",
        "	movq	152(%rsp), %rbx",
        "	testq	%r15, %r15",
        "	movq	%rsi, 48(%rsp)",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_218",
        "_0ass_extract_type_defs_0ass_asm_BB6_219:",
        "	addq	%rbx, %r15",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_220",
        "_0ass_extract_type_defs_0ass_asm_BB6_240:",
        "	movzbl	%al, %eax",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %rcx",
        "	movzbl	(%rcx,%rax), %eax",
        "	shrb	%al",
        "_0ass_extract_type_defs_0ass_asm_BB6_241:",
        "	testb	$1, %al",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_243",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_242:",
        "	cmpq	%r15, %rbx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_218",
        "_0ass_extract_type_defs_0ass_asm_BB6_220:",
        "	movq	%r15, %rdi",
        "	movzbl	-1(%r15), %eax",
        "	testb	%al, %al",
        "	js	_0ass_extract_type_defs_0ass_asm_BB6_222",
        "	leaq	-1(%rdi), %r15",
        "	leal	-9(%rax), %ecx",
        "	cmpl	$5, %ecx",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_242",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_230",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_222:",
        "	movzbl	-2(%rdi), %ecx",
        "	cmpb	$-64, %cl",
        "	jge	_0ass_extract_type_defs_0ass_asm_BB6_223",
        "	movzbl	-3(%rdi), %edx",
        "	cmpb	$-64, %dl",
        "	jge	_0ass_extract_type_defs_0ass_asm_BB6_225",
        "	leaq	-4(%rdi), %r15",
        "	movzbl	-4(%rdi), %r8d",
        "	andl	$7, %r8d",
        "	shll	$6, %r8d",
        "	andl	$63, %edx",
        "	orl	%r8d, %edx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_227",
        "_0ass_extract_type_defs_0ass_asm_BB6_223:",
        "	leaq	-2(%rdi), %r15",
        "	andl	$31, %ecx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_228",
        "_0ass_extract_type_defs_0ass_asm_BB6_225:",
        "	leaq	-3(%rdi), %r15",
        "	andl	$15, %edx",
        "_0ass_extract_type_defs_0ass_asm_BB6_227:",
        "	shll	$6, %edx",
        "	andl	$63, %ecx",
        "	orl	%edx, %ecx",
        "_0ass_extract_type_defs_0ass_asm_BB6_228:",
        "	shll	$6, %ecx",
        "	andl	$63, %eax",
        "	orl	%ecx, %eax",
        "	leal	-9(%rax), %ecx",
        "	cmpl	$5, %ecx",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_242",
        "_0ass_extract_type_defs_0ass_asm_BB6_230:",
        "	cmpl	$32, %eax",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_242",
        "	cmpl	$133, %eax",
        "	jb	_0ass_extract_type_defs_0ass_asm_BB6_243",
        "	movl	%eax, %ecx",
        "	shrl	$8, %ecx",
        "	cmpl	$31, %ecx",
        "	jg	_0ass_extract_type_defs_0ass_asm_BB6_236",
        "	testl	%ecx, %ecx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_239",
        "	cmpl	$22, %ecx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_243",
        "	cmpl	$5760, %eax",
        "	sete	%al",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_241",
        "_0ass_extract_type_defs_0ass_asm_BB6_236:",
        "	cmpl	$32, %ecx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_240",
        "	cmpl	$48, %ecx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_243",
        "	cmpl	$12288, %eax",
        "	sete	%al",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_241",
        "_0ass_extract_type_defs_0ass_asm_BB6_239:",
        "	movzbl	%al, %eax",
        "	movq	__imp__RNvNtNtNtCshMZDxP1FGp6_4core7unicode12unicode_data11white_space14WHITESPACE_MAP(%rip), %rcx",
        "	movzbl	(%rcx,%rax), %eax",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_241",
        "_0ass_extract_type_defs_0ass_asm_BB6_218:",
        "	xorl	%edi, %edi",
        "	movq	72(%rsp), %r15",
        "_0ass_extract_type_defs_0ass_asm_BB6_249:",
        "	addq	%r10, %rdi",
        "	movq	%rdi, 120(%rsp)",
        "	movq	96(%rsp), %rsi",
        "	cmpq	80(%rsp), %rsi",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_251",
        "_0ass_extract_type_defs_0ass_asm_tmp26:",
        "	leaq	80(%rsp), %rcx",
        "	callq	_RNvMs7_NtCs7O965yhFJjN_5alloc7raw_vecINtB5_6RawVecNtNtB7_6string6StringE8grow_oneCs5TqNI3Pe7tl_3std",
        "_0ass_extract_type_defs_0ass_asm_tmp27:",
        "_0ass_extract_type_defs_0ass_asm_BB6_251:",
        "	movq	88(%rsp), %rax",
        "	leaq	(%rsi,%rsi,2), %rcx",
        "	movq	%r12, (%rax,%rcx,8)",
        "	movq	%r15, 8(%rax,%rcx,8)",
        "	movq	%r12, 16(%rax,%rcx,8)",
        "	incq	%rsi",
        "	movq	%rsi, 96(%rsp)",
        "	movq	144(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	movq	56(%rsp), %rdi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_253",
        "	movl	$1, %r8d",
        "	movq	%rbx, %rcx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_253:",
        "	testq	%rdi, %rdi",
        "	movq	48(%rsp), %rsi",
        "	movq	64(%rsp), %r12",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_254",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_255",
        "_0ass_extract_type_defs_0ass_asm_BB6_243:",
        "	subq	%rbx, %rdi",
        "	movq	104(%rsp), %rax",
        "	subq	%r10, %rax",
        "	cmpq	%rax, %rdi",
        "	ja	_0ass_extract_type_defs_0ass_asm_BB6_244",
        "	testq	%rdi, %rdi",
        "	movq	72(%rsp), %r15",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_248",
        "_0ass_extract_type_defs_0ass_asm_BB6_246:",
        "	movq	112(%rsp), %rcx",
        "	addq	%r10, %rcx",
        "	movq	%rbx, %rdx",
        "	movq	%rdi, %r8",
        "	movq	%r10, %rsi",
        "	callq	memcpy",
        "	movq	%rsi, %r10",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_249",
        "_0ass_extract_type_defs_0ass_asm_BB6_248:",
        "	xorl	%edi, %edi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_249",
        "_0ass_extract_type_defs_0ass_asm_BB6_244:",
        "_0ass_extract_type_defs_0ass_asm_tmp23:",
        "	movq	$1, 32(%rsp)",
        "	movl	$1, %r9d",
        "	leaq	104(%rsp), %rcx",
        "	movq	%r10, %rdx",
        "	movq	%rdi, %r8",
        "	callq	extract_type_defs_0ass_asm_shim_reserve_and_handle",
        "_0ass_extract_type_defs_0ass_asm_tmp24:",
        "	movq	120(%rsp), %r10",
        "	movq	72(%rsp), %r15",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_246",
        "_0ass_extract_type_defs_0ass_asm_BB6_214:",
        "_0ass_extract_type_defs_0ass_asm_tmp21:",
        "	movq	$1, 32(%rsp)",
        "	movl	$2, %r8d",
        "	movl	$1, %r9d",
        "	leaq	104(%rsp), %rcx",
        "	movq	%r10, %rdx",
        "	callq	extract_type_defs_0ass_asm_shim_reserve_and_handle",
        "_0ass_extract_type_defs_0ass_asm_tmp22:",
        "	movq	120(%rsp), %r10",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_216",
        "_0ass_extract_type_defs_0ass_asm_BB6_104:",
        "	xorl	%ebx, %ebx",
        "	leaq	328(%rsp), %rax",
        "_0ass_extract_type_defs_0ass_asm_BB6_110:",
        "	movq	%rbx, (%rax)",
        "	movq	328(%rsp), %rcx",
        "	movq	368(%rsp), %rdx",
        "_0ass_extract_type_defs_0ass_asm_tmp13:",
        "	callq	_RNvNtCs7O965yhFJjN_5alloc7raw_vec12handle_error",
        "_0ass_extract_type_defs_0ass_asm_tmp14:",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_9",
        "_0ass_extract_type_defs_0ass_asm_BB6_157:",
        "	xorl	%ecx, %ecx",
        "_0ass_extract_type_defs_0ass_asm_BB6_169:",
        "_0ass_extract_type_defs_0ass_asm_tmp29:",
        "	movq	%r12, %rsi",
        "	movq	%r15, %rdx",
        "	callq	_RNvNtCs7O965yhFJjN_5alloc7raw_vec12handle_error",
        "_0ass_extract_type_defs_0ass_asm_tmp30:",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_9",
        "_0ass_extract_type_defs_0ass_asm_BB6_25:",
        "	movq	88(%rsp), %rdi",
        "	movq	96(%rsp), %rsi",
        "	movq	120(%rsp), %rax",
        "	movq	320(%rsp), %r14",
        "	movq	%rax, 16(%r14)",
        "	movups	104(%rsp), %xmm0",
        "	movups	%xmm0, (%r14)",
        "	testq	%rsi, %rsi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_30",
        "	leaq	8(%rdi), %rbx",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_27",
        "	.p2align	4",
        "_0ass_extract_type_defs_0ass_asm_BB6_29:",
        "	addq	$24, %rbx",
        "	decq	%rsi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_30",
        "_0ass_extract_type_defs_0ass_asm_BB6_27:",
        "	movq	-8(%rbx), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_29",
        "	movq	(%rbx), %rcx",
        "	movl	$1, %r8d",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_29",
        "_0ass_extract_type_defs_0ass_asm_BB6_30:",
        "	movq	232(%rsp), %rdx",
        "	movq	80(%rsp), %rax",
        "	testq	%rax, %rax",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_32",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_33",
        "_0ass_extract_type_defs_0ass_asm_BB6_92:",
        "_0ass_extract_type_defs_0ass_asm_tmp32:",
        "	movl	$8, %ecx",
        "	movl	$64, %edx",
        "	callq	_RNvNtCs7O965yhFJjN_5alloc7raw_vec12handle_error",
        "_0ass_extract_type_defs_0ass_asm_tmp33:",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_9",
        "_0ass_extract_type_defs_0ass_asm_BB6_8:",
        "_0ass_extract_type_defs_0ass_asm_tmp10:",
        "	movl	$8, %ecx",
        "	movl	$64, %edx",
        "	callq	_RNvNtCs7O965yhFJjN_5alloc7raw_vec12handle_error",
        "_0ass_extract_type_defs_0ass_asm_tmp11:",
        "_0ass_extract_type_defs_0ass_asm_BB6_9:",
        "	ud2",
        "_0ass_extract_type_defs_0ass_asm_BB6_109:",
        "	movq	$8, 328(%rsp)",
        "	leaq	368(%rsp), %rax",
        "	movq	64(%rsp), %r12",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_110",
        "_0ass_extract_type_defs_0ass_asm_BB6_168:",
        "	movq	%rsi, %r15",
        "	movl	$1, %ecx",
        "	movq	64(%rsp), %r12",
        "	movq	56(%rsp), %rdi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_169",
        "_0ass_extract_type_defs_0ass_asm_BB6_183:",
        "_0ass_extract_type_defs_0ass_asm_tmp25:",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_184",
        "_0ass_extract_type_defs_0ass_asm_BB6_182:",
        "_0ass_extract_type_defs_0ass_asm_tmp20:",
        "_0ass_extract_type_defs_0ass_asm_BB6_184:",
        "	xorl	%esi, %esi",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_185",
        "_0ass_extract_type_defs_0ass_asm_BB6_257:",
        "_0ass_extract_type_defs_0ass_asm_tmp28:",
        "	movb	$1, %sil",
        "	testq	%r12, %r12",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_185",
        "	movl	$1, %r8d",
        "	movq	72(%rsp), %rcx",
        "	movq	%r12, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_185:",
        "	movq	144(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_187",
        "	movq	152(%rsp), %rcx",
        "	movl	$1, %r8d",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_187:",
        "	testq	%r12, %r12",
        "	sete	%al",
        "	orb	%al, %sil",
        "	movq	64(%rsp), %rsi",
        "	movq	56(%rsp), %rdi",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_148",
        "	movl	$1, %r8d",
        "	movq	72(%rsp), %rcx",
        "	movq	%r12, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_148",
        "_0ass_extract_type_defs_0ass_asm_BB6_21:",
        "_0ass_extract_type_defs_0ass_asm_tmp4:",
        "	movq	%r12, %rcx",
        "	movl	$64, %edx",
        "	movl	$8, %r8d",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	callq	extract_type_defs_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        "_0ass_extract_type_defs_0ass_asm_BB6_87:",
        "_0ass_extract_type_defs_0ass_asm_tmp34:",
        "	movq	64(%rsp), %r12",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_145",
        "_0ass_extract_type_defs_0ass_asm_BB6_5:",
        "_0ass_extract_type_defs_0ass_asm_tmp12:",
        "	callq	extract_type_defs_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        "_0ass_extract_type_defs_0ass_asm_BB6_22:",
        "_0ass_extract_type_defs_0ass_asm_tmp9:",
        "	movq	80(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_23",
        "	callq	extract_type_defs_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        "_0ass_extract_type_defs_0ass_asm_BB6_23:",
        "	movq	88(%rsp), %rcx",
        "	shlq	$4, %rdx",
        "	movl	$8, %r8d",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "	callq	extract_type_defs_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        "_0ass_extract_type_defs_0ass_asm_BB6_147:",
        "_0ass_extract_type_defs_0ass_asm_tmp31:",
        "_0ass_extract_type_defs_0ass_asm_BB6_148:",
        "	testq	%rdi, %rdi",
        "	movq	%rsi, %r12",
        "	jne	_0ass_extract_type_defs_0ass_asm_BB6_144",
        "	jmp	_0ass_extract_type_defs_0ass_asm_BB6_145",
        "_0ass_extract_type_defs_0ass_asm_BB6_143:",
        "_0ass_extract_type_defs_0ass_asm_tmp15:",
        "	testq	%rdi, %rdi",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_145",
        "_0ass_extract_type_defs_0ass_asm_BB6_144:",
        "	shlq	$4, %rdi",
        "	movl	$8, %r8d",
        "	movq	%r13, %rcx",
        "	movq	%rdi, %rdx",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_145:",
        "	leaq	80(%rsp), %rcx",
        "	callq	extract_type_defs_0ass_asm_shim_drop_vec_string",
        "	movq	104(%rsp), %rdx",
        "	testq	%rdx, %rdx",
        "	je	_0ass_extract_type_defs_0ass_asm_BB6_146",
        "	movq	112(%rsp), %rcx",
        "	movl	$1, %r8d",
        "	callq	_RNvCs5WqGp7zLRnA_7___rustc14___rust_dealloc",
        "_0ass_extract_type_defs_0ass_asm_BB6_146:",
        "	movq	232(%rsp), %rcx",
        "	movq	%r12, %rdx",
        "	callq	extract_type_defs_0ass_asm_shim_drop_vec_str",
        "	callq	extract_type_defs_0ass_asm_shim_panic_cannot_unwind",
        "	ud2",
        options(att_syntax),
    );
}

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
pub fn extract_type_defs(src: &str, names: &[String]) -> String {
    if std::hint::black_box(false) {
        extract_type_defs_portable(src, names)
    } else {
        extract_type_defs_0ass_asm(src, names)
    }
}

// 0ass : couche de shims pour les appels externes de l'assembleur.
// Chaque shim est un point d'entrée stable qui retranscrit l'appel std.

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn extract_type_defs_0ass_asm_shim_drop_vec_str(p: *mut std::vec::Vec<&str>) {
    core::ptr::drop_in_place(p);
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn extract_type_defs_0ass_asm_shim_drop_vec_string(
    p: *mut std::vec::Vec<std::string::String>,
) {
    core::ptr::drop_in_place(p);
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn extract_type_defs_0ass_asm_shim_lines_next<'a>(
    lines: &mut core::str::Lines<'a>,
) -> Option<&'a str> {
    lines.next()
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn extract_type_defs_0ass_asm_shim_panic_cannot_unwind() -> ! {
    std::process::abort()
}

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub unsafe fn extract_type_defs_0ass_asm_shim_reserve_and_handle(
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
    let required = len
        .checked_add(additional)
        .expect("0ass: capacity overflow");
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
        std::alloc::alloc(core::alloc::Layout::from_size_align_unchecked(
            new_size, align,
        ))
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

#[cfg(target_arch = "x86_64")]
#[no_mangle]
#[inline(never)]
pub fn extract_type_defs_0ass_asm_shim_split_next<'a>(
    it: &mut core::str::SplitWhitespace<'a>,
) -> Option<&'a str> {
    it.next()
}

/// Extrait les définitions pour `seeds`, puis **récursivement** celles des types
/// référencés par ces définitions (ex. `SearchOutcome` contient `Vec<Hit>` →
/// `Hit` doit être injecté aussi), jusqu'à stabilité.
pub fn extract_defs_closure(combined: &str, seeds: &[String]) -> String {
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
pub fn extract_type_defs_in_dir(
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
                let is_source = source_file.is_some_and(|sf| path == sf);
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
pub fn extract_fn_definition(src: &str, name: &str) -> Option<String> {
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
        let boundary_ok = after
            .map(|c| !(c.is_alphanumeric() || c == '_'))
            .unwrap_or(true);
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

/// Parse le stderr de rustc pour extraire le nom d'une fonction manquante.
/// Pattern : "cannot find function `X` in this scope"
pub fn extract_missing_function(stderr: &str) -> Option<String> {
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
pub fn extract_missing_modules(stderr: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in stderr.lines() {
        if let Some(start) = line.find("cannot find `") {
            let after = &line[start + "cannot find `".len()..];
            if let Some(end) = after.find('`') {
                let name = &after[..end];
                if name
                    .chars()
                    .next()
                    .map(|c| c.is_lowercase())
                    .unwrap_or(false)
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
pub fn find_module_file(dir: &Path, name: &str) -> Option<String> {
    for candidate in [
        dir.join(format!("{}.rs", name)),
        dir.join(name).join("mod.rs"),
    ] {
        if candidate.is_file() {
            if let Ok(text) = std::fs::read_to_string(&candidate) {
                return Some(text);
            }
        }
    }
    None
}

/// Cherche la définition d'une fonction nommée dans tous les fichiers .rs d'un dossier.
pub fn find_fn_definition_in_dir(dir: &Path, name: &str) -> Option<String> {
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

/// Extrait le corps assembleur d'un symbole donné depuis le texte asm.
pub fn extract_symbol_from_asm(asm: &str, symbol: &str) -> Option<String> {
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
