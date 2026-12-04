//! Suggestion heuristique de cible de réécriture.
//!
//! Aucun appel à un modèle de langage : on classe simplement les candidats en
//! attente de revue par `hotness_estimate`. La décision finale reste portée
//! par l'humain via le bouton « Assembleur » : rien n'est modifié tout seul.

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

/// Choisit le candidat en attente de revue dont le gain estimé est le plus haut.
pub fn suggest(candidates: &[Candidate]) -> Suggestion {
    let pending: Vec<&Candidate> = candidates
        .iter()
        .filter(|c| c.status == Status::Review)
        .collect();
    if let Some(best) = pending.iter().max_by(|a, b| {
        a.hotness_estimate
            .partial_cmp(&b.hotness_estimate)
            .unwrap_or(std::cmp::Ordering::Equal)
    }) {
        return Suggestion {
            candidate_id: Some(best.id.clone()),
            strategy: Some(best.strategy.clone()),
            rationale: format!(
                "Heuristique : cible suggérée {} ({}), stratégie {} — gain estime {:.1} %",
                best.id, best.fn_name, best.strategy, best.hotness_estimate
            ),
        };
    }
    Suggestion {
        candidate_id: None,
        strategy: None,
        rationale: "Heuristique : aucun candidat en attente de revue".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggest_without_candidates_returns_empty() {
        let s = suggest(&[]);
        assert_eq!(s.candidate_id, None);
        assert!(s.rationale.contains("aucun candidat"));
    }
}
