//! Suggestion heuristique de cible de réécriture.
//!
//! Aucun appel à un modèle de langage : on classe les candidats en attente de
//! revue par **impact global attendu** (gain local × part de runtime). La
//! décision finale reste portée par l'humain via le bouton « Assembleur ».

use zeroass_core::manifest::{Candidate, Status};
use zeroass_core::strategy;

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

/// Choisit le candidat en attente de revue au plus fort impact global attendu.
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
            rationale: format!(
                "Heuristique : cible suggérée {} ({}), stratégie {} — gain local attendu \
                 {:.1} %, impact global attendu {:.2} %",
                best.id,
                best.fn_name,
                best.strategy,
                expected_local_gain(best),
                expected_global_gain(best)
            ),
        };
    }
    Suggestion {
        candidate_id: None,
        strategy: None,
        rationale: "Heuristique : aucun candidat en attente de revue".to_string(),
    }
}

/// Gain local attendu : mesure réelle si disponible, sinon le milieu de la
/// fourchette typique de la stratégie.
fn expected_local_gain(c: &Candidate) -> f64 {
    if let Some(measurement) = &c.measurement {
        return measurement.local_gain_pct;
    }
    strategy::by_id(&c.strategy)
        .map(|s| typical_gain_midpoint(s.typical_gain))
        .unwrap_or(5.0)
}

/// Milieu d'une fourchette du type `"5 % – 35 %"` (ignore le texte).
fn typical_gain_midpoint(text: &str) -> f64 {
    let mut values = Vec::new();
    let mut current = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            current.push(ch);
        } else if !current.is_empty() {
            if let Ok(v) = current.parse::<f64>() {
                values.push(v);
            }
            current.clear();
        }
    }
    if !current.is_empty() {
        if let Ok(v) = current.parse::<f64>() {
            values.push(v);
        }
    }
    if values.is_empty() {
        5.0
    } else {
        values.iter().sum::<f64>() / values.len() as f64
    }
}

/// Impact global attendu, en % : `gain local × part runtime / 100`.
///
/// Sans part mesurée, `hotness_estimate` sert de proxy (0–100).
fn expected_global_gain(c: &Candidate) -> f64 {
    let share = c.runtime_share_pct.unwrap_or(c.hotness_estimate);
    expected_local_gain(c) * share / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use zeroass_core::manifest::RiskLevel;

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
    fn suggest_prefers_measured_share_over_static_hotness() {
        let mut statically_hot = candidate("A1", 90.0, Status::Review);
        statically_hot.runtime_share_pct = Some(1.0);
        let mut measured_warm = candidate("A2", 10.0, Status::Review);
        measured_warm.runtime_share_pct = Some(50.0);
        let s = suggest(&[statically_hot, measured_warm]);
        assert_eq!(s.candidate_id.as_deref(), Some("A2"));
    }

    #[test]
    fn typical_gain_midpoint_parses_ranges() {
        assert!((typical_gain_midpoint("5 % – 35 %") - 20.0).abs() < 1e-6);
        assert_eq!(typical_gain_midpoint("variable"), 5.0);
    }
}
