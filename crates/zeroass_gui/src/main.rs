//! `0ass-gui` — interface graphique de scan et d'assemblage assembleur.
//!
//! L'interface ne modifie jamais le projet sans action explicite de l'humain :
//! chaque ligne de la table est un candidat, et c'est l'humain qui décide.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, Sender};

use anyhow::{Context, Result};
use eframe::egui;
use zeroass_core::manifest::{Candidate, Manifest, ManifestProject, Status, TargetInfo};
use zeroass_engine::asmgen::{self, clear_progress_messages, progress_messages};
use zeroass_engine::campaign;
use zeroass_engine::suggest::suggest;

/// Résultat d'une tâche exécutée en arrière-plan.
struct TaskResult {
    label: String,
    message: String,
    manifest: Option<Manifest>,
}

/// Une action demandée par l'utilisateur.
enum Task {
    Scan { profile: bool },
    Asm { id: String },
    Export { id: String },
    Measure { id: String },
    ExportAll,
    Pgo,
    PgoCapture,
}

struct App {
    project: PathBuf,
    project_path: String,
    report_root: PathBuf,
    report_dir: Option<PathBuf>,
    manifest: Manifest,
    /// Autonomie par candidat (issue de l'export en lot).
    autonomy: std::collections::BTreeMap<String, zeroass_engine::asmgen::AutonomyInfo>,
    selected: Option<usize>,
    filter: String,
    only_pending: bool,
    status: String,
    busy: Option<String>,
    compile_progress: f32,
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
            autonomy: std::collections::BTreeMap::new(),
            selected: None,
            filter: String::new(),
            only_pending: true,
            status: "prêt".into(),
            busy: None,
            compile_progress: 0.0,
            tx,
            rx,
        };
        app.reload();
        app
    }

    fn reload(&mut self) {
        match campaign::latest_report(&self.report_root) {
            Ok(dir) => match campaign::load_manifest(&dir) {
                Ok(m) => {
                    self.status = format!("rapport : {}", dir.display());
                    self.manifest = m;
                    self.load_autonomy(&dir);
                    self.report_dir = Some(dir);
                }
                Err(e) => self.status = format!("manifeste illisible : {e}"),
            },
            Err(e) => {
                self.report_dir = None;
                self.status = format!("aucun rapport : {e}");
            }
        }
    }

    /// Charge `autonomy.json` du rapport (s'il existe).
    fn load_autonomy(&mut self, report_dir: &Path) {
        self.autonomy.clear();
        let path = report_dir.join("autonomy.json");
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(map) = serde_json::from_str(&text) {
                self.autonomy = map;
            }
        }
    }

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
        clear_progress_messages();
        self.busy = Some(label.clone());
        self.status = format!("{label}…");
        self.compile_progress = 0.0;
        std::thread::spawn(move || {
            let result = match task {
                Task::Scan { profile } => match run_scan_process(&project, &report_root, profile) {
                    Ok(dir) => {
                        let manifest = campaign::load_manifest(&dir).ok();
                        let count = manifest.as_ref().map(|m| m.candidates.len()).unwrap_or(0);
                        TaskResult {
                            label: label.clone(),
                            message: format!("{count} candidat(s) — rapport : {}", dir.display()),
                            manifest,
                        }
                    }
                    Err(e) => TaskResult {
                        label: label.clone(),
                        message: format!("échec : {e:#}"),
                        manifest: None,
                    },
                },
                Task::Asm { id } => run_asm_task(&project, report_dir.as_ref(), &id, false, &label),
                Task::Export { id } => {
                    run_asm_task(&project, report_dir.as_ref(), &id, true, &label)
                }
                Task::PgoCapture => {
                    match zeroass_engine::pgo::run_pgo_capture(&project, report_dir.as_deref()) {
                        Ok(o) => TaskResult {
                            label: label.to_string(),
                            message: o.message,
                            manifest: None,
                        },
                        Err(e) => TaskResult {
                            label: label.to_string(),
                            message: format!("échec : {e}"),
                            manifest: None,
                        },
                    }
                }
                Task::Pgo => match zeroass_engine::pgo::run_pgo(&project, report_dir.as_deref()) {
                    Ok(o) => TaskResult {
                        label: label.to_string(),
                        message: o.message,
                        manifest: None,
                    },
                    Err(e) => TaskResult {
                        label: label.to_string(),
                        message: format!("échec : {e}"),
                        manifest: None,
                    },
                },
                Task::ExportAll => match report_dir {
                    None => TaskResult {
                        label: label.to_string(),
                        message: "aucun rapport".into(),
                        manifest: None,
                    },
                    Some(dir) => match asmgen::export_all(&project, &dir) {
                        Ok(o) => TaskResult {
                            label: label.to_string(),
                            message: o.message,
                            manifest: None,
                        },
                        Err(e) => TaskResult {
                            label: label.to_string(),
                            message: format!("échec : {e}"),
                            manifest: None,
                        },
                    },
                },
                Task::Measure { id } => match report_dir {
                    None => TaskResult {
                        label: label.to_string(),
                        message: "aucun rapport".into(),
                        manifest: None,
                    },
                    Some(dir) => {
                        match zeroass_engine::measure::measure_candidate(&project, &dir, &id) {
                            Ok(o) => TaskResult {
                                label: label.to_string(),
                                message: o.message,
                                manifest: None,
                            },
                            Err(e) => TaskResult {
                                label: label.to_string(),
                                message: format!("échec : {e}"),
                                manifest: None,
                            },
                        }
                    }
                },
            };
            let _ = tx.send(result);
        });
    }
}

