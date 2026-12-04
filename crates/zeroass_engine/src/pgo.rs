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
    let first = first.trim_matches('"');
    let mut p = if std::path::Path::new(first).is_absolute() {
        PathBuf::from(first)
    } else {
        project.join(first)
    };
    if !p.is_file() && cfg!(windows) && p.extension().is_none() {
        p.set_extension("exe");
    }
    if p.is_file() {
        return Some(p);
    }
    discover_binary(project)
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

/// Délai maximal d'une exécution de la charge (le binaire instrumenté est
/// beaucoup plus lent : 30 s était insuffisant).
const RUN_TIMEOUT_SECS: u64 = 300;

/// Envoie un message de progression à l'interface.
fn progress(msg: &str) {
    if let Ok(mut messages) = crate::asmgen::progress_messages().lock() {
        messages.push(msg.to_string());
        let len = messages.len();
        if len > 50 {
            messages.drain(..len - 50);
        }
    }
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

/// Exécute une commande avec un délai maximum ; tue le processus au-delà.
/// Renvoie `(code, sortie, expiré)`.
fn shell_timeout(
    line: &str,
    cwd: &Path,
    envs: &[(String, String)],
    secs: u64,
) -> Result<(i32, String, bool)> {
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
    // Redirection vers des FICHIERS : un tube non lu se remplit (~64 Ko) et le
    // processus bloque en écriture — le scan écrit un résumé volumineux, d'où
    // un interblocage (« bloqué à exécution 1/3 »).
    let stamp = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let out_path = std::env::temp_dir().join(format!("0ass-pgo-{stamp}.out"));
    let err_path = std::env::temp_dir().join(format!("0ass-pgo-{stamp}.err"));
    let out_file = std::fs::File::create(&out_path)
        .with_context(|| format!("création de {}", out_path.display()))?;
    let err_file = std::fs::File::create(&err_path)
        .with_context(|| format!("création de {}", err_path.display()))?;
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out_file))
        .stderr(Stdio::from(err_file));
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("exécution impossible : {line}"))?;
    let start = std::time::Instant::now();
    let (code, timed_out) = loop {
        if let Some(status) = child.try_wait()? {
            break (status.code().unwrap_or(-1), false);
        }
        if start.elapsed().as_secs() >= secs {
            // `child.kill()` ne tue que le shell : sur Windows, tuer l'arbre
            // entier, sinon le programme lancé continue en arrière-plan.
            #[cfg(windows)]
            {
                let _ = Command::new("taskkill")
                    .args(["/PID", &child.id().to_string(), "/T", "/F"])
                    .output();
            }
            let _ = child.kill();
            let _ = child.wait();
            break (-1, true);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let text = format!(
        "{}{}",
        std::fs::read_to_string(&out_path).unwrap_or_default(),
        std::fs::read_to_string(&err_path).unwrap_or_default()
    );
    let _ = std::fs::remove_file(&out_path);
    let _ = std::fs::remove_file(&err_path);
    Ok((code, text, timed_out))
}

fn build(project: &Path, command: &str, envs: &[(String, String)]) -> Result<()> {
    let (code, text) = shell(command, project, envs)?;
    if code != 0 {
        bail!("build en échec (code {code}) :\n{}", tail(&text));
    }
    Ok(())
}

/// Noms de binaires déclarés dans `Cargo.toml` (paquet ou `[[bin]]`).
fn cargo_binary_names(project: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let text = std::fs::read_to_string(project.join("Cargo.toml")).unwrap_or_default();
    let mut section = String::new();
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            section = t.to_string();
            continue;
        }
        if section != "[package]" && section != "[[bin]]" {
            continue;
        }
        if let Some(rest) = t.strip_prefix("name") {
            if let Some(v) = rest.trim_start().strip_prefix('=') {
                let v = v.trim().trim_matches('"');
                if !v.is_empty() && !out.iter().any(|x| x == v) {
                    out.push(v.to_string());
                }
            }
        }
    }
    out
}

