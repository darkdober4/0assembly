//! `0ass` — interface en ligne de commande.
//!
//! Commandes :
//! - `init`      : génère un `0ass.toml`
//! - `scan`      : scan multi-langages + mesure + rapport
//! - `report`    : affiche le dernier rapport (Markdown ou JSON)
//! - `gui`       : lance l'interface graphique

use std::path::PathBuf;
use std::process::Command;

use anyhow::{bail, Context, Result};
use zeroass_engine::campaign::{self, CampaignOptions};

const USAGE: &str = "\
0ass — recherche et vérification de fonctions convertibles en assembleur

USAGE
  0ass <commande> [options]

COMMANDES
  init      Génère un 0ass.toml
  scan      Scanne le projet, mesure, écrit le rapport
  report    Affiche le dernier rapport (Markdown par défaut, --json)
  gui       Lance l'interface graphique

OPTIONS COMMUNS
  --project <chemin>    Racine du projet (défaut : répertoire courant)
  --report <chemin>     Dossier de rapport (défaut : %LOCALAPPDATA%/0ass/reports/<projet>)
  --json                Sortie JSON (report)
  --no-bench            Ne pas exécuter le banc
  --profile             Profiler pendant le scan (build instrumenté + [run])
  --runs <n>            Nombre d'exécutions mesurées (défaut : 30)
  --help                Cette aide
";

fn main() {
    if let Err(e) = run() {
        eprintln!("erreur : {e:#}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args
        .first()
        .map(|a| a == "--version" || a == "-V")
        .unwrap_or(false)
    {
        println!("0ass {}", zeroass_core::VERSION);
        return Ok(());
    }
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" || args[0] == "help" {
        print!("{USAGE}");
        return Ok(());
    }
    let command = args[0].clone();
    if args[1..].iter().any(|a| a == "--help" || a == "-h") {
        print!("{}", command_help(&command));
        return Ok(());
    }
    let opts = Options::parse(&args[1..])?;

    match command.as_str() {
        "init" => cmd_init(&opts),
        "scan" => cmd_scan(&opts),
        "report" => cmd_report(&opts),
        "gui" => cmd_gui(),
        other => {
            eprint!("{USAGE}");
            bail!("commande inconnue : {other}");
        }
    }
}

/// Aide d'une sous-commande.
fn command_help(command: &str) -> String {
    let body = match command {
        "init" => {
            "  0ass init [--project <chemin>]

  Écrit un 0ass.toml à compléter (profil, mesure, vérifications)."
        }
        "scan" => {
            "  0ass scan [--project <chemin>] [--no-bench] [--profile]

  Scanne le projet, écrit le rapport hors du projet.
  --no-bench : ne pas exécuter le banc de mesure.
  --profile  : profiler le projet (build instrumenté + exécution de [run])."
        }
        "report" => {
            "  0ass report [--project <chemin>] [--json]

  Affiche le dernier rapport (Markdown, ou JSON avec --json)."
        }
        "gui" => {
            "  0ass gui

  Ouvre l'interface graphique (scan, génération assembleur, source modifiée)."
        }
        _ => return USAGE.to_string(),
    };
    format!(
        "{body}

OPTIONS COMMUNS
  --project <chemin>    Racine du projet (défaut : répertoire courant)
  --report <chemin>     Dossier de rapport
  --json                Sortie JSON (report)
  --no-bench            Ne pas exécuter le banc
  --profile             Profiler pendant le scan (build instrumenté + [run])
  --runs <n>            Nombre d'exécutions mesurées (défaut : 30)"
    )
}

/// Options analysées.
struct Options {
    project: PathBuf,
    report_root: Option<PathBuf>,
    json: bool,
    no_bench: bool,
    profile: bool,
    runs: Option<u32>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Options> {
        let mut o = Options {
            project: std::env::current_dir()?,
            report_root: None,
            json: false,
            no_bench: false,
            profile: false,
            runs: None,
        };
        let mut i = 0usize;
        while i < args.len() {
            let a = args[i].as_str();
            let value = |i: &mut usize| -> Result<String> {
                *i += 1;
                args.get(*i)
                    .cloned()
                    .ok_or_else(|| anyhow::anyhow!("option {a} attend une valeur"))
            };
            match a {
                "--project" => o.project = PathBuf::from(value(&mut i)?),
                "--report" => o.report_root = Some(PathBuf::from(value(&mut i)?)),
                "--json" => o.json = true,
                "--no-bench" => o.no_bench = true,
                "--profile" => o.profile = true,
                "--runs" => {
                    let v = value(&mut i)?;
                    o.runs = Some(v.parse().context("--runs attend un entier")?);
                }
                other => bail!("option inconnue : {other}"),
            }
            i += 1;
        }
        Ok(o)
    }
}

/// Dossier de rapport d'un projet.
fn report_root(opts: &Options) -> PathBuf {
    opts.report_root
        .clone()
        .unwrap_or_else(|| campaign::default_report_root(&opts.project))
}

/// `0ass init`
fn cmd_init(opts: &Options) -> Result<()> {
    let path = opts.project.join("0ass.toml");
    if path.exists() {
        println!("déjà présent : {}", path.display());
        return Ok(());
    }
    let name = opts
        .project
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "projet".into());
    let template = format!(
        r#"# Profil 0ass — {name}

[project]
name = "{name}"
kind = "generic"
source_roots = ["."]

[build]
command = ""
binary = ""

[run]
# Commande de la charge de travail chronométrée (la plus petite qui
# exerce le code que vous voulez optimiser).
command = ""
warmup = 3
runs = 30

# [bench]
# command = "cargo bench"

# Capture PGO interactive : binaire à lancer pendant la capture. Utile quand
# [run] est un workload synthétique et que l'application réelle est un TUI.
# [capture]
# build = "cargo build --release"
# binary = "target/release/mon-app"
# args = ""

# Génération assembleur : "generic" (portable, défaut) ou "native" (AVX2/FMA,
# avec détection à l'exécution + repli portable).
# [asm]
# target_cpu = "generic"
# full_export = false   # true = écrire aussi le remplacement des fonctions non autonomes
# keep_fallback = false # true = garder le repli compilé (résout les appels externes)
# min_global_gain_pct = 1.0 # refuser un gain global estimé sous 1 % (0.0 = désactivé)

# [profile]
# linux = "perf record -g -- cargo bench"
# macos = "xcrun xctrace record --template 'Time Profile' --launch -- cargo bench"

# Vérifications exécutées avant et après chaque réécriture.
# Elles garantissent que le code réécrit reste compatible avec le reste du
# programme et que le programme continue de tourner :
#   - `check` vérifie l'interface (le reste du code compile encore) ;
#   - `test`  vérifie le comportement (les tests passent encore) ;
#   - une réécriture sans repli portable est refusée.
[verify]
check = []
test = []
"#
    );
    std::fs::write(&path, template)?;
    println!("écrit : {}", path.display());
    println!("complète [run].command pour activer la mesure.");
    println!("complète [verify] pour que les vérifications soient vertes.");
    Ok(())
}

