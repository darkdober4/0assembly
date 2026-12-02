//! Mesure A/B d'une fonction convertie.
//!
//! Protocole : construire, mesurer la base, appliquer la conversion, construire,
//! vérifier (`[verify]`), mesurer à nouveau, comparer. La conversion n'est
//! **conservée** que si le build et les vérifications passent et si le gain
//! dépasse le bruit ; sinon la source est restaurée.

use std::path::Path;
use std::time::Instant;

use anyhow::{bail, Context, Result};

use zeroass_core::manifest::Measurement;
use zeroass_core::profile::ProjectProfile;

use crate::runner::{self, CommandSpec};
use crate::stats::compare;

/// Résultat d'une mesure.
#[derive(Debug, Clone)]
pub struct MeasureOutcome {
    /// Mesure calculée.
    pub measurement: Measurement,
    /// La conversion a-t-elle été conservée (gain significatif et vérifié) ?
    pub kept: bool,
    /// Explication lisible.
    pub message: String,
}

/// Mesure une conversion candidate.
pub fn measure_candidate(project: &Path, report_dir: &Path, id: &str) -> Result<MeasureOutcome> {
    let manifest = crate::campaign::load_manifest(report_dir)?;
    if !manifest.candidates.iter().any(|c| c.id == id) {
        bail!("candidat {id} introuvable dans le manifeste");
    }

    let profile = ProjectProfile::load_or_default(project);
    let run_cmd = profile.run.command.trim().to_string();
    if run_cmd.is_empty() {
        bail!(
            "projet non mesurable : renseigne [run].command dans 0ass.toml \
             (la plus petite charge qui exerce la fonction visée)"
        );
    }
    let build_cmd = if profile.build.command.trim().is_empty() {
        "cargo build --release".to_string()
    } else {
        profile.build.command.clone()
    };
    let warmup = profile.run.warmup;
    let runs = profile.run.runs.max(10);

    let src_path = crate::asmgen::resolve_source_for(project, report_dir, id)?;
    let original = std::fs::read_to_string(&src_path)
        .with_context(|| format!("lecture de {}", src_path.display()))?;

    // 1. Base : construire et mesurer.
    build(project, &build_cmd)?;
    let before = runner::measure(&CommandSpec::new(&run_cmd, project), warmup, runs)?;

    // 2. Appliquer la conversion (écrit la source).
    crate::asmgen::apply_to_source(project, report_dir, id)?;

    // 3. Construire + vérifier. En cas d'échec : restaurer.
    if let Err(e) = build(project, &build_cmd) {
        let _ = std::fs::write(&src_path, &original);
        bail!("conversion rejetée (build en échec), source restaurée : {e}");
    }
    if let Err(e) = verify(&profile, project) {
        let _ = std::fs::write(&src_path, &original);
        let _ = build(project, &build_cmd);
        bail!("conversion rejetée (vérifications en échec), source restaurée : {e}");
    }

    // 4. Mesurer après.
    let after = runner::measure(&CommandSpec::new(&run_cmd, project), warmup, runs)?;
    let cmp = compare(&before, &after);

    let measurement = Measurement {
        local_gain_pct: cmp.local_gain_pct,
        // Impact global estimé : part runtime inconnue ⇒ même valeur locale.
        global_gain_pct: cmp.local_gain_pct,
        before_ms: cmp.before_ms,
        after_ms: cmp.after_ms,
        n: cmp.n as u32,
        mad_pct: cmp.mad_pct,
        mde_pct: cmp.mde_pct,
        regressions: Vec::new(),
    };

    // 5. Décision : on ne garde que si c'est fiable et significatif.
    let reliable = cmp.mad_pct <= 5.0;
    let kept = reliable && cmp.significant && cmp.local_gain_pct > 0.0;
    let message = if !reliable {
        let _ = std::fs::write(&src_path, &original);
        let _ = build(project, &build_cmd);
        format!(
            "mesure NON FIABLE (bruit {:.1} % > 5 %) : source restaurée",
            cmp.mad_pct
        )
    } else if !cmp.significant {
        let _ = std::fs::write(&src_path, &original);
        let _ = build(project, &build_cmd);
        format!(
            "gain {:+.1} % sous le seuil détectable (MDE {:.1} %) : source restaurée",
            cmp.local_gain_pct, cmp.mde_pct
        )
    } else if cmp.local_gain_pct <= 0.0 {
        let _ = std::fs::write(&src_path, &original);
        let _ = build(project, &build_cmd);
        format!(
            "régression {:+.1} % : source restaurée",
            cmp.local_gain_pct
        )
    } else {
        format!(
            "gain {:+.1} % ({:.2} → {:.2} ms, n={}, bruit {:.1} %) : conversion conservée",
            cmp.local_gain_pct, cmp.before_ms, cmp.after_ms, cmp.n, cmp.mad_pct
        )
    };

    // 6. Consigner dans le manifeste.
    persist_measurement(report_dir, id, &measurement)?;

    Ok(MeasureOutcome {
        measurement,
        kept,
        message,
    })
}

/// Construit le projet ; renvoie une erreur si la commande échoue.
fn build(project: &Path, command: &str) -> Result<()> {
    let start = Instant::now();
    let (code, text) = CommandSpec::new(command, project).run()?;
    if code != 0 {
        let tail: Vec<&str> = text.lines().rev().take(10).collect();
        let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        bail!(
            "commande de build en échec (code {code}, {:.1} s) :\n{tail}",
            start.elapsed().as_secs_f64()
        );
    }
    Ok(())
}

/// Exécute les vérifications `[verify]` du profil.
fn verify(profile: &ProjectProfile, project: &Path) -> Result<()> {
    for cmd in profile.verify.check.iter().chain(profile.verify.test.iter()) {
        let (code, text) = CommandSpec::new(cmd, project).run()?;
        if code != 0 {
            let tail: Vec<&str> = text.lines().rev().take(8).collect();
            let tail = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
            bail!("`{cmd}` a échoué (code {code}) :\n{tail}");
        }
    }
    Ok(())
}

/// Écrit la mesure dans le manifeste et régénère le résumé.
fn persist_measurement(report_dir: &Path, id: &str, m: &Measurement) -> Result<()> {
    let mut manifest = crate::campaign::load_manifest(report_dir)?;
    if let Some(c) = manifest.candidates.iter_mut().find(|c| c.id == id) {
        c.measurement = Some(m.clone());
    }
    std::fs::write(report_dir.join("manifest.json"), manifest.to_json())?;
    let md = zeroass_core::summary::summary(&manifest);
    std::fs::write(report_dir.join("summary.md"), md)?;
    Ok(())
}