/// Trouve le binaire du projet dans `target/release`.
fn discover_binary(project: &Path) -> Option<PathBuf> {
    let release = project.join("target").join("release");
    for name in cargo_binary_names(project) {
        for cand in [release.join(format!("{name}.exe")), release.join(&name)] {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let mut exes: Vec<PathBuf> = std::fs::read_dir(&release)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e == "exe").unwrap_or(false))
        .collect();
    exes.sort();
    if exes.len() == 1 {
        exes.into_iter().next()
    } else {
        None
    }
}

/// Essaie des arguments inoffensifs (`--help`, `--version`…) avec un timeout,
/// et renvoie la ligne de commande retenue.
fn probe_workload(project: &Path, binary: &Path) -> Option<String> {
    for arg in ["--help", "-h", "--version", "-V"] {
        // Exécution directe (pas de shell) : évite les règles de quoting de cmd.
        let mut cmd = Command::new(binary);
        cmd.arg(arg)
            .current_dir(project)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let Ok(mut child) = cmd.spawn() else {
            continue;
        };
        let start = std::time::Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    // Chemin sans espace : pas de guillemets (compatible cmd /C).
                    let base = binary.display().to_string();
                    let base = if base.contains(' ') {
                        format!("\"{base}\"")
                    } else {
                        base
                    };
                    return Some(format!("{base} {arg}"));
                }
                Ok(Some(_)) => break,
                Ok(None) => {
                    if start.elapsed().as_secs() >= 5 {
                        let _ = child.kill();
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }
    None
}

/// Écrit (ou complète) `[run].command` dans `0ass.toml`.
fn write_run_command(project: &Path, command: &str) -> Result<()> {
    let path = project.join("0ass.toml");
    let mut text = std::fs::read_to_string(&path).unwrap_or_else(|_| {
        let name = project
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "projet".into());
        format!(
            "# Profil 0ass généré automatiquement.\n[project]\nname = \"{name}\"\nkind = \"generic\"\nsource_roots = [\".\"]\n"
        )
    });
    let cmd = command.replace('\\', "\\\\").replace('"', "\\\"");
    if text.contains("[run]") {
        let mut out = String::new();
        let mut in_run = false;
        let mut replaced = false;
        for line in text.lines() {
            let t = line.trim();
            if t.starts_with('[') {
                in_run = t == "[run]";
            }
            if in_run && !replaced && t.starts_with("command") {
                out.push_str(&format!("command = \"{cmd}\"\n"));
                replaced = true;
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        text = out;
        if !replaced {
            // [run] existe sans command : on l'ajoute juste après l'en-tête.
            text = text.replace("[run]\n", &format!("[run]\ncommand = \"{cmd}\"\n"));
        }
    } else {
        text.push_str(&format!(
            "\n[run]\ncommand = \"{cmd}\"\nwarmup = 1\nruns = 5\n"
        ));
    }
    std::fs::write(&path, text).with_context(|| format!("écriture de {}", path.display()))?;
    Ok(())
}

/// Lance PGO en **mode capture** : 0ass instrumente le programme puis le lance ;
/// l'utilisateur l'utilise normalement, le quitte, et le profil de cette session
/// réelle sert au rebuild optimisé.
pub fn run_pgo_capture(project: &Path, report_dir: Option<&Path>) -> Result<PgoOutcome> {
    let profile = ProjectProfile::load_or_default(project);
    let Some(toolchain) = pgo_toolchain() else {
        bail!(
            "PGO : aucune toolchain ne fournit `profiler_builtins`. Sous Windows, \
             installe la toolchain MSVC : `rustup toolchain install {PGO_FALLBACK_TOOLCHAIN}`"
        );
    };
    let Some(profdata_tool) = profdata_of(toolchain.as_deref()) else {
        bail!("PGO : llvm-profdata introuvable (`rustup component add llvm-tools-preview`)");
    };
    let binary = resolve_binary(project, &profile)
        .or_else(|| discover_binary(project))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "PGO (capture) : binaire introuvable. Construis le projet \
                 (`cargo build --release`) ou renseigne [build].binary"
            )
        })?;
    let build_cmd = if profile.build.command.trim().is_empty() {
        "cargo build --release".to_string()
    } else {
        profile.build.command.clone()
    };
    let tc_env: Vec<(String, String)> = match &toolchain {
        Some(tc) => vec![("RUSTUP_TOOLCHAIN".to_string(), tc.clone())],
        None => Vec::new(),
    };
    let with_tc = |extra: Vec<(String, String)>| -> Vec<(String, String)> {
        let mut all = tc_env.clone();
        all.extend(extra);
        all
    };

    let work = match report_dir {
        Some(dir) => dir.join("pgo"),
        None => project.join("target").join("0ass-pgo"),
    };
    let prof_dir = work.join("profraw");
    let _ = std::fs::remove_dir_all(&prof_dir);
    std::fs::create_dir_all(&prof_dir)?;

    // Sauvegarde du binaire d'origine (restauration si le gain n'est pas probant).
    let backup = work.join("binary-original");
    std::fs::copy(&binary, &backup)
        .with_context(|| format!("sauvegarde de {}", binary.display()))?;

    // 1. Mesure de référence (seulement si une charge [run] existe).
    let measure_cmd = profile.run.command.trim().to_string();
    let warmup = profile.run.warmup.max(1);
    let runs = profile.run.runs.max(10);
    let before = if measure_cmd.is_empty() {
        None
    } else {
        progress("PGO (capture) : build de référence…");
        build(project, &build_cmd, &with_tc(vec![]))?;
        progress("PGO (capture) : mesure de référence…");
        Some(runner::measure(
            &CommandSpec::new(&measure_cmd, project),
            warmup,
            runs,
        )?)
    };

    // 2. Build instrumenté.
    progress("PGO (capture) : build instrumenté…");
    let gen_flag = format!("-Cprofile-generate={}", prof_dir.display());
    build(
        project,
        &build_cmd,
        &with_tc(vec![("RUSTFLAGS".to_string(), gen_flag)]),
    )?;

    // 3. Capture : on lance le programme pour l'utilisateur.
    progress("PGO (capture) : à vous — utilisez le programme, puis quittez-le…");
    eprintln!(
        "PGO (capture) : utilisez le programme, puis quittez-le. \
         Le profil de cette session servira à l'optimisation."
    );
    let mut cmd = Command::new(&binary);
    cmd.current_dir(project)
        .env("LLVM_PROFILE_FILE", prof_dir.join("capture-%p.profraw"));
    for (k, v) in &tc_env {
        cmd.env(k, v);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
        cmd.creation_flags(CREATE_NEW_CONSOLE);
    }
    let status = cmd
        .status()
        .with_context(|| format!("lancement de {}", binary.display()))?;
    if !status.success() {
        // Une sortie non nulle n'est pas bloquante : le profil peut rester valable.
        eprintln!("PGO (capture) : le programme s'est terminé avec {status}");
    }

    // 4. Fusion du profil.
    progress("PGO (capture) : fusion du profil…");
    let mut profraw: Vec<PathBuf> = std::fs::read_dir(&prof_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e == "profraw").unwrap_or(false))
        .collect();
    profraw.sort();
    if profraw.is_empty() {
        // Rien n'a été exécuté : on restaure et on s'arrête.
        let _ = std::fs::copy(&backup, &binary);
        bail!("PGO (capture) : aucun profil collecté (le programme n'a rien exécuté ?)");
    }
    let merged = work.join("merged.profdata");
    let mut merge = Command::new(&profdata_tool);
    merge.arg("merge").arg("-o").arg(&merged);
    for f in &profraw {
        merge.arg(f);
    }
    let out = merge
        .output()
        .with_context(|| "llvm-profdata introuvable")?;
    if !out.status.success() {
        let _ = std::fs::copy(&backup, &binary);
        bail!(
            "llvm-profdata merge a échoué :\n{}",
            tail(&String::from_utf8_lossy(&out.stderr))
        );
    }

    // 5. Rebuild optimisé.
    progress("PGO (capture) : rebuild optimisé…");
    let use_flag = format!("-Cprofile-use={}", merged.display());
    if let Err(e) = build(
        project,
        &build_cmd,
        &with_tc(vec![("RUSTFLAGS".to_string(), use_flag)]),
    ) {
        let _ = std::fs::copy(&backup, &binary);
        bail!("rebuild PGO en échec, binaire restauré : {e}");
    }

    // 6. Copie suffixée.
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
    let mut tagged = tagged_copy(&binary, suffix).ok();

    // 7. Mesure après + décision.
    let mut message;
    let mut gain = 0.0;
    let mut mad = 0.0;
    let mut mde = 0.0;
    let mut before_ms = 0.0;
    let mut after_ms = 0.0;
    let mut significant = false;
    if let Some(before) = before {
        progress("PGO (capture) : mesure finale…");
        let after = runner::measure(&CommandSpec::new(&measure_cmd, project), warmup, runs)?;
        let cmp = compare(&before, &after);
        before_ms = cmp.before_ms;
        after_ms = cmp.after_ms;
        gain = cmp.local_gain_pct;
        mad = cmp.mad_pct;
        mde = cmp.mde_pct;
        significant = cmp.significant;
        let reliable = cmp.mad_pct <= 5.0;
        if !reliable || !cmp.significant || cmp.local_gain_pct <= 0.0 {
            // Restauration : le profil n'apporte rien de prouvé.
            std::fs::copy(&backup, &binary)
                .with_context(|| format!("restauration de {}", binary.display()))?;
            if let Some(t) = &tagged {
                let _ = std::fs::remove_file(t);
            }
            tagged = None;
            message = if !reliable {
                format!(
                    "PGO (capture) : mesure NON FIABLE (bruit {:.1} %) — binaire restauré",
                    cmp.mad_pct
                )
            } else if !cmp.significant {
                format!(
                    "PGO (capture) : gain {:+.1} % sous le seuil (MDE {:.1} %) — binaire restauré",
                    cmp.local_gain_pct, cmp.mde_pct
                )
            } else {
                format!(
                    "PGO (capture) : régression {:+.1} % — binaire restauré",
                    cmp.local_gain_pct
                )
            };
        } else {
            message = format!(
                "PGO (capture) : gain {:+.1} % ({:.2} → {:.2} ms, bruit {:.1} %, MDE {:.1} %)",
                cmp.local_gain_pct, cmp.before_ms, cmp.after_ms, cmp.mad_pct, cmp.mde_pct
            );
        }
    } else {
        message =
            "PGO (capture) : profil appliqué (gain non mesuré : aucune charge [run])".to_string();
    }

    if let Some(t) = &tagged {
        if std::path::Path::new(t).is_file() {
            message.push_str(&format!(" · binaire : {}", t.display()));
        }
    }

    Ok(PgoOutcome {
        before_ms,
        after_ms,
        gain_pct: gain,
        mad_pct: mad,
        mde_pct: mde,
        significant,
        profdata: Some(merged),
        binary: tagged,
        message,
    })
}

