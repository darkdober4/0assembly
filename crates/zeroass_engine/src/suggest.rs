//! Suggestion heuristique de cible de réécriture.
//!
//! Aucun appel à un modèle de langage : on classe les candidats en attente de
//! revue par **impact global attendu** (gain local × part de runtime) quand une
//! mesure existe, sinon par **potentiel** (part de runtime ou indice statique).
//! La décision finale reste portée par l'humain via le bouton « Assembleur ».
//!
//! Une optimisation non mesurée n'est pas une optimisation : sans mesure, la
//! suggestion ne fabrique pas de pourcentage de gain. Elle indique la fourchette
//! de la stratégie et renvoie vers « Mesurer ».

use zeroass_core::manifest::{Candidate, Status};

/// Suggestion de réécriture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Candidat suggéré (identifiant), si pertinent.
    pub candidate_id: Option<String>,
    /// Stratégie suggérée.
    pub strategy: Option<String>,
    /// Raison de la suggestion.
    pub rationale: String,
}

/// Choisit le candidat en attente de revue au plus fort impact estimé.
pub fn suggest(candidates: &[Candidate]) -> Suggestion {
    let pending: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.status == Status::Review)
        .collect();
    if let Some(best) = pending.iter().max_by(|a, b| {
        expected_global_gain(a)
            .partial_cmp(&expected_global_gain(b))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.hotness_estimate
                    .partial_cmp(&b.hotness_estimate)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    }) {
        return Suggestion {
            candidate_id: Some(best.id.clone()),
            strategy: Some(best.strategy.clone()),
            rationale: rationale(best),
        };
    }
    Suggestion {
        candidate_id: None,
        strategy: None,
        rationale: "Heuristique : aucun candidat en attente de revue".to_string(),
    }
}

/// Texte affiché par l'interface.
fn rationale(c: &Candidate) -> String {
    let share = share_pct(c);
    let (share_label, share_unit) = if c.runtime_share_pct.is_some() {
        ("part runtime", "%")
    } else {
        ("indice statique", "/100")
    };
    match (measured_local_gain(c), measured_global_gain(c)) {
        (Some(local), Some(global)) => format!(
            "Heuristique : cible suggérée {} ({}), stratégie {} — gain local mesuré \
             {:+.1} %, impact global mesuré {:.2} %",
            c.id, c.fn_name, c.strategy, local, global
        ),
        (Some(local), None) => format!(
            "Heuristique : cible suggérée {} ({}), stratégie {} — gain local mesuré \
             {:+.1} % (impact global non calculé : part runtime inconnue)",
            c.id, c.fn_name, c.strategy, local
        ),
        (None, _) => format!(
            "Heuristique : cible suggérée {} ({}), stratégie {} — gain non mesuré \
             ({} {:.1}{}). Lancez « Mesurer » pour trancher.",
            c.id, c.fn_name, c.strategy, share_label, share, share_unit
        ),
    }
}

/// Gain local mesuré, s'il existe.
fn measured_local_gain(c: &Candidate) -> Option<f64> {
    c.measurement.as_ref().map(|m| m.local_gain_pct)
}

/// Impact global mesuré, s'il existe (nécessite une part de runtime connue).
fn measured_global_gain(c: &Candidate) -> Option<f64> {
    c.measurement.as_ref().and_then(|m| m.global_gain_pct)
}

/// Part de runtime si profilée, sinon l'indice statique (0–100).
fn share_pct(c: &Candidate) -> f64 {
    c.runtime_share_pct.unwrap_or(c.hotness_estimate)
}

/// Impact utilisé pour le classement.
///
/// Mesuré : gain local × part de runtime. Non mesuré : le potentiel (part de
/// runtime / indice statique), sans inventer de gain.
fn expected_global_gain(c: &Candidate) -> f64 {
    match measured_local_gain(c) {
        Some(local) => local * share_pct(c) / 100.0,
        None => share_pct(c),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroass_core::manifest::{Measurement, RiskLevel};

    fn candidate(id: &str, hotness: f64, status: Status) -> Candidate {
        Candidate {
            id: id.into(),
            file: "src/a.rs".into(),
            fn_name: format!("f{id}"),
            lang: "rust".into(),
            start_line: 1,
            end_line: 2,
            runtime_share_pct: None,
            hotness_estimate: hotness,
            detected: Vec::new(),
            strategy: "bounds_elimination".into(),
            strategy_reason: String::new(),
            targets: Vec::new(),
            measurement: None,
            risk: zeroass_core::manifest::Risk {
                ub: RiskLevel::Low,
                portability: zeroass_core::manifest::TargetSupport::Portable,
                review_required: true,
            },
            compatibility: Default::default(),
            status,
            confidence: zeroass_core::scan::Confidence::Low,
        }
    }

    fn measurement(local: f64, global: Option<f64>) -> Measurement {
        Measurement {
            local_gain_pct: local,
            global_gain_pct: global,
            before_ms: 10.0,
            after_ms: 10.0,
            n: 30,
            mad_pct: 1.0,
            mde_pct: 2.0,
            regressions: Vec::new(),
        }
    }

    #[test]
    fn suggest_without_candidates_returns_empty() {
        let s = suggest(&[]);
        assert_eq!(s.candidate_id, None);
        assert!(s.rationale.contains("aucun candidat"));
    }

    #[test]
    fn suggest_picks_hottest_pending_candidate() {
        let candidates = vec![
            candidate("A1", 10.0, Status::Review),
            candidate("A2", 42.0, Status::Review),
            candidate("A3", 99.0, Status::Rejected),
        ];
        let s = suggest(&candidates);
        assert_eq!(s.candidate_id.as_deref(), Some("A2"));
        assert!(s.rationale.contains("A2"));
    }

    #[test]
    fn suggest_prefers_profiled_share_over_static_hotness() {
        let mut statically_hot = candidate("A1", 90.0, Status::Review);
        statically_hot.runtime_share_pct = Some(1.0);
        let mut measured_warm = candidate("A2", 10.0, Status::Review);
        measured_warm.runtime_share_pct = Some(50.0);
        let s = suggest(&[statically_hot, measured_warm]);
        assert_eq!(s.candidate_id.as_deref(), Some("A2"));
    }

    #[test]
    fn suggest_prefers_a_measured_positive_gain() {
        let mut measured = candidate("A1", 10.0, Status::Review);
        measured.measurement = Some(measurement(50.0, Some(5.0)));
        let unmetered = candidate("A2", 2.0, Status::Review);
        let s = suggest(&[measured, unmetered]);
        assert_eq!(s.candidate_id.as_deref(), Some("A1"));
        assert!(s.rationale.contains("mesuré"));
    }

    #[test]
    fn unmeasured_gain_is_not_fabricated() {
        let mut c = candidate("A2", 6.0, Status::Review);
        c.strategy = "simd_portable".into();
        let s = suggest(&[c]);
        assert!(s.rationale.contains("non mesuré"), "{}", s.rationale);
        assert!(!s.rationale.contains("160"), "{}", s.rationale);
        assert!(!s.rationale.contains("attendu"), "{}", s.rationale);
        assert!(!s.rationale.contains("fourchette"), "{}", s.rationale);
        assert!(s.rationale.contains("Mesurer"), "{}", s.rationale);
    }
}
