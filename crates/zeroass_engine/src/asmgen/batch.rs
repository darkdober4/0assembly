//! Export en lot : une seule compilation pour tous les candidats.

use std::path::{Path, PathBuf};

use anyhow::Result;
use zeroass_core::profile::ProjectProfile;

use super::build::{
    build_crate_asm, cargo_target_dir, collect_asm_files, find_cargo_root_from,
    resolve_source_path, send_progress, strip_shim,
};
use super::extract::{
    extract_referenced_data, extract_symbol_from_asm, gather_local_closure, is_allowed_external,
    AsmIndex,
};
use super::parse::{impl_or_trait_spans, locate_function_full, parse_fn, strip_all_portable};
use super::rewrite::build_replacement;
use super::{progress_messages, FnSig, GenConfig, GenFn};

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

pub fn batch_symbol(id: &str) -> String {
    format!("_0assx_{id}")
}

/// Écrit les artefacts d'un candidat (asm, remplacement, note) et renvoie son
/// autonomie.
#[allow(clippy::too_many_arguments)]
pub fn write_one(
    asm_dir: &Path,
    base: &str,
    arch: &str,
    sig: &FnSig,
    body: String,
    data: String,
    external: Vec<String>,
    full: bool,
    cfg: &GenConfig,
) -> Result<AutonomyInfo> {
    let symbol = format!("{base}_0ass_asm");
    let entry = GenFn {
        fn_name: base.to_string(),
        symbol,
        body: body.clone(),
        data: data.clone(),
        external: external.clone(),
        project_shims: Vec::new(),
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
            build_replacement(&entry, arch, cfg),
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
pub struct BatchItem {
    pub id: String,
    pub name: String,
    pub file: PathBuf,
    pub sig: FnSig,
    pub shim: String,
    /// Offset d'insertion du shim (juste après la fonction, même module).
    pub insert: usize,
}

/// Injecte les shims, compile, puis restaure **toujours** les fichiers.
pub fn try_batch_build(
    root: &Path,
    items: &[&BatchItem],
    originals: &std::collections::BTreeMap<PathBuf, String>,
    cfg: &GenConfig,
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
    let result = build_crate_asm(root, cfg);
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
pub fn culprit_from_error(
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
        let parts: Vec<&str> = rest.rsplitn(3, ':').collect();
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
#[allow(clippy::too_many_arguments)]
pub fn batch_extract(
    root: &Path,
    items: &[&BatchItem],
    asm_dir: &Path,
    report_dir: &Path,
    arch: &str,
    full: bool,
    info: &mut std::collections::BTreeMap<String, AutonomyInfo>,
    processed: &mut usize,
    total: usize,
    cfg: &GenConfig,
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
                    match write_one(
                        asm_dir, &it.name, arch, &it.sig, code, data, external, full, cfg,
                    ) {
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
pub fn short_error(text: &str) -> String {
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
        picked = text
            .lines()
            .map(|l| l.trim())
            .filter(|l| !l.is_empty())
            .take(2)
            .collect();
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
pub fn persist_autonomy(
    report_dir: &Path,
    info: &std::collections::BTreeMap<String, AutonomyInfo>,
) {
    if let Ok(text) = serde_json::to_string_pretty(info) {
        let _ = std::fs::write(report_dir.join("autonomy.json"), text);
    }
}

/// Bissection : isole les shims qui empêchent la compilation.
///
/// Renvoie `(lot sain, [(id, raison)])`. Le dernier build effectué peut être un
/// sous-ensemble : l'appelant doit **reconstruire** le lot sain avant d'extraire
/// (les fichiers `.s` sont écrasés à chaque compilation).
pub fn bisect_good<'a>(
    root: &Path,
    items: &[&'a BatchItem],
    originals: &std::collections::BTreeMap<PathBuf, String>,
    cfg: &GenConfig,
) -> (Vec<&'a BatchItem>, Vec<(String, String)>) {
    let mut good: Vec<&BatchItem> = Vec::new();
    let mut bad: Vec<(String, String)> = Vec::new();
    let mut stack: Vec<Vec<&BatchItem>> = vec![items.to_vec()];
    while let Some(set) = stack.pop() {
        if set.is_empty() {
            continue;
        }
        match try_batch_build(root, &set, originals, cfg) {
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
    let cfg = GenConfig::from_profile(&profile);
    let full_export = profile.asm.full_export;

    // Regroupement par crate.
    let mut groups: BTreeMap<PathBuf, Vec<BatchItem>> = BTreeMap::new();
    let mut info: BTreeMap<String, AutonomyInfo> = BTreeMap::new();

    for cand in &manifest.candidates {
        let base = strip_all_portable(&cand.fn_name);
        let Some(src_path) = resolve_source_path(project, &manifest.project.root, &cand.file)
        else {
            info.insert(
                cand.id.clone(),
                AutonomyInfo::no("fichier source introuvable"),
            );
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
            info.insert(cand.id.clone(), AutonomyInfo::no("déjà convertie"));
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
            info.insert(cand.id.clone(), AutonomyInfo::no("async/const/générique"));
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
            match try_batch_build(&root, &remaining, &originals, &cfg) {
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
                    let (good, more_bad) = bisect_good(&root, &remaining, &originals, &cfg);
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
                try_batch_build(&root, &remaining, &originals, &cfg)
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
                    &cfg,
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