/// Lance PGO de bout en bout.
pub fn run_pgo(project: &Path, report_dir: Option<&Path>) -> Result<PgoOutcome> {
    let mut profile = ProjectProfile::load_or_default(project);
    let mut run_cmd = profile.run.command.trim().to_string();
    // Pas de charge : on tente de la découvrir automatiquement.
    let mut auto_run = false;
    if run_cmd.is_empty() {
        let mut binary = discover_binary(project);
        if binary.is_none() {
            // Aucun binaire : on construit une première fois pour le découvrir.
            let _ = build(project, "cargo build --release", &[]);
            binary = discover_binary(project);
        }
        let binary = binary.ok_or_else(|| {
            anyhow::anyhow!(
                "PGO : aucun [run] et aucun binaire dans target/release. \
                 Lance `cargo build --release` puis réessaie, ou renseigne [run].command"
            )
        })?;
        let line = probe_workload(project, &binary).ok_or_else(|| {
            anyhow::anyhow!(
                "PGO : aucun [run] et {} ne répond pas à --help/--version (programme \
                 interactif ?). Renseigne [run].command dans 0ass.toml",
                binary.display()
            )
        })?;
        write_run_command(project, &line)?;
        run_cmd = line;
        auto_run = true;
        profile = ProjectProfile::load_or_default(project);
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
    let runs = if auto_run {
        profile.run.runs.clamp(5, 10)
    } else {
        profile.run.runs.max(10)
    };

    let work = match report_dir {
        Some(dir) => dir.join("pgo"),
        None => project.join("target").join("0ass-pgo"),
    };
    let prof_dir = work.join("profraw");
    let _ = std::fs::remove_dir_all(&prof_dir);
    std::fs::create_dir_all(&prof_dir)
        .with_context(|| format!("création de {}", prof_dir.display()))?;

    // 1. Référence : build normal (généralement déjà en cache) + mesure.
    progress("PGO : build de référence…");
    build(project, &build_cmd, &with_tc(vec![]))?;
    progress("PGO : mesure de référence…");
    let before = runner::measure(&CommandSpec::new(&run_cmd, project), warmup, runs)?;

    // 2. Build instrumenté.
    progress("PGO : build instrumenté…");
    let gen_flag = format!("-Cprofile-generate={}", prof_dir.display());
    build(
        project,
        &build_cmd,
        &with_tc(vec![("RUSTFLAGS".to_string(), gen_flag)]),
    )?;

    // 3. Exécution de la charge → .profraw.
    //    Une seule exécution suffit à collecter les compteurs du profil (la
    //    mesure avant/après garde `runs`). Le binaire instrumenté étant lent,
    //    c'est le minimum possible.
    let profile_runs = 1usize;
    for i in 0..profile_runs {
        progress(&format!("PGO : exécution {}/{}…", i + 1, profile_runs));
        let file = prof_dir.join("run-%p.profraw");
        let (code, text, timed_out) = shell_timeout(
            &run_cmd,
            project,
            &with_tc(vec![(
                "LLVM_PROFILE_FILE".to_string(),
                file.to_string_lossy().to_string(),
            )]),
            RUN_TIMEOUT_SECS,
        )?;
        if timed_out {
            bail!(
                "la charge [run] ne s'est pas terminée en {RUN_TIMEOUT_SECS} s. \
                 Programme interactif ? Renseigne une commande non interactive dans [run]"
            );
        }
        if code != 0 {
            bail!("la charge [run] a échoué (code {code}) :\n{}", tail(&text));
        }
    }

    // 4. Fusion du profil.
    progress("PGO : fusion du profil…");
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
    let out = merge
        .output()
        .with_context(|| "llvm-profdata introuvable")?;
    if !out.status.success() {
        bail!(
            "llvm-profdata merge a échoué :\n{}",
            tail(&String::from_utf8_lossy(&out.stderr))
        );
    }

    // 5. Rebuild optimisé par le profil.
    progress("PGO : rebuild optimisé…");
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
    let binary = resolve_binary(project, &profile).and_then(|bin| tagged_copy(&bin, suffix).ok());

    // 6. Mesure après.
    progress("PGO : mesure finale…");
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
    if auto_run {
        message.push_str(&format!(
            " · [run] auto-généré : {run_cmd} (profil approximatif)"
        ));
    }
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

// ---------------------------------------------------------------------------
// Profilage par compteurs PGO
// ---------------------------------------------------------------------------

/// Profilage par compteurs PGO : part estimée du runtime par fonction, en %.
///
/// Le profil d'instrumentation donne, par symbole, le **compteur de bloc le
/// plus élevé** (nombre d'exécutions du bloc le plus chaud). C'est une
/// approximation **mesurée** de la part de runtime : bien meilleure que le
/// score statique, moins juste qu'un échantillonnage temporel.
///
/// Le binaire normal est restauré après la capture (sinon le projet resterait
/// instrumenté, donc lent).
pub fn share_by_function(
    project: &Path,
    report_dir: Option<&Path>,
) -> Result<std::collections::BTreeMap<String, f64>> {
    let profile = ProjectProfile::load_or_default(project);
    let run_cmd = profile.run.command.trim().to_string();
    if run_cmd.is_empty() {
        bail!("profilage : [run].command est vide");
    }
    let Some(toolchain) = pgo_toolchain() else {
        bail!(
            "profilage : aucune toolchain ne fournit `profiler_builtins`. \
             Sous Windows, installe {PGO_FALLBACK_TOOLCHAIN}"
        );
    };
    let Some(profdata_tool) = profdata_of(toolchain.as_deref()) else {
        bail!("profilage : llvm-profdata introuvable (`rustup component add llvm-tools-preview`)");
    };
    let build_cmd = if profile.build.command.trim().is_empty() {
        "cargo build --release".to_string()
    } else {
        profile.build.command.clone()
    };
    let tc_env: Vec<(String, String)> = match &toolchain {
        Some(tc) => vec![("RUSTUP_TOOLCHAIN".to_string(), tc.clone())],
        None => Vec::new(),
    };
    let with_tc = |extra: Vec<(String, String)>| -> Vec<(String, String)> {
        let mut all = tc_env.clone();
        all.extend(extra);
        all
    };

    let work = match report_dir {
        Some(dir) => dir.join("profile"),
        None => project.join("target").join("0ass-profile"),
    };
    let prof_dir = work.join("profraw");
    let _ = std::fs::remove_dir_all(&prof_dir);
    std::fs::create_dir_all(&prof_dir)
        .with_context(|| format!("création de {}", prof_dir.display()))?;

    // 1. Build instrumenté.
    progress("Profilage : build instrumenté…");
    build(
        project,
        &build_cmd,
        &with_tc(vec![(
            "RUSTFLAGS".to_string(),
            format!("-Cprofile-generate={}", prof_dir.display()),
        )]),
    )?;

    // 2. Exécution de la charge → .profraw.
    progress("Profilage : exécution de la charge…");
    let file = prof_dir.join("run-%p.profraw");
    let (code, text, timed_out) = shell_timeout(
        &run_cmd,
        project,
        &with_tc(vec![(
            "LLVM_PROFILE_FILE".to_string(),
            file.to_string_lossy().to_string(),
        )]),
        RUN_TIMEOUT_SECS,
    )?;
    if timed_out {
        // Toujours restaurer le binaire, même en cas d'échec.
        let _ = build(project, &build_cmd, &with_tc(vec![]));
        bail!(
            "profilage : la charge [run] ne s'est pas terminée en {RUN_TIMEOUT_SECS} s. \
             Programme interactif ? Renseigne une commande non interactive dans [run]"
        );
    }
    if code != 0 {
        let _ = build(project, &build_cmd, &with_tc(vec![]));
        bail!(
            "profilage : la charge [run] a échoué (code {code}) :\n{}",
            tail(&text)
        );
    }

    // 3. Restaure un binaire non instrumenté.
    progress("Profilage : restauration du binaire…");
    build(project, &build_cmd, &with_tc(vec![]))?;

    // 4. Fusion du profil.
    let mut profraw: Vec<PathBuf> = std::fs::read_dir(&prof_dir)?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|e| e == "profraw").unwrap_or(false))
        .collect();
    profraw.sort();
    if profraw.is_empty() {
        bail!("profilage : aucun fichier .profraw généré (la charge a-t-elle tourné ?)");
    }
    let merged = work.join("merged.profdata");
    let mut merge = Command::new(&profdata_tool);
    merge.arg("merge").arg("-o").arg(&merged);
    for f in &profraw {
        merge.arg(f);
    }
    let out = merge
        .output()
        .with_context(|| "llvm-profdata introuvable")?;
    if !out.status.success() {
        bail!(
            "profilage : llvm-profdata merge a échoué :\n{}",
            tail(&String::from_utf8_lossy(&out.stderr))
        );
    }

    // 5. Lecture des compteurs par fonction.
    let out = Command::new(&profdata_tool)
        .args(["show", "--topn=1000000"])
        .arg(&merged)
        .output()
        .with_context(|| "llvm-profdata show introuvable")?;
    if !out.status.success() {
        bail!(
            "profilage : llvm-profdata show a échoué :\n{}",
            tail(&String::from_utf8_lossy(&out.stderr))
        );
    }
    Ok(parse_share_output(&String::from_utf8_lossy(&out.stdout)))
}

