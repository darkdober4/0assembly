//! Compilation (cargo/rustc), extraction et génération transitive.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use zeroass_core::manifest::{Candidate, Manifest};

use super::extract::{
    collect_calls, extract_defs_closure, extract_function_asm, extract_missing_function,
    extract_missing_modules, extract_referenced_data, extract_symbol_from_asm,
    extract_type_defs_in_dir, find_fn_definition_in_dir, find_module_file, gather_local_closure,
    is_allowed_external, AsmIndex, MAX_CLOSURE_SYMBOLS,
};
use super::parse::{
    locate_function, parse_fn, referenced_type_names, sig_type_names, strip_all_portable,
};
use super::{FnSig, GenConfig, GenFn};

/// Trouve le dossier contenant `Cargo.toml` en remontant depuis un chemin donné
/// (fichier ou dossier). On part du **fichier source réellement résolu** plutôt
/// que du `project` fourni : cela reste correct même si le projet passé par
/// l'appelant diffère de la racine du manifeste (ex. dossiers imbriqués de même
/// nom).
pub fn find_cargo_root_from(path: &Path) -> Option<PathBuf> {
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
pub fn resolve_source_path(project: &Path, manifest_root: &str, file_rel: &str) -> Option<PathBuf> {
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
pub fn shim_markers() -> [String; 2] {
    [
        format!("// 0ass ({}) : shim d'extraction asm", "temporaire"),
        format!("// 0ass ({}) : shim temporaire d'extraction.", "lot"),
    ]
}

/// Vrai si `src[pos..]` commence, **en début de ligne**, par un marqueur de shim.
/// Un marqueur à l'intérieur d'une chaîne ou d'un commentaire indenté est ignoré.
pub fn shim_starts_at(src: &str, pos: usize, marker: &str) -> bool {
    let bytes = src.as_bytes();
    let at_line_start = pos == 0 || bytes.get(pos - 1) == Some(&b'\n');
    at_line_start && src[pos..].starts_with(marker)
}

/// Retire un shim d'extraction éventuellement présent (idempotent : sans shim,
/// la source est renvoyée inchangée). Seuls les marqueurs en début de ligne
/// comptent, et l'on retire les deux sauts de ligne insérés avant le shim :
/// les fins de ligne (CRLF/LF) du fichier d'origine restent à l'octet près.
pub fn strip_shim(src: &str) -> String {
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
pub fn generate_asm_via_whole_crate(
    project: &Path,
    manifest: &Manifest,
    candidate: &Candidate,
    sig: &FnSig,
    progress: Option<Arc<Mutex<Vec<String>>>>,
    strict: bool,
    cfg: &GenConfig,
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
    let outcome = build_crate_and_extract(
        &crate_root,
        &symbol,
        &candidate.fn_name,
        progress,
        strict,
        cfg,
    );
    let _ = std::fs::write(&src_path, &original);
    outcome
}

/// Arguments `cargo rustc` **communs** aux deux chemins (export en lot et
/// conversion unitaire).
///
/// Indispensable : avec des réglages différents (LTO activé d'un côté, désactivé
/// de l'autre), le code généré diffère, les monomorphisations sont fusionnées ou
/// non, et le verdict de l'export ne correspond plus à ce que fait `Assembleur`.
pub fn cargo_rustc_args(target: &[String], cfg: &GenConfig) -> Vec<String> {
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
    if let Some(cpu) = cfg.target_cpu.as_deref() {
        if cpu != "generic" {
            args.push("-C".to_string());
            args.push(format!("target-cpu={cpu}"));
        }
    }
    args
}

/// Compile chaque cible du crate (`--lib`, puis chaque `--bin`) avec
/// `--emit asm` et extrait le corps du symbole demandé.
pub fn build_crate_and_extract(
    crate_root: &Path,
    symbol: &str,
    fn_name: &str,
    progress: Option<Arc<Mutex<Vec<String>>>>,
    strict: bool,
    cfg: &GenConfig,
) -> Result<(String, String, Vec<String>)> {
    send_progress(
        progress.clone(),
        "Compilation du crate pour extraire l'assembleur (cargo rustc --emit asm)...",
    );
    let mut errors: Vec<anyhow::Error> = Vec::new();
    for target in crate_targets(crate_root) {
        match build_and_extract_once(crate_root, symbol, fn_name, &target, strict, cfg) {
            Ok(res) => return Ok(res),
            Err(e) => errors.push(e),
        }
    }
    // Une cible qui compile mais ne contient pas le symbole ne doit pas masquer
    // une vraie erreur (compilation, appels externes, extraction) d'une autre
    // cible. On préfère la première erreur significative.
    if let Some(i) = errors
        .iter()
        .position(|e| !e.to_string().contains("symbole"))
    {
        return Err(errors.swap_remove(i));
    }
    match errors.pop() {
        Some(e) => Err(e),
        None => Err(anyhow!("extraction impossible pour {symbol}")),
    }
}

pub fn build_and_extract_once(
    crate_root: &Path,
    symbol: &str,
    fn_name: &str,
    target: &[String],
    strict: bool,
    cfg: &GenConfig,
) -> Result<(String, String, Vec<String>)> {
    let args = cargo_rustc_args(target, cfg);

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
        bail!(
            "échec de la compilation du crate pour {fn_name} (cible {}) :\n{tail}",
            target.join(" ")
        );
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
            "symbole {symbol} introuvable dans l'asm du crate (cible {}, recherché sous {})",
            target.join(" "),
            target_dir.display()
        )
    })?;
    let body = extract_symbol_from_asm(asm_text, symbol).ok_or_else(|| {
        anyhow!(
            "corps assembleur introuvable pour {symbol} (cible {})",
            target.join(" ")
        )
    })?;
    finalize_asm(&index, &body, fn_name, strict)
}