/// `0ass scan`
fn cmd_scan(opts: &Options) -> Result<()> {
    let mut options = CampaignOptions::new(opts.project.clone());
    options.report_root = opts.report_root.clone();
    options.skip_bench = opts.no_bench;
    options.profile_runtime = opts.profile;

    let campaign = campaign::run(&options)?;
    println!("{}", campaign.summary_md);
    println!("Rapport : {}", campaign.report_dir.display());
    println!(
        "Manifeste : {}",
        campaign.report_dir.join("manifest.json").display()
    );
    Ok(())
}

/// `0ass report`
fn cmd_report(opts: &Options) -> Result<()> {
    let root = report_root(opts);
    let dir = campaign::latest_report(&root)?;
    if opts.json {
        let manifest = campaign::load_manifest(&dir)?;
        println!("{}", manifest.to_json());
    } else {
        let md = std::fs::read_to_string(dir.join("summary.md"))
            .with_context(|| format!("lecture de {}", dir.join("summary.md").display()))?;
        print!("{md}");
    }
    Ok(())
}

/// `0ass gui`
fn cmd_gui() -> Result<()> {
    let exe = if cfg!(windows) {
        "0ass-gui.exe"
    } else {
        "0ass-gui"
    };
    let status = Command::new(exe).status().with_context(|| {
        format!("lanceur {exe} introuvable : construis l'interface (cargo build -p zeroass_gui)")
    })?;
    if !status.success() {
        bail!("l'interface s'est terminée avec le code {status}");
    }
    Ok(())
}
