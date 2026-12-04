//! PGO (Profile-Guided Optimization) automatique.
//!
//! Un seul appel fait tout : build de référence, mesure, build instrumenté,
//! exécution de la charge `[run]`, fusion du profil, rebuild optimisé, mesure.
//! La source du projet n'est **jamais** modifiée ; seul le binaire change.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use zeroass_core::profile::ProjectProfile;

use crate::runner::{self, CommandSpec};
use crate::stats::compare;

/// Résultat d'une optimisation PGO.
#[derive(Debug, Clone)]
pub struct PgoOutcome {
    pub before_ms: f64,
    pub after_ms: f64,
    pub gain_pct: f64,
    pub mad_pct: f64,
    pub mde_pct: f64,
    pub significant: bool,
    pub profdata: Option<PathBuf>,
    /// Copie suffixée du binaire optimisé (`<nom>-MSVC` / `<nom>-PGO`).
    pub binary: Option<PathBuf>,
    pub message: String,
}

/// Binaire du projet : `[build].binary` s'il est renseigné, sinon le premier
/// mot de `[run].command` (avec `.exe` ajouté sous Windows si nécessaire).
fn resolve_binary(project: &Path, profile: &ProjectProfile) -> Option<PathBuf> {
    let configured = profile.build.binary.trim();
    if !configured.is_empty() {
        let p = project.join(configured);
        if p.is_file() {
            return Some(p);
        }
    }
    let first = profile.run.command.split_whitespace().next()?;
    let mut p = project.join(first);
    if !p.is_file() && cfg!(windows) && p.extension().is_none() {
        p.set_extension("exe");
    }
    p.is_file().then_some(p)
}

/// Copie le binaire sous `<nom>-<suffixe><ext>` et renvoie le chemin.
fn tagged_copy(binary: &Path, suffix: &str) -> Result<PathBuf> {
    let stem = binary
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "binaire".into());
    let ext = binary
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let out = binary.with_file_name(format!("{stem}-{suffix}{ext}"));
    std::fs::copy(binary, &out)
        .with_context(|| format!("copie de {} vers {}", binary.display(), out.display()))?;
    Ok(out)
}

/// Toolchain de secours si la toolchain courante ne fournit pas le runtime de
/// profilage (cas de `x86_64-pc-windows-gnu`).
const PGO_FALLBACK_TOOLCHAIN: &str = "stable-x86_64-pc-windows-msvc";

fn rustc_in(toolchain: Option<&str>, args: &[&str]) -> Option<String> {
    let out = match toolchain {
        Some(tc) => Command::new("rustup")
            .args(["run", tc, "rustc"])
            .args(args)
            .output()
            .ok()?,
        None => Command::new("rustc").args(args).output().ok()?,
    };
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn sysroot_and_host(toolchain: Option<&str>) -> Option<(PathBuf, String)> {
    let sysroot = rustc_in(toolchain, &["--print", "sysroot"])?;
    let host = rustc_in(toolchain, &["-vV"])?
        .lines()
        .find_map(|l| l.strip_prefix("host: "))?
        .trim()
        .to_string();
    Some((PathBuf::from(sysroot), host))
}

/// La toolchain fournit-elle `profiler_builtins` (requis par `-Cprofile-generate`) ?
fn has_profiler_runtime(toolchain: Option<&str>) -> bool {
    let Some((sysroot, host)) = sysroot_and_host(toolchain) else {
        return false;
    };
    let lib = sysroot.join("lib").join("rustlib").join(host).join("lib");
    let Ok(entries) = std::fs::read_dir(&lib) else {
        return false;
    };
    entries.flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with("libprofiler_builtins")
    })
}

fn profdata_of(toolchain: Option<&str>) -> Option<PathBuf> {
    let (sysroot, host) = sysroot_and_host(toolchain)?;
    let name = if cfg!(windows) {
        "llvm-profdata.exe"
    } else {
        "llvm-profdata"
    };
    let path = sysroot
        .join("lib")
        .join("rustlib")
        .join(host)
        .join("bin")
        .join(name);
    if path.is_file() {
        Some(path)
    } else {
        None
    }
}

