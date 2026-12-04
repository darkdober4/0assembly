//! Analyse du source Rust : signatures, bornes de fonctions, validation.

use anyhow::{anyhow, bail, Result};
use zeroass_core::manifest::Candidate;

use super::FnSig;

// ---------------------------------------------------------------------------
// Analyse de la signature
// ---------------------------------------------------------------------------

/// Analyse `fn nom(params) -> ret { body }`.
pub fn parse_fn(text: &str) -> Option<FnSig> {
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
pub fn split_top_level(s: &str, sep: char) -> Vec<String> {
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
pub fn matching_paren(s: &str, open: usize) -> Option<usize> {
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

// ---------------------------------------------------------------------------
// Normalisation et check de sécurité
// ---------------------------------------------------------------------------

/// Retire récursivement les suffixes `_portable` d'un nom de fonction.
pub fn strip_all_portable(name: &str) -> String {
    let mut n = name.to_string();
    while let Some(stripped) = n.strip_suffix("_portable") {
        n = stripped.to_string();
    }
    n
}

/// Normalise le source : les fonctions déjà renommées (`fn <base>_portable…`)
/// redeviennent `fn <base>`.
pub fn normalize_source(src: &str, base_name: &str) -> String {
    let needle = format!("fn {base_name}");
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if let Some(rel) = src[i..].find(&needle) {
            let abs = i + rel;
            let after = src[abs + needle.len()..].chars().next();
            let boundary_ok = after
                .map(|c| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(true);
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
                // Identifiant plus long (`foo` vs `foo_in_dir`) : ne pas le
                // renommer, mais **conserver tout le texte** jusqu'à la fin du
                // motif. Sans `src[i..abs]`, on perdait le corps de la fonction
                // précédente (d'où l'accolade orpheline lors de la conversion).
                out.push_str(&src[i..abs + needle.len()]);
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
        bail!("nom de fonction inattendu : {} != {}", base_cand, base_sig);
    }

    Ok(())
}

/// Noms de types (CamelCase) directement présents dans la signature (params + retour),
/// sans ceux découverts dans le corps. Servent à prioriser le bon fichier source.
pub fn sig_type_names(sig: &FnSig) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        for tok in s.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            let upper = !tok.is_empty()
                && tok
                    .chars()
                    .next()
                    .map(|c| c.is_uppercase())
                    .unwrap_or(false);
            if tok.len() >= 2
                && upper
                && !RUST_KEYWORDS.contains(&tok)
                && !out.iter().any(|x: &String| x == tok)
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
pub fn referenced_type_names(sig: &FnSig) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |s: &str| {
        for tok in s.split(|c: char| !(c.is_alphanumeric() || c == '_')) {
            let t = tok;
            let upper = !t.is_empty()
                && t.chars()
                    .next()
                    .map(|c: char| c.is_uppercase())
                    .unwrap_or(false);
            if t.len() >= 2
                && upper
                && !RUST_KEYWORDS.contains(&t)
                && !out.iter().any(|x: &String| x == t)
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

pub const RUST_KEYWORDS: &[&str] = &[
    "as", "break", "const", "continue", "crate", "else", "enum", "extern", "false", "fn", "for",
    "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut", "pub", "ref", "return",
    "self", "Self", "static", "struct", "super", "trait", "true", "type", "unsafe", "use", "where",
    "while", "union", "abstract", "become", "box", "do", "final", "macro", "override", "priv",
    "typeof", "unsized", "virtual", "yield",
];

// ---------------------------------------------------------------------------
// Renommage et wrapper
// ---------------------------------------------------------------------------

/// Renomme `fn <name>` en `fn <name>_portable` (repli).
#[allow(dead_code)]
pub fn rename_fn(src: &str, name: &str) -> String {
    let needle = format!("fn {name}");
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if let Some(rel) = src[i..].find(&needle) {
            let abs = i + rel;
            let after = src[abs + needle.len()..].chars().next();
            let boundary_ok = after
                .map(|c| !(c.is_alphanumeric() || c == '_'))
                .unwrap_or(true);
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

/// Décalage (octet) du début de la ligne `line0` (0-based).
pub fn line_start(src: &str, line0: usize) -> usize {
    if line0 == 0 {
        return 0;
    }
    memchr::memchr_iter(b'\n', src.as_bytes())
        .nth(line0 - 1)
        .map(|p| p + 1)
        .unwrap_or(src.len())
}

pub fn is_rewritable(_fn_name: &str, start_line: usize, end_line: usize, src: &str) -> bool {
    let starts = line_starts(src);
    is_rewritable_indexed(_fn_name, start_line, end_line, src, &starts)
}

/// Débuts de ligne (octets) d'un source. `line_starts[0] = 0` ; le décalage
/// de la ligne `i` est `line_starts[i]`.
pub fn line_starts(src: &str) -> Vec<usize> {
    let mut starts = Vec::with_capacity(src.len() / 32 + 1);
    starts.push(0);
    for p in memchr::memchr_iter(b'\n', src.as_bytes()) {
        starts.push(p + 1);
    }
    starts
}

/// Comme [`is_rewritable`], mais avec un index de lignes pré-calculé : ne
/// rescane pas tout le fichier pour chaque candidat.
pub fn is_rewritable_indexed(
    _fn_name: &str,
    start_line: usize,
    end_line: usize,
    src: &str,
    starts: &[usize],
) -> bool {
    let start0 = start_line.saturating_sub(1);
    let Some(&start) = starts.get(start0) else {
        return false;
    };
    if is_test_fn_at(src, starts, start0) {
        return false;
    }
    let end = starts.get(end_line).copied().unwrap_or(src.len());
    if end < start {
        return false;
    }
    parse_fn(&src[start..end])
        .map(|sig| !sig.is_async && !sig.is_const && !sig.is_generic)
        .unwrap_or(false)
}

fn line_at<'a>(src: &'a str, starts: &[usize], i: usize) -> &'a str {
    let start = starts[i];
    let end = starts
        .get(i + 1)
        .copied()
        .map(|p| p.saturating_sub(1))
        .unwrap_or(src.len());
    &src[start..end]
}

/// Même logique que [`is_test_fn`], sans `Vec<&str>` de tout le fichier.
fn is_test_fn_at(src: &str, starts: &[usize], start: usize) -> bool {
    let mut i = start;
    while i > 0 {
        i -= 1;
        let t = line_at(src, starts, i).trim();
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

/// Détecte une fonction de test via ses attributs (`#[test]`, `#[cfg(test)]`,
/// `#[tokio::test]`…) placés juste avant la définition.
pub fn is_test_fn(lines: &[&str], start: usize) -> bool {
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
pub fn locate_function(src: &str, name: &str) -> Option<(usize, usize)> {
    let (start, end, _) = locate_function_full(src, name)?;
    Some((start, end))
}

/// Comme [`locate_function`], mais renvoie aussi l'offset (octet) **juste après**
/// l'accolade fermante : c'est là qu'on insère un shim pour rester dans le même
/// module (et donc garder `use`, types et helpers en portée).
pub fn locate_function_full(src: &str, name: &str) -> Option<(usize, usize, usize)> {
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

/// Blocs `impl` / `trait` d'une source (bornes de lignes 1-based, incluses).
pub fn impl_or_trait_spans(src: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut line_starts = vec![0usize];
    for (i, b) in src.as_bytes().iter().enumerate() {
        if *b == b'\n' {
            line_starts.push(i + 1);
        }
    }
    for (ln, &start) in line_starts.iter().enumerate() {
        let end = src[start..]
            .find('\n')
            .map(|p| start + p)
            .unwrap_or(src.len());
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_source_preserves_text_before_longer_name() {
        let src = "fn foo() { let a = 1; }\n\nfn foo_in_dir() { let b = 2; }\n";
        let out = normalize_source(src, "foo");
        assert!(
            out.contains("let a = 1;"),
            "le corps de `foo` a ete perdu :\n{out}"
        );
        assert!(
            out.contains("fn foo_in_dir"),
            "la fonction suivante a ete perdue :\n{out}"
        );
        assert_eq!(
            out.matches('\n').count(),
            src.matches('\n').count(),
            "le nombre de lignes doit rester inchange :\n{out}"
        );
    }
}
