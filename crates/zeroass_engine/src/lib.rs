//! `0ass` — moteur : exécution, mesure, campagnes, génération assembleur.
//!
//! Le moteur ne modifie jamais le projet de l'utilisateur sans validation
//! humaine explicite.

pub mod asmgen;
pub mod campaign;
pub mod measure;
pub mod pgo;
pub mod runner;
pub mod stats;
pub mod suggest;

pub use campaign::{Campaign, CampaignOptions};

/// Version du moteur.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
