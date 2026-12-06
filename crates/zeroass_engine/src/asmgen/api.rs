//! API publique : génération unitaire et export non destructif.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context, Result};
use zeroass_core::manifest::Manifest;
use zeroass_core::profile::ProjectProfile;

use super::build::{find_cargo_root_from, gen_entry, resolve_source_path, strip_shim, verify_link};
use super::parse::{check_candidate, locate_function, normalize_source, strip_all_portable};
use super::rewrite::{build_replacement, rewrite_all};
use super::{AsmOutcome, GenConfig, GenFn};

pub fn generate(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, false, true)
}

pub fn apply_to_source(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, true, true)
}

/// Export **non destructif** : écrit l'assembleur de référence, le remplacement
/// Rust prêt à coller et une note, sans jamais modifier la source du projet.
/// Fonctionne même pour les fonctions non autonomes (exportées alors comme
/// référence, avec la liste des symboles externes manquants).
pub fn export_artifacts(project: &Path, report_dir: &Path, id: &str) -> Result<AsmOutcome> {
    generate_inner(project, report_dir, id, false, false)
}

pub fn generate_inner(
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
    let cfg = GenConfig::from_profile(&profile);
    // Repli conservé : on accepte des appels externes (le repli les garde dans
    // le binaire) et on vérifie le lien après écriture.
    let allow_external = cfg.keep_fallback;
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
    // Un shim d'extraction laissé par une exécution interrompue (arrêt brutal,
    // plantage) ne doit pas être pris pour une conversion : on le retire avant
    // l'analyse. Sans cela, « Mesurer » refuse la fonction comme « déjà
    // convertie ».
    let src = strip_shim(&src);

    let base_name = strip_all_portable(&candidate.fn_name);

    // Déjà convertie ? La fonction existe alors sous `<nom>_0ass_asm`.
    if already_converted(&src, &base_name) {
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
        &cfg,
    )?;

    let modified = rewrite_all(&src_norm, &entries, &arch, &cfg);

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
        let snippet = build_replacement(&top, &arch, &cfg);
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
        format!(
            "export non destructif de {} ({}) : autonome",
            candidate.fn_name, arch
        )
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

/// Vrai si la source contient une **vraie** conversion 0ass.
///
/// Le shim temporaire d'extraction porte lui aussi le suffixe `_0ass_asm` :
/// il doit être retiré avant cet appel (voir `strip_shim`), sinon une
/// extraction interrompue est confondue avec une conversion existante.
fn already_converted(src: &str, base_name: &str) -> bool {
    src.contains(&format!("fn {base_name}_0ass_asm"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leftover_extraction_shim_is_not_a_conversion() {
        // Le marqueur est dans une chaîne sur une seule ligne : `strip_shim`
        // ne doit traiter que les marqueurs en début de ligne.
        let src = "fn f() {}\n\n\n// 0ass (temporaire) : shim d'extraction asm, retiré après compilation.\n#[no_mangle]\npub extern \"C\" fn f_0ass_asm() {}\n";
        let cleaned = strip_shim(src);
        assert_eq!(cleaned, "fn f() {}\n");
        assert!(!already_converted(&cleaned, "f"));
    }

    #[test]
    fn real_conversion_is_still_detected() {
        let src = "fn f_0ass_asm() {}\n";
        assert!(already_converted(src, "f"));
    }
}
