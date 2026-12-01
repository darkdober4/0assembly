//! `0ass-gui` — interface graphique de scan et d'assemblage assembleur.
//!
//! L'interface ne modifie jamais le projet sans action explicite de l'humain :
//! chaque ligne de la table est un **candidat**, et c'est l'humain qui décide.
//!
//! Boutons disponibles :
//!
//! * **Scanner** : lance une campagne (scan → mesure → rapport) ;
//! * **Assembleur** : génère l'implémentation assembleur pour le candidat
//!   sélectionné et **écrit la source modifiée directement** (avec repli
//!   portable, vérifications, mesure) ;
//! * **Recharger** : relit le dernier rapport ;
//! * **Changer de projet** : sélecteur de dossier natif.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};

use eframe::egui;
use zeroass_core::manifest::{Manifest, ManifestProject, Status, TargetInfo};
use zeroass_engine::campaign::{self, CampaignOptions};

/// Résultat d'une tâche exécutée en arrière-plan.
struct TaskResult {
    label: String,
    message: String,
    manifest: Option<Manifest>,
}

/// Une action demandée par l'utilisateur.
enum Task {
    Scan,
    Asm { id: String },
}

struct App {
    project: PathBuf,
    /// Chemin texte du projet courant (modifiable depuis l'UI).
    project_path: String,
    report_root: PathBuf,
    report_dir: Option<PathBuf>,
    manifest: Manifest,
    selected: Option<usize>,
    filter: String,
    only_pending: bool,
    status: String,
    busy: Option<String>,
    tx: Sender<TaskResult>,
    rx: Receiver<TaskResult>,
}

impl App {
    fn new(project: PathBuf) -> App {
        let (tx, rx) = std::sync::mpsc::channel();
        let project_path = project.to_string_lossy().to_string();
        let report_root = campaign::default_report_root(&project);
        let manifest = Manifest::new(
            ManifestProject {
                root: project.to_string_lossy().to_string(),
                name: project
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| "projet".into()),
                kind: String::new(),
                profile: None,
            },
            TargetInfo {
                os: std::env::consts::OS.to_string(),
                arch: std::env::consts::ARCH.to_string(),
                rustc: None,
                profile: "release".into(),
            },
        );
        let mut app = App {
            project,
            project_path,
            report_root,
            report_dir: None,
            manifest,
            selected: None,
            filter: String::new(),
            only_pending: true,
            status: "prêt".into(),
            busy: None,
            tx,
            rx,
        };
        app.reload();
        app
    }

    /// Recharge le dernier rapport de la campagne.
    fn reload(&mut self) {
        match campaign::latest_report(&self.report_root) {
            Ok(dir) => match campaign::load_manifest(&dir) {
                Ok(m) => {
                    self.status = format!("rapport : {}", dir.display());
                    self.report_dir = Some(dir);
                    self.manifest = m;
                }
                Err(e) => self.status = format!("manifeste illisible : {e}"),
            },
            Err(e) => {
                self.report_dir = None;
                self.status = format!("aucun rapport : {e}");
            }
        }
    }

    /// Indices des candidats affichés (après filtrage).
    fn visible(&self) -> Vec<usize> {
        let needle = self.filter.to_lowercase();
        self.manifest
            .candidates
            .iter()
            .enumerate()
            .filter(|(_, c)| {
                if self.only_pending && c.status != Status::Review {
                    return false;
                }
                if needle.is_empty() {
                    return true;
                }
                let hay = format!(
                    "{} {} {} {} {}",
                    c.id, c.fn_name, c.file, c.strategy, c.fn_name
                )
                .to_lowercase();
                hay.contains(&needle)
            })
            .map(|(i, _)| i)
            .collect()
    }

    /// Lance une tâche en arrière-plan (l'interface ne se fige pas).
    fn spawn(&mut self, task: Task, label: &str) {
        if self.busy.is_some() {
            self.status = "une tâche est déjà en cours".into();
            return;
        }
        let project = self.project.clone();
        let report_root = self.report_root.clone();
        let report_dir = self.report_dir.clone();
        let tx = self.tx.clone();
        let label = label.to_string();
        self.busy = Some(label.clone());
        self.status = format!("{label}…");
        std::thread::spawn(move || {
            let result = match task {
                Task::Scan => {
                    let options = CampaignOptions {
                        project_root: project.clone(),
                        report_root: Some(report_root.clone()),
                        skip_bench: false,
                    };
                    match campaign::run(&options) {
                        Ok(campaign) => TaskResult {
                            label: label.to_string(),
                            message: format!(
                                "{} candidat(s) — rapport : {}",
                                campaign.manifest.candidates.len(),
                                campaign.report_dir.display()
                            ),
                            manifest: Some(campaign.manifest),
                        },
                        Err(e) => TaskResult {
                            label: label.to_string(),
                            message: format!("échec : {e}"),
                            manifest: None,
                        },
                    }
                }
                Task::Asm { id } => match report_dir {
                    None => TaskResult {
                        label: label.to_string(),
                        message: "aucun rapport".into(),
                        manifest: None,
                    },
                    Some(dir) => match zeroass_engine::asmgen::apply_to_source(&project, &dir, &id)
                    {
                        Ok(outcome) => TaskResult {
                            label: label.to_string(),
                            message: outcome.message.clone(),
                            manifest: None,
                        },
                        Err(e) => TaskResult {
                            label: label.to_string(),
                            message: format!("échec : {e}"),
                            manifest: None,
                        },
                    },
                },
            };
            let _ = tx.send(result);
        });
    }
}