/// Tronque un symbole manglé pour un message d'erreur lisible.
pub fn short_sym(s: &str) -> String {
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
pub fn finalize_asm(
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
pub fn cargo_target_dir(crate_root: &Path) -> Option<PathBuf> {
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

/// Collecte récursivement les fichiers `.s` (hors `incremental`).
pub fn collect_asm_files(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let path = e.path();
        if path.is_dir() {
            if path
                .file_name()
                .map(|n| n == "incremental")
                .unwrap_or(false)
            {
                continue;
            }
            collect_asm_files(&path, out, depth + 1);
        } else if path.extension().map(|x| x == "s").unwrap_or(false) {
            out.push(path);
        }
    }
}

/// Extrait le nom de base d'une fonction depuis sa signature.
pub fn base_name_from_sig(sig: &FnSig) -> String {
    sig.name
        .strip_suffix("_portable")
        .unwrap_or(&sig.name)
        .to_string()
}

/// Dernier identifiant d'un symbole manglé legacy (`…11starts_with` →
/// `starts_with`). Le mangling préfixe chaque composant par sa longueur, sans
/// séparateur : on cherche le dernier `<longueur><nom>` cohérent.
fn mangled_tail(sym: &str) -> Option<String> {
    let b = sym.as_bytes();
    for p in (0..b.len()).rev() {
        if !b[p].is_ascii_digit() {
            continue;
        }
        let mut q = p;
        while q > 0 && b[q - 1].is_ascii_digit() {
            q -= 1;
        }
        let Ok(len) = sym[q..=p].parse::<usize>() else {
            continue;
        };
        let name = &sym[p + 1..];
        if !name.is_empty()
            && name.len() == len
            && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Some(name.to_string());
        }
    }
    None
}

/// Construit les shims des fonctions **du projet** appelées par l'asm mais non
/// converties. Ces fonctions privées sont souvent inlinées puis éliminées : le
/// shim `#[no_mangle]` force l'émission du symbole et appelle la vraie fonction.
fn build_project_shims(
    src: &str,
    prefix: &str,
    external: &[String],
) -> Vec<(String, String, String)> {
    let lines: Vec<&str> = src.lines().collect();
    let base_name = prefix.strip_suffix("_0ass_asm").unwrap_or(prefix);
    let mut out: Vec<(String, String, String)> = Vec::new();
    for sym in external {
        let Some(tail) = mangled_tail(sym) else {
            continue;
        };
        // `mask_range_0ass_asm` → `mask_range` (le wrapper Rust correspondant).
        let base = tail.strip_suffix("_0ass_asm").unwrap_or(&tail);
        if base.is_empty() || base == base_name || base == "main" {
            continue;
        }
        let Some((start_line, end_line)) = locate_function(src, base) else {
            continue;
        };
        if start_line == 0 || end_line > lines.len() {
            continue;
        }
        let text = lines[start_line - 1..end_line].join("\n");
        let Some(sig) = parse_fn(&text) else {
            continue;
        };
        if sig.is_async || sig.is_const || sig.is_generic {
            continue;
        }
        let name = format!("{prefix}_shim_{base}");
        if out.iter().any(|(_, n, _)| n == &name) {
            continue;
        }
        let unsafe_kw = if sig.is_unsafe { "unsafe " } else { "" };
        // Les appels vers `<nom>_0ass_asm` utilisent l'ABI `extern "C"` de la
        // fonction naked. Le shim doit avoir la même ABI, sinon les slices et
        // les arguments sont mal transmis (from/to inversés, slice vide...).
        let abi_kw = if tail.ends_with("_0ass_asm") {
            "extern \"C\" "
        } else {
            ""
        };
        let allow_kw = if tail.ends_with("_0ass_asm") {
            "#[allow(improper_ctypes_definitions)]\n"
        } else {
            ""
        };
        let rendered = format!(
            "#[cfg(target_arch = \"x86_64\")]\n\
             #[no_mangle]\n\
             #[inline(never)]\n\
             {allow_kw}pub {unsafe_kw}{abi_kw}fn {name}({params}){ret} {{\n    {base}({args})\n}}\n",
            params = sig.params.join(", "),
            ret = sig.ret,
            args = sig.args.join(", "),
        );
        out.push((sym.clone(), name, rendered));
    }
    out
}

// ---------------------------------------------------------------------------
// Envoi de messages de progression
// ---------------------------------------------------------------------------

/// Envoie un message de progression si un canal est disponible.
pub fn send_progress(progress: Option<Arc<Mutex<Vec<String>>>>, msg: &str) {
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
#[allow(clippy::too_many_arguments)]
pub fn gen_entry(
    project: &Path,
    manifest: &Manifest,
    candidate: &Candidate,
    visited: &mut Vec<String>,
    out: &mut Vec<GenFn>,
    progress: Option<Arc<Mutex<Vec<String>>>>,
    strict: bool,
    cfg: &GenConfig,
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
            candidate.fn_name, candidate.file, candidate.start_line, candidate.end_line
        ),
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

    send_progress(
        progress.clone(),
        &format!("Compilation isolée de {}", candidate.fn_name),
    );

    let mut compiled_asm: Option<String> = None;
    let mut attempt = 0usize;
    // Vrai si le crate autonome `gen.rs` a dû absorber des fonctions/modules du
    // projet : son asm appelle alors des copies `gen::…` dont les symboles
    // n'existent pas dans le vrai crate. Dans ce cas, on préfère le chemin B
    // (compilation du crate entier), qui garde les vrais symboles.
    let mut injected_project = false;
    // Dossier temporaire unique par génération : deux conversions lancées en
    // parallèle (GUI, sous-agents) ne se suppriment plus mutuellement.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("0ass-asm-{}-{unique}", std::process::id()));
    loop {
        attempt += 1;
        // Trop de dépendances pour l'injection isolée : on bascule sur la
        // compilation du crate entier (traitement après la boucle).
        if attempt > 50 {
            break;
        }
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
        if let Some(cpu) = cfg.target_cpu.as_deref() {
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
                    injected_project = true;
                }
            }
        }
        for missing_mod in extract_missing_modules(&stderr) {
            if let Some(dir) = src_path.parent() {
                if let Some(mod_text) = find_module_file(dir, &missing_mod) {
                    standalone.push_str(&format!("\n\nmod {} {{\n{}\n}}\n", missing_mod, mod_text));
                    resolved = true;
                    injected_project = true;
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

    // ── Chemin A : compilation isolée réussie, sans injection projet ──
    if let Some(asm_text) = compiled_asm.filter(|_| !injected_project) {
        let body0 = extract_function_asm(&asm_text, &symbol)
            .ok_or_else(|| anyhow!("corps assembleur introuvable pour {symbol}"))?;
        let texts = [asm_text.as_str()];
        let index = AsmIndex::new(&texts);
        let (body, data, external) = finalize_asm(&index, &body0, &candidate.fn_name, strict)?;
        let calls = collect_calls(&body0);
        let project_shims = build_project_shims(&src, &symbol, &external);
        let entry = GenFn {
            fn_name: base_name.clone(),
            symbol: symbol.clone(),
            body: body.clone(),
            data,
            external,
            project_shims,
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
                    gen_entry(
                        project,
                        manifest,
                        &sub,
                        visited,
                        out,
                        progress.clone(),
                        strict,
                        cfg,
                    )?;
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
        cfg,
    )?;
    let calls = collect_calls(&body);
    let symbol = format!("{}_0ass_asm", base_name);
    let project_shims = build_project_shims(&src, &symbol, &external);
    let entry = GenFn {
        fn_name: base_name.clone(),
        symbol,
        body: body.clone(),
        data,
        external,
        project_shims,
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
                gen_entry(
                    project,
                    manifest,
                    &sub,
                    visited,
                    out,
                    progress.clone(),
                    strict,
                    cfg,
                )?;
            }
        }
    }
    send_progress(progress.clone(), &format!("✓ {} généré", candidate.fn_name));
    Ok(entry)
}

/// Compile le crate **en linkant réellement** les cibles de test.
///
/// `cargo build` ne suffit pas : pour un crate bibliothèque, il produit une
/// `.rlib` sans édition de liens, donc un symbole manquant (appel externe non
/// résolu, fonction privée éliminée…) passe inaperçu. `cargo test --no-run`
/// linke le harness de test (et les binaires), ce qui vérifie vraiment les
/// références de l'assembleur.
pub fn verify_link(crate_root: &Path) -> Result<()> {
    let out = std::process::Command::new("cargo")
        .args(["test", "--no-run"])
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
    let tail: Vec<&str> = err.lines().rev().take(20).collect();
    let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
    bail!("cargo test --no-run :\n{tail}")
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

/// Cibles compilables d'un crate, d'après `cargo metadata`.
///
/// `--bins` échoue si le crate n'a aucun binaire (« target filter `bins`
/// specified, but no targets matched »), et `cargo rustc` refuse les arguments
/// `rustc` s'ils visent plusieurs cibles : on énumère donc précisément
/// `--lib`, puis `--bin <nom>` pour chaque binaire.
pub fn crate_targets(crate_root: &Path) -> Vec<Vec<String>> {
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
            // Cible conditionnelle (`required-features = ["gateway"]`) : sans
            // demander la feature, Cargo refuse la compilation
            // (« target ... requires the features »). 0ass ne doit pas
            // l'imposer : on ignore ces cibles optionnelles.
            let required = t["required-features"]
                .as_array()
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            if required {
                continue;
            }
            let kinds: Vec<&str> = t["kind"]
                .as_array()
                .map(|a| a.iter().filter_map(|k| k.as_str()).collect())
                .unwrap_or_default();
            let name = t["name"].as_str().unwrap_or("");
            if kinds.iter().any(|k| k.starts_with("lib")) {
                targets.push(vec!["--lib".to_string()]);
            } else if kinds.contains(&"bin") && !name.is_empty() {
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
pub fn build_crate_asm(crate_root: &Path, cfg: &GenConfig) -> Result<(), String> {
    let mut last: Option<String> = None;
    for target in crate_targets(crate_root) {
        let args = cargo_rustc_args(&target, cfg);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mangled_tail_parses_legacy_length_prefixes() {
        assert_eq!(
            mangled_tail("_RNvNtCsaMsNkGryjXS_12zeroass_core4scan11starts_with").as_deref(),
            Some("starts_with")
        );
        assert_eq!(
            mangled_tail("_RNvNtCsaMsNkGryjXS_12zeroass_core4scan19mask_range_0ass_asm").as_deref(),
            Some("mask_range_0ass_asm")
        );
        assert_eq!(
            mangled_tail("_RNvNtNtCshMZDxP1FGp6_4core3str4iter8Iterator4next").as_deref(),
            Some("next")
        );
    }

    #[test]
    fn project_shims_call_the_real_helper() {
        let src = "fn foo(a: u32) -> u32 { a }\n\nfn helper(x: u32) -> u32 { x + 1 }\n";
        let external = vec!["_RNvNtCsaMsNkGryjXS_12zeroass_core6module6helper".to_string()];
        let shims = build_project_shims(src, "foo_0ass_asm", &external);
        assert_eq!(shims.len(), 1, "{shims:?}");
        assert!(shims[0].1.ends_with("_shim_helper"), "{shims:?}");
        assert!(shims[0].2.contains("helper(x)"), "{shims:?}");
    }

    #[test]
    fn project_shims_skip_the_converted_function_itself() {
        let src = "fn foo(a: u32) -> u32 { a }\n";
        let external = vec!["_RNvNtCsaMsNkGryjXS_12zeroass_core6module3foo".to_string()];
        let shims = build_project_shims(src, "foo_0ass_asm", &external);
        assert!(shims.is_empty(), "{shims:?}");
    }

    #[test]
    fn gated_bin_targets_are_skipped() {
        let dir = std::env::temp_dir().join(format!("0ass-targets-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(dir.join("src/gw.rs"), "fn main() {}\n").unwrap();
        std::fs::write(
            dir.join("Cargo.toml"),
            r#"[package]
name = "tmp_targets"
version = "0.1.0"
edition = "2021"

[[bin]]
name = "ok"
path = "src/main.rs"

[[bin]]
name = "gw"
path = "src/gw.rs"
required-features = ["gateway"]

[features]
gateway = []
"#,
        )
        .unwrap();
        let targets = crate_targets(&dir);
        let ok = vec!["--bin".to_string(), "ok".to_string()];
        let gw = vec!["--bin".to_string(), "gw".to_string()];
        assert!(targets.contains(&ok), "{targets:?}");
        assert!(
            !targets.contains(&gw),
            "cible conditionnelle non ignorée : {targets:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