/// Génère l'assembleur (mode destructif ou export non destructif).
fn run_asm_task(
    project: &Path,
    report_dir: Option<&PathBuf>,
    id: &str,
    export: bool,
    label: &str,
) -> TaskResult {
    let Some(dir) = report_dir else {
        return TaskResult {
            label: label.to_string(),
            message: "aucun rapport".into(),
            manifest: None,
        };
    };
    let result = if export {
        asmgen::export_artifacts(project, dir, id)
    } else {
        asmgen::apply_to_source(project, dir, id)
    };
    TaskResult {
        label: label.to_string(),
        message: match result {
            Ok(outcome) => outcome.message,
            Err(e) => format!("échec : {e}"),
        },
        manifest: None,
    }
}

/// Lance `0ass scan` dans un processus séparé.
///
/// Le scan parallèle (rayon) crée des threads qui attendent via
/// `WaitOnAddress`. Dans un processus GUI, Windows 11 peut router cet appel
/// vers `vertdll.dll` (runtime VBS) et le faire planter ; le CLI, lui, n'a pas
/// de contexte OpenGL. Déléguer le scan isole donc l'interface d'un bug
/// système/driver tout en gardant le scan parallèle.
fn run_scan_process(project: &Path, report_root: &Path, profile: bool) -> Result<PathBuf> {
    let cli = cli_binary().context(
        "binaire 0ass introuvable : placez 0ass.exe à côté de l'interface ou dans le PATH",
    )?;
    let mut command = Command::new(cli);
    command
        .arg("scan")
        .arg("--project")
        .arg(project)
        .arg("--report")
        .arg(report_root);
    if profile {
        command.arg("--profile");
    }
    // Pas de fenêtre de console : la sortie est capturée pour le message d'erreur.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command.output().context("lancement de 0ass scan")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if stderr.trim().is_empty() {
            stdout
        } else {
            stderr
        };
        let last = detail
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("erreur inconnue");
        anyhow::bail!("0ass scan a échoué : {last}");
    }
    campaign::latest_report(report_root).context("rapport introuvable après le scan")
}

/// Cherche le binaire CLI à côté de l'interface, puis dans `PATH`.
fn cli_binary() -> Option<PathBuf> {
    let name = if cfg!(windows) { "0ass.exe" } else { "0ass" };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    })
}

fn status_label(status: Status) -> &'static str {
    match status {
        Status::Review => "à revoir",
        Status::Rejected => "rejeté",
        Status::Applied => "appliqué",
        Status::Stale => "périmé",
    }
}

