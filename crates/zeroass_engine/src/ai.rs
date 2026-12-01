//! Couche de décision assistée (IA) : suggestion de cible de réécriture.
//!
//! L'IA propose un candidat / une stratégie. La décision finale reste portée
//! par l'humain via le bouton « Assembleur » : l'IA ne modifie jamais le code
//! toute seule.

use zeroass_core::manifest::{Candidate, Status};

/// Décision IA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AiDecision {
    /// Candidat suggéré (identifiant), si pertinent.
    pub candidate_id: Option<String>,
    /// Stratégie suggérée.
    pub strategy: Option<String>,
    /// Raison de la suggestion.
    pub rationale: String,
}

/// Détermine la suggestion de réécriture pour la liste des candidats.
pub fn decide(candidates: &[Candidate]) -> AiDecision {
    let pending: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.status == Status::Review)
        .collect();
    if let Some(best) = pending.iter().max_by(|a, b| {
        a.hotness_estimate
            .partial_cmp(&b.hotness_estimate)
            .unwrap_or(std::cmp::Ordering::Equal)
    }) {
        return AiDecision {
            candidate_id: Some(best.id.clone()),
            strategy: Some(best.strategy.clone()),
            rationale: format!(
                "IA : cible suggérée {} ({}), stratégie {} — gain estime {:.1} %",
                best.id, best.fn_name, best.strategy, best.hotness_estimate
            ),
        };
    }
    AiDecision {
        candidate_id: None,
        strategy: None,
        rationale: "IA : aucun candidat en attente de revue".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decide_without_candidates_returns_empty() {
        let d = decide(&[]);
        assert_eq!(d.candidate_id, None);
        assert!(d.rationale.contains("aucun candidat"));
    }
}