/// Libellé court d'un statut.
fn status_label(status: Status) -> &'static str {
    match status {
        Status::Review => "à revoir",
        Status::Rejected => "rejeté",
        Status::Stale => "périmé",
    }
}

/// Couleur d'un statut.
fn status_color(status: Status) -> egui::Color32 {
    match status {
        Status::Review => egui::Color32::from_rgb(230, 200, 80),
        Status::Rejected => egui::Color32::from_rgb(230, 110, 110),
        Status::Stale => egui::Color32::from_rgb(160, 160, 160),
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Récupération des résultats des tâches.
        while let Ok(result) = self.rx.try_recv() {
            self.busy = None;
            self.status = format!("{} : {}", result.label, result.message);
            if let Some(m) = result.manifest {
                self.manifest = m;
                self.reload();
            }
        }
        if self.busy.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }

        // 2. Barre supérieure.
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("0ass");
                ui.separator();
                ui.label(format!("projet : {}", self.project.display()));
                ui.separator();
                let busy = self.busy.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new("Scanner"))
                    .on_hover_text("Lance une campagne : scan → mesure → rapport")
                    .clicked()
                {
                    self.spawn(Task::Scan, "scan");
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Recharger"))
                    .on_hover_text("Relit le dernier rapport")
                    .clicked()
                {
                    self.reload();
                }
                if ui
                    .add_enabled(
                        !busy && self.selected.is_some(),
                        egui::Button::new("Assembleur"),
                    )
                    .on_hover_text(
                        "Génère une implémentation assembleur pour le candidat sélectionné\n\
                         (fonction feuille) : renomme l'original en repli portable,\n\
                         ajoute l'asm avec un repli, puis laisse l'approbation vérifier.",
                    )
                    .clicked()
                {
                    if let Some(idx) = self.selected {
                        self.spawn(
                            Task::Asm {
                                id: self.manifest.candidates[idx].id.clone(),
                            },
                            "asm",
                        );
                    }
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("IA"))
                    .on_hover_text("Suggestion IA : cible de réécriture à assembler")
                    .clicked()
                {
                    let decision = zeroass_engine::ai::decide(&self.manifest.candidates);
                    self.status = decision.rationale.clone();
                    if let Some(id) = decision.candidate_id.clone() {
                        if let Some(idx) = self.manifest.candidates.iter().position(|c| c.id == id)
                        {
                            self.selected = Some(idx);
                        }
                    }
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Rapport (.md)"))
                    .on_hover_text("Ouvre le dossier du rapport")
                    .clicked()
                {
                    if let Some(dir) = &self.report_dir {
                        open_path(dir);
                    }
                }
                ui.separator();
                ui.label("Projet :");
                ui.text_edit_singleline(&mut self.project_path);
                if ui
                    .button("Changer de projet")
                    .on_hover_text("Change le projet analysé : cliquez pour choisir un dossier")
                    .clicked()
                {
                    let chosen = rfd::FileDialog::new().pick_folder();
                    if let Some(p) = chosen {
                        if !p.is_dir() {
                            self.status = format!("dossier introuvable : {}", p.display());
                            return;
                        }
                        self.project_path = p.to_string_lossy().to_string();
                        self.project = p.clone();
                        self.report_root = campaign::default_report_root(&self.project);
                        self.selected = None;
                        self.status = format!("projet : {}", self.project.display());
                        self.reload();
                        if !self.manifest.candidates.is_empty() {
                            self.selected = Some(0);
                        }
                    } else {
                        self.status = "dossier non choisi".into();
                    }
                }
            });
        });

        // 3. Barre inférieure : état.
        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if let Some(busy) = &self.busy {
                    ui.spinner();
                    ui.label(busy);
                } else {
                    ui.label(&self.status);
                }
            });
        });

        // 4. Panneau latéral : filtres et liste.
        egui::SidePanel::left("liste")
            .resizable(true)
            .default_width(430.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new("Filtre").strong());
                    ui.text_edit_singleline(&mut self.filter);
                });
                ui.checkbox(&mut self.only_pending, "seulement les candidats à revoir");
                ui.separator();

                egui::ScrollArea::vertical().show(ui, |ui| {
                    let visible = self.visible();
                    if visible.is_empty() {
                        ui.label("aucun candidat à afficher");
                    }
                    for idx in visible {
                        let c = self.manifest.candidates[idx].clone();
                        let selected = self.selected == Some(idx);
                        let title =
                            format!("{}  {}  ·  {}:{}", c.id, c.fn_name, c.file, c.start_line);
                        let response = ui
                            .horizontal(|ui| {
                                let resp = ui.selectable_label(selected, title);
                                let gain = match &c.measurement {
                                    Some(m) => format!("{:+.1} %", m.local_gain_pct),
                                    None => "—".to_string(),
                                };
                                ui.colored_label(status_color(c.status), status_label(c.status));
                                ui.colored_label(egui::Color32::GRAY, gain);
                                resp
                            })
                            .inner;
                        if response.clicked() {
                            self.selected = Some(idx);
                        }
                        if response.double_clicked() {
                            if let Some(dir) = &self.report_dir {
                                let path = dir.join(&c.file);
                                open_path(&path);
                            }
                        }
                    }
                });
            });

        // 5. Panneau central : détail du candidat.
        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(idx) = self.selected else {
                ui.heading("0ass");
                ui.label(
                    "Sélectionne un candidat à gauche pour le lire, l'assembler ou le modifier.",
                );
                ui.add_space(8.0);
                ui.label("Règles du projet :");
                ui.label("  · la signature de la fonction ne change pas ;");
                ui.label("  · un repli portable subsiste (le programme tourne quand même) ;");
                ui.label("  · les vérifications du projet passent avant et après la réécriture.");
                ui.add_space(8.0);
                return;
            };
            let c = self.manifest.candidates[idx].clone();
            ui.heading(format!("{} — {}", c.id, c.fn_name));
            ui.label(format!(
                "{} · lignes {}–{} · {} · stratégie {}",
                c.file, c.start_line, c.end_line, c.lang, c.strategy
            ));

            ui.separator();
            egui::Grid::new("detail")
                .num_columns(2)
                .striped(true)
                .show(ui, |ui| {
                    ui.label("Signaux");
                    ui.label(c.detected.join(" · "));
                    ui.end_row();

                    ui.label("Stratégie");
                    ui.label(&c.strategy_reason);
                    ui.end_row();

                    ui.label("Cibles");
                    ui.label(c.targets.join(", "));
                    ui.end_row();

                    ui.label("Risque");
                    ui.label(format!(
                        "UB {} · portabilité {} · review humaine requise",
                        c.risk.ub, c.risk.portability
                    ));
                    ui.end_row();

                    ui.label("Mesure");
                    match &c.measurement {
                        Some(m) => {
                            ui.label(format!(
                                "{:.2} ms → {:.2} ms ({:+.1} %) · n={} · bruit {:.1} % · MDE {:.1} %",
                                m.before_ms, m.after_ms, m.local_gain_pct, m.n, m.mad_pct, m.mde_pct
                            ));
                        }
                        None => {
                            ui.label("pas encore mesuré");
                        }
                    }
                    ui.end_row();

                    ui.label("Compatibilité");
                    ui.horizontal(|ui| {
                        ui.colored_label(
                            if c.compatibility.signature_preserved {
                                egui::Color32::from_rgb(110, 210, 130)
                            } else {
                                egui::Color32::from_rgb(230, 110, 110)
                            },
                            format!(
                                "signature {}",
                                if c.compatibility.signature_preserved {
                                    "inchangée"
                                } else {
                                    "modifiée"
                                }
                            ),
                        );
                        ui.colored_label(
                            if c.compatibility.fallback_present {
                                egui::Color32::from_rgb(110, 210, 130)
                            } else {
                                egui::Color32::from_rgb(230, 110, 110)
                            },
                            format!(
                                "repli {}",
                                if c.compatibility.fallback_present {
                                    "présent"
                                } else {
                                    "absent"
                                }
                            ),
                        );
                        ui.colored_label(
                            if c.compatibility.compatible {
                                egui::Color32::from_rgb(110, 210, 130)
                            } else {
                                egui::Color32::from_rgb(230, 200, 80)
                            },
                            if c.compatibility.compatible {
                                "vérifications vertes"
                            } else {
                                "vérifications non vertes"
                            },
                        );
                    });
                    ui.end_row();
                });

            if let Some(reason) = &c.compatibility.reason {
                ui.colored_label(egui::Color32::from_rgb(230, 200, 80), reason);
            }
            for r in &c.compatibility.after {
                if !r.ok {
                    ui.colored_label(
                        egui::Color32::from_rgb(230, 110, 110),
                        format!("échec : {} (code {})", r.command, r.exit_code),
                    );
                }
            }

            ui.separator();
            ui.horizontal(|ui| {
                let busy = self.busy.is_some();
                if ui
                    .add_enabled(!busy, egui::Button::new("Assembleur"))
                    .on_hover_text(
                        "Génère l'implémentation assembleur pour ce candidat : fonction feuille,\n\
                         repli portable, vérification, mesure.",
                    )
                    .clicked()
                {
                    if let Some(idx) = self.selected {
                        self.spawn(
                            Task::Asm {
                                id: self.manifest.candidates[idx].id.clone(),
                            },
                            "asm",
                        );
                    }
                }
                if ui.button("Ouvrir la source").clicked() {
                    if let Some(dir) = &self.report_dir {
                        let path = dir.join(&c.file);
                        open_path(&path);
                    }
                }
            });

            ui.add_space(6.0);
            ui.label("Source :");
            if let Some(dir) = &self.report_dir {
                let path = dir.join(&c.file);
                if let Ok(mut text) = std::fs::read_to_string(&path) {
                    ui.separator();
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        egui::TextEdit::multiline(&mut text).code_editor().show(ui)
                    });
                }
            }
        });
    }
}

/// Ouvre un fichier ou un dossier avec l'application par défaut.
fn open_path(path: &Path) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let _ = std::process::Command::new(program).arg(path).spawn();
}

fn main() -> eframe::Result<()> {
    let mut project = std::env::args()
        .skip(1)
        .find(|a| !a.starts_with("--"))
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    // `--project <chemin>`
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--project") {
        if let Some(value) = args.get(pos + 1) {
            project = PathBuf::from(value);
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 600.0])
            .with_title("0ass — revue des candidats"),
        ..Default::default()
    };
    eframe::run_native(
        "0ass",
        options,
        Box::new(move |_cc| Ok(Box::new(App::new(project.clone())))),
    )
}
