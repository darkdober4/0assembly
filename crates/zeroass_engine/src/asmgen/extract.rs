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

pub fn is_label_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.'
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