/// Localise `llvm-profdata` (en priorité celui de la toolchain capable de
/// profiler).
pub fn llvm_profdata() -> Option<PathBuf> {
    match pgo_toolchain() {
        Some(tc) => profdata_of(tc.as_deref()),
        None => profdata_of(None).or_else(|| profdata_of(Some(PGO_FALLBACK_TOOLCHAIN))),
    }
}

/// Choisit une toolchain capable de profiler : l'active si elle fournit
/// `profiler_builtins`, sinon la toolchain MSVC installée.
fn pgo_toolchain() -> Option<Option<String>> {
    if has_profiler_runtime(None) {
        return Some(None);
    }
    if has_profiler_runtime(Some(PGO_FALLBACK_TOOLCHAIN)) {
        return Some(Some(PGO_FALLBACK_TOOLCHAIN.to_string()));
    }
    None
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().rev().take(10).collect();
    lines.into_iter().rev().collect::<Vec<_>>().join("\n")
}

/// Exécute une ligne de commande via le shell de la plateforme, avec variables
/// d'environnement.
fn shell(line: &str, cwd: &Path, envs: &[(String, String)]) -> Result<(i32, String)> {
    // Même normalisation que `Mesurer` (chemins relatifs sous Windows).
    let line = crate::runner::normalize_command(line);
    let mut cmd = if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.args(["/C", &line]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-c", &line]);
        c
    };
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .with_context(|| format!("exécution impossible : {line}"))?;
    Ok((
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    ))
}

fn build(project: &Path, command: &str, envs: &[(String, String)]) -> Result<()> {
    let (code, text) = shell(command, project, envs)?;
    if code != 0 {
        bail!("build en échec (code {code}) :\n{}", tail(&text));
    }
    Ok(())
}