fn status_color(status: Status) -> egui::Color32 {
    match status {
        Status::Review => egui::Color32::from_rgb(230, 200, 80),
        Status::Rejected => egui::Color32::from_rgb(230, 110, 110),
        Status::Applied => egui::Color32::from_rgb(120, 200, 120),
        Status::Stale => egui::Color32::from_rgb(160, 160, 160),
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // 1. Récupération des résultats des tâches.
        while let Ok(result) = self.rx.try_recv() {
            self.busy = None;
            if let Some(m) = result.manifest {
                self.manifest = m;
            }
            // Relit le rapport : mesure/asm/pgo modifient le manifeste sur disque.
            self.reload();
            self.status = format!("{} : {}", result.label, result.message);
            self.compile_progress = 1.0;
            // Rafraîchit l'autonomie (écrite par l'export en lot).
            if let Some(dir) = self.report_dir.clone() {
                self.load_autonomy(&dir);
            }
        }
        if self.busy.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
            if let Ok(p) = progress_messages().lock() {
                if let Some(last) = p.last() {
                    self.status = last.clone();
                    if let Some(nb) = last.strip_prefix("Compilation : ") {
                        if let Some(nb) = nb.strip_suffix(" crate(s) compilée(s)...") {
                            if let Ok(n) = nb.parse::<f32>() {
                                self.compile_progress = (n / 200.0).clamp(0.0, 0.9);
                            }
                        }
                    }
                }
            }
            if self.compile_progress < 0.95 {
                self.compile_progress += 0.005;
                self.compile_progress = self.compile_progress.clamp(0.0, 0.95);
            }
        } else {
            self.compile_progress = 0.0;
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
                    .on_hover_text("Scan statique + banc (sans profilage)")
                    .clicked()
                {
                    self.spawn(Task::Scan { profile: false }, "scan");
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("Profiler"))
                    .on_hover_text(
                        "Scan + profilage : build instrumenté puis exécution de [run] (plus long)",
                    )
                    .clicked()
                {
                    self.spawn(Task::Scan { profile: true }, "profilage");
                }
                if ui.add_enabled(!busy, egui::Button::new("Recharger")).clicked() {
                    self.reload();
                }
                ui.separator();
                if ui
                    .add_enabled(!busy && self.selected.is_some(), egui::Button::new("Assembleur"))
                    .clicked()
                {
                    if let Some(idx) = self.selected {
                        let id = self.manifest.candidates[idx].id.clone();
                        self.spawn(Task::Asm { id }, "asm");
                    }
                }
                if ui
                    .add_enabled(!busy && self.selected.is_some(), egui::Button::new("Exporter"))
                    .on_hover_text(
                        "Export non destructif : assembleur + remplacement, sans toucher à la source",
                    )
                    .clicked()
                {
                    if let Some(idx) = self.selected {
                        let id = self.manifest.candidates[idx].id.clone();
                        self.spawn(Task::Export { id }, "export");
                    }
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("PGO (capture)"))
                    .on_hover_text(
                        "Instrumente le programme, le lance, capture ton usage réel, puis optimise et mesure",
                    )
                    .clicked()
                {
                    self.spawn(Task::PgoCapture, "pgo capture");
                }
                if ui
                    .add_enabled(!busy, egui::Button::new("PGO"))
                    .on_hover_text(
                        "Optimisation guidée par profil de tout le programme (build, charge [run], rebuild optimisé, mesure)",
                    )
                    .clicked()
                {
                    self.spawn(Task::Pgo, "pgo");
                }
                if ui
                    .add_enabled(!busy && self.report_dir.is_some(), egui::Button::new("Exporter tout"))
                    .on_hover_text(
                        "Exporte tous les candidats en une seule compilation et écrit autonomy.json",
                    )
                    .clicked()
                {
                    self.spawn(Task::ExportAll, "export lot");
                }
                if ui
                    .add_enabled(!busy && self.selected.is_some(), egui::Button::new("Mesurer"))
                    .on_hover_text(
                        "Build → mesure → conversion → build/tests → mesure ; restaure si le gain n'est pas significatif",
                    )
                    .clicked()
                {
                    if let Some(idx) = self.selected {
                        let id = self.manifest.candidates[idx].id.clone();
                        self.spawn(Task::Measure { id }, "mesure");
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(!busy, egui::Button::new("Changer de projet"))
                    .on_hover_text("Choisir un autre dossier à analyser")
                    .clicked()
                {
                    if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                        self.project = dir.clone();
                        self.project_path = dir.to_string_lossy().to_string();
                        self.report_root = campaign::default_report_root(&dir);
                        self.report_dir = None;
                        self.manifest = Manifest::new(
                            ManifestProject {
                                root: dir.to_string_lossy().to_string(),
                                name: dir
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
                        self.status = format!("projet : {}", dir.display());
                        self.selected = None;
                        self.reload();
                    }
                }
                ui.separator();
                if ui
                    .add(egui::Button::new("Suggérer"))
                    .on_hover_text(
                        "Choisit le candidat autonome en attente de revue au gain estimé le \
                         plus haut (ignorés : les candidats marqués asm ✗ par « Exporter tout »)",
                    )
                    .clicked()
                {
                    // L'autonomie n'est connue qu'après « Exporter tout ».
                    // Tant qu'elle est inconnue, le candidat reste proposable.
                    let candidates: Vec<Candidate> = self
                        .manifest
                        .candidates
                        .iter()
                        .filter(|c| {
                            self.autonomy
                                .get(&c.id)
                                .map_or(true, |a| a.autonomous)
                        })
                        .cloned()
                        .collect();
                    let pending = self
                        .manifest
                        .candidates
                        .iter()
                        .filter(|c| c.status == Status::Review)
                        .count();
                    let suggestion = suggest(&candidates);
                    self.status = if suggestion.candidate_id.is_none() && pending > 0 {
                        "Heuristique : aucun candidat autonome en attente — lancez \
                         « Exporter tout » pour connaître l'autonomie"
                            .to_string()
                    } else {
                        suggestion.rationale.clone()
                    };
                    if let Some(id) = &suggestion.candidate_id {
                        if let Some(idx) = self.manifest.candidates.iter().position(|c| &c.id == id)
                        {
                            self.selected = Some(idx);
                            // Rendre la sélection visible même si un filtre l'écarte.
                            if !self.visible().contains(&idx) {
                                self.filter.clear();
                                self.only_pending = false;
                            }
                        }
                    }
                }
            });
        });

        // 3. Barre inférieure : état et progression.
        egui::TopBottomPanel::bottom("bottom").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if self.busy.is_some() {
                    ui.spinner();
                    // Afficher le message de progression (et non le libellé
                    // statique de la tâche).
                    ui.label(&self.status);
                    ui.separator();
                    ui.add(
                        egui::ProgressBar::new(self.compile_progress)
                            .text(format!("{:.0}%", self.compile_progress * 100.0)),
                    );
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
                        ui.horizontal(|ui| {
                            if ui.selectable_label(selected, &c.fn_name).clicked() {
                                self.selected = Some(idx);
                            }
                            ui.label(&c.id);
                            ui.label(&c.file);
                            ui.colored_label(status_color(c.status), status_label(c.status));
                            match self.autonomy.get(&c.id) {
                                Some(a) if a.autonomous => {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(120, 200, 120),
                                        "asm ✓",
                                    )
                                    .on_hover_text("convertible en source");
                                }
                                Some(a) => {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(150, 150, 150),
                                        "asm ✗",
                                    )
                                    .on_hover_text(&a.note);
                                }
                                None => {
                                    ui.label("").on_hover_text("lance « Exporter tout »");
                                }
                            }
                        });
                    }
                });
            });

        // 5. Panneau central : détail du candidat.
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Détail du candidat");
            if let Some(idx) = self.selected {
                let c = &self.manifest.candidates[idx];
                ui.label(format!("ID : {}", c.id));
                ui.label(format!("Fonction : {}", c.fn_name));
                ui.label(format!("Fichier : {}", c.file));
                ui.label(format!("Langue : {}", c.lang));
                ui.label(format!("Lignes : {}-{}", c.start_line, c.end_line));
                ui.label(format!("Stratégie : {}", c.strategy));
                ui.label(format!("Risque : {:?}", c.risk));
                ui.separator();
                ui.label(format!("Raison : {}", c.strategy_reason));
                ui.label(match c.runtime_share_pct {
                    Some(share) => format!("Part runtime : {share:.1} %"),
                    None => "Part runtime : n/d (profilage absent)".into(),
                });
            } else {
                ui.label("Sélectionnez un candidat dans la liste de gauche.");
            }
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions::default();
    eframe::run_native(
        "0ass-gui",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_fonts(egui::FontDefinitions::default());
            Ok(Box::new(App::new(
                std::env::args()
                    .nth(1)
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from(".")),
            )))
        }),
    )
}
