//! Mesure A/B d'une fonction convertie.
//!
//! Protocole : construire, mesurer la base, appliquer la conversion, construire,
//! vérifier (`[verify]`), mesurer à nouveau, comparer. La conversion n'est
//! **conservée** que si le build et les vérifications passent et si le gain
//! dépasse le bruit ; sinon la source est restaurée.

use std::path::Path;
use std::time::Instant;

use anyhow::{bail, Context, Result};

use zeroass_core::manifest::{Measurement, Status};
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
    let Some(candidate) = manifest.candidates.iter().find(|c| c.id == id) else {
        bail!("candidat {id} introuvable dans le manifeste");
    };
    let runtime_share = candidate.runtime_share_pct;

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
    let original = crate::asmgen::strip_shim(
        &std::fs::read_to_string(&src_path)
            .with_context(|| format!("lecture de {}", src_path.display()))?,
    );
    // Un shim d'extraction résiduel (arrêt brutal) est retiré du disque : le
    // build de référence doit mesurer la vraie fonction, pas un shim mort.
    std::fs::write(&src_path, &original)
        .with_context(|| format!("écriture de {}", src_path.display()))?;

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
        // Impact global = gain local × part de runtime, seulement si la part
        // est connue (profilage) ; sinon on ne prétend rien.
        global_gain_pct: runtime_share.map(|s| cmp.local_gain_pct * s / 100.0),
        before_ms: cmp.before_ms,
        after_ms: cmp.after_ms,
        n: cmp.n as u32,
        mad_pct: cmp.mad_pct,
        mde_pct: cmp.mde_pct,
        regressions: Vec::new(),
    };

    // 5. Décision : on ne garde que si c'est fiable et significatif.
    let reliable = cmp.mad_pct <= 5.0;
    let min_global = profile.asm.min_global_gain_pct;
    let below_global = below_min_global(measurement.global_gain_pct, min_global);
    let kept = reliable && cmp.significant && cmp.local_gain_pct > 0.0 && !below_global;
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
        format!("régression {:+.1} % : source restaurée", cmp.local_gain_pct)
    } else if below_global {
        let _ = std::fs::write(&src_path, &original);
        let _ = build(project, &build_cmd);
        format!(
            "gain global estimé {:+.2} % < seuil {:.2} % : source restaurée",
            measurement.global_gain_pct.unwrap_or(0.0),
            min_global.unwrap_or(0.0)
        )
    } else {
        format!(
            "gain {:+.1} % ({:.2} → {:.2} ms, n={}, bruit {:.1} %) : conversion conservée",
            cmp.local_gain_pct, cmp.before_ms, cmp.after_ms, cmp.n, cmp.mad_pct
        )
    };

    // 6. Consigner dans le manifeste : statut et compatibilité suivent la décision.
    let status = if kept {
        Status::Applied
    } else {
        Status::Rejected
    };
    persist_measurement(report_dir, id, &measurement, status, &message)?;

    Ok(MeasureOutcome {
        measurement,
        kept,
        message,
    })
}

/// Vrai si l'impact global mesuré est sous le seuil configuré.
///
/// Le seuil ne s'applique que si la part de runtime est connue : sans elle,
/// `global_gain_pct` vaut `None` et on ne refuse pas la conversion.
fn below_min_global(global: Option<f64>, min: Option<f64>) -> bool {
    matches!((global, min), (Some(g), Some(m)) if g < m)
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
    for cmd in profile
        .verify
        .check
        .iter()
        .chain(profile.verify.test.iter())
    {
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
fn persist_measurement(
    report_dir: &Path,
    id: &str,
    m: &Measurement,
    status: Status,
    reason: &str,
) -> Result<()> {
    let mut manifest = crate::campaign::load_manifest(report_dir)?;
    if let Some(c) = manifest.candidates.iter_mut().find(|c| c.id == id) {
        c.measurement = Some(m.clone());
        c.status = status;
        c.compatibility.compatible = status == Status::Applied;
        c.compatibility.fallback_present = status == Status::Applied;
        c.compatibility.reason = if status == Status::Applied {
            None
        } else {
            Some(reason.to_string())
        };
    }
    std::fs::write(report_dir.join("manifest.json"), manifest.to_json())?;
    let md = zeroass_core::summary::summary(&manifest);
    std::fs::write(report_dir.join("summary.md"), md)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroass_core::manifest::{
        Candidate, Compatibility, Manifest, ManifestProject, Risk, RiskLevel, TargetInfo,
        TargetSupport,
    };
    use zeroass_core::scan::Confidence;

    fn sample_manifest() -> Manifest {
        let mut m = Manifest::new(
            ManifestProject {
                root: ".".into(),
                name: "demo".into(),
                kind: "rust".into(),
                profile: None,
            },
            TargetInfo {
                os: "windows".into(),
                arch: "x86_64".into(),
                rustc: None,
                profile: "release".into(),
            },
        );
        m.candidates.push(Candidate {
            id: "A1".into(),
            file: "src/a.rs".into(),
            fn_name: "f".into(),
            lang: "rust".into(),
            start_line: 1,
            end_line: 2,
            runtime_share_pct: Some(20.0),
            hotness_estimate: 50.0,
            detected: Vec::new(),
            strategy: "bounds_elimination".into(),
            strategy_reason: String::new(),
            targets: Vec::new(),
            measurement: None,
            risk: Risk {
                ub: RiskLevel::Low,
                portability: TargetSupport::Portable,
                review_required: true,
            },
            compatibility: Compatibility::default(),
            status: Status::Review,
            confidence: Confidence::Low,
        });
        m
    }

    fn sample_measurement() -> Measurement {
        Measurement {
            local_gain_pct: 12.5,
            global_gain_pct: Some(2.5),
            before_ms: 10.0,
            after_ms: 8.75,
            n: 30,
            mad_pct: 1.0,
            mde_pct: 0.5,
            regressions: Vec::new(),
        }
    }

    #[test]
    fn global_threshold_rejects_small_impact() {
        assert!(below_min_global(Some(0.4), Some(1.0)));
        assert!(!below_min_global(Some(2.0), Some(1.0)));
        // Sans part runtime connue, on ne refuse jamais.
        assert!(!below_min_global(None, Some(1.0)));
        // Seuil à 0 : désactivé.
        assert!(!below_min_global(Some(0.0), Some(0.0)));
    }

    #[test]
    fn persist_measurement_updates_status_and_compatibility() {
        let dir = std::env::temp_dir().join(format!("0ass-measure-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("manifest.json"), sample_manifest().to_json()).unwrap();

        persist_measurement(&dir, "A1", &sample_measurement(), Status::Applied, "ok").unwrap();
        let back = crate::campaign::load_manifest(&dir).unwrap();
        let c = &back.candidates[0];
        assert_eq!(c.status, Status::Applied);
        assert!(c.compatibility.compatible);
        assert!(c.compatibility.fallback_present);
        assert!(c.compatibility.reason.is_none());

        // Rejet : la source a été restaurée, la compatibilité redevient négative.
        persist_measurement(
            &dir,
            "A1",
            &sample_measurement(),
            Status::Rejected,
            "gain sous le seuil",
        )
        .unwrap();
        let back = crate::campaign::load_manifest(&dir).unwrap();
        let c = &back.candidates[0];
        assert_eq!(c.status, Status::Rejected);
        assert!(!c.compatibility.compatible);
        assert_eq!(
            c.compatibility.reason.as_deref(),
            Some("gain sous le seuil")
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