/// Lance PGO de bout en bout.
pub fn run_pgo(project: &Path, report_dir: Option<&Path>) -> Result<PgoOutcome> {
    let profile = ProjectProfile::load_or_default(project);
    let run_cmd = profile.run.command.trim().to_string();
    if run_cmd.is_empty() {
        bail!(
            "PGO : aucune charge de travail. Renseigne [run].command dans 0ass.toml \
             (la plus petite commande qui exerce le programme)"
        );
    }
    let Some(toolchain) = pgo_toolchain() else {
        bail!(
            "PGO : aucune toolchain ne fournit `profiler_builtins`. Sous Windows, \
             installe la toolchain MSVC : \
             `rustup toolchain install {PGO_FALLBACK_TOOLCHAIN}`"
        );
    };
    let Some(profdata_tool) = profdata_of(toolchain.as_deref()) else {
        bail!(
            "PGO : llvm-profdata introuvable. Installe-le avec \
             `rustup component add llvm-tools-preview`"
        );
    };
    // Toolchain utilisée pour tous les builds (et l'exécution de la charge).
    let tc_env: Vec<(String, String)> = match &toolchain {
        Some(tc) => vec![("RUSTUP_TOOLCHAIN".to_string(), tc.clone())],
        None => Vec::new(),
    };
    let with_tc = |extra: Vec<(String, String)>| -> Vec<(String, String)> {
        let mut all = tc_env.clone();
        all.extend(extra);
        all
    };
    let build_cmd = if profile.build.command.trim().is_empty() {
        "cargo build --release".to_string()
    } else {
        profile.build.command.clone()
    };
    let warmup = profile.run.warmup.max(1);
    let runs = profile.run.runs.max(10);

    let work = match report_dir {
        Some(dir) => dir.join("pgo"),
        None => project.join("target").join("0ass-pgo"),
    };
    let prof_dir = work.join("profraw");
    let _ = std::fs::remove_dir_all(&prof_dir);
    std::fs::create_dir_all(&prof_dir)
        .with_context(|| format!("création de {}", prof_dir.display()))?;

    // 1. Référence : build normal (généralement déjà en cache) + mesure.
    build(project, &build_cmd, &with_tc(vec![]))?;
    let before = runner::measure(&CommandSpec::new(&run_cmd, project), warmup, runs)?;

    // 2. Build instrumenté.
    let gen_flag = format!("-Cprofile-generate={}", prof_dir.display());
    build(
        project,
        &build_cmd,
        &with_tc(vec![("RUSTFLAGS".to_string(), gen_flag)]),
    )?;

    // 3. Exécution de la charge → .profraw
    for _ in 0..runs {
        let file = prof_dir.join("run-%p.profraw");
        let (code, text) = shell(
            &run_cmd,
            project,
            &with_tc(vec![(
                "LLVM_PROFILE_FILE".to_string(),
                file.to_string_lossy().to_string(),
            )]),
        )?;
        if code != 0 {
            bail!("la charge [run] a échoué (code {code}) :\n{}", tail(&text));
        }
    }

    // 4. Fusion du profil.
    let mut profraw: Vec<PathBuf> = std::fs::read_dir(&prof_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e == "profraw").unwrap_or(false))
        .collect();
    profraw.sort();
    if profraw.is_empty() {
        bail!("PGO : aucun fichier .profraw généré (la charge a-t-elle tourné ?)");
    }
    let merged = work.join("merged.profdata");
    let mut merge = Command::new(&profdata_tool);
    merge.arg("merge").arg("-o").arg(&merged);
    for f in &profraw {
        merge.arg(f);
    }
    let out = merge.output().with_context(|| "llvm-profdata introuvable")?;
    if !out.status.success() {
        bail!(
            "llvm-profdata merge a échoué :\n{}",
            tail(&String::from_utf8_lossy(&out.stderr))
        );
    }

    // 5. Rebuild optimisé par le profil.
    let use_flag = format!("-Cprofile-use={}", merged.display());
    build(
        project,
        &build_cmd,
        &with_tc(vec![("RUSTFLAGS".to_string(), use_flag)]),
    )?;

    // 5 bis. Copie suffixée du binaire (le binaire d'origine reste en place,
    // pour que `[run]` continue de fonctionner).
    let suffix = if toolchain
        .as_deref()
        .map(|t| t.contains("msvc"))
        .unwrap_or(false)
        || cfg!(target_env = "msvc")
    {
        "MSVC"
    } else {
        "PGO"
    };
    let binary = resolve_binary(project, &profile)
        .and_then(|bin| tagged_copy(&bin, suffix).ok());

    // 6. Mesure après.
    let after = runner::measure(&CommandSpec::new(&run_cmd, project), warmup, runs)?;
    let cmp = compare(&before, &after);

    let mut message = if cmp.mad_pct > 5.0 {
        format!(
            "PGO : mesure NON FIABLE (bruit {:.1} % > 5 %) — {:.2} → {:.2} ms",
            cmp.mad_pct, cmp.before_ms, cmp.after_ms
        )
    } else {
        format!(
            "PGO : gain {:+.1} % ({:.2} → {:.2} ms, bruit {:.1} %, MDE {:.1} %)",
            cmp.local_gain_pct, cmp.before_ms, cmp.after_ms, cmp.mad_pct, cmp.mde_pct
        )
    };
    if let Some(b) = &binary {
        message.push_str(&format!(" · binaire : {}", b.display()));
    }

    Ok(PgoOutcome {
        before_ms: cmp.before_ms,
        after_ms: cmp.after_ms,
        gain_pct: cmp.local_gain_pct,
        mad_pct: cmp.mad_pct,
        mde_pct: cmp.mde_pct,
        significant: cmp.significant,
        profdata: Some(merged),
        binary,
        message,
    })
}