/// Parse la sortie de `llvm-profdata show --topn=N` et normalise en parts (%).
///
/// Lignes attendues : `  <symbole>, max count = <n>`.
pub fn parse_share_output(text: &str) -> std::collections::BTreeMap<String, f64> {
    let mut raw: std::collections::BTreeMap<String, f64> = std::collections::BTreeMap::new();
    for line in text.lines() {
        let Some((symbol, count)) = line.trim().rsplit_once(", max count = ") else {
            continue;
        };
        let Ok(count) = count.trim().parse::<f64>() else {
            continue;
        };
        if count <= 0.0 {
            continue;
        }
        let Some(name) = function_name(symbol) else {
            continue;
        };
        // Un même nom peut apparaître dans plusieurs unités de compilation :
        // on garde le maximum pour ne pas double-compter.
        let slot = raw.entry(name).or_insert(0.0);
        if count > *slot {
            *slot = count;
        }
    }
    let total: f64 = raw.values().sum();
    if total <= 0.0 {
        return raw;
    }
    raw.into_iter()
        .map(|(name, count)| (name, count / total * 100.0))
        .collect()
}

/// Nom de fonction à partir d'un symbole manglé (`_ZN…` ou `_RN…`).
fn function_name(symbol: &str) -> Option<String> {
    // Symbole local : `crate-hash-cgu.0;_RNv…` → garder la partie après `;`.
    let symbol = symbol.rsplit(';').next().unwrap_or(symbol).trim();
    let demangled = match rustc_demangle::try_demangle(symbol) {
        Ok(d) => format!("{d:#}"),
        Err(_) => symbol.to_string(),
    };
    // Retire les génériques puis ne garde que le dernier segment de chemin.
    let base = demangled.split('<').next().unwrap_or(&demangled);
    let segment = base.rsplit("::").next().unwrap_or(base).trim();
    if segment.is_empty() || segment.starts_with("{{") {
        None
    } else {
        Some(segment.to_string())
    }
}

#[cfg(test)]
mod share_tests {
    use super::*;

    #[test]
    fn share_output_is_normalized() {
        let text = "Top 2 functions with the largest internal block counts: \n  \
                    main.f62895c4d347203b-cgu.0;_RNvCsl8imeE7Hi1r_4main3hot, max count = 1000\n  \
                    main.f62895c4d347203b-cgu.0;_RNvCsl8imeE7Hi1r_4main4cold, max count = 1\n";
        let shares = parse_share_output(text);
        let hot = shares.get("hot").copied().unwrap_or(0.0);
        let cold = shares.get("cold").copied().unwrap_or(0.0);
        assert!(hot > 99.0, "part de hot : {hot}");
        assert!(cold < 1.0, "part de cold : {cold}");
    }

    #[test]
    fn share_output_ignores_null_counts() {
        let text = "  foo, max count = 0\n  bar, max count = 3\n";
        let shares = parse_share_output(text);
        assert!(!shares.contains_key("foo"));
        assert!((shares["bar"] - 100.0).abs() < 1e-6);
    }
}
