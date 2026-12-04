//! Génération d'une implémentation en assembleur pour un candidat.
//!
//! Le principe est celui du projet : **on ne casse jamais le code**.

mod api;
mod batch;
mod build;
mod extract;
mod parse;
mod rewrite;

pub use api::*;
pub use batch::*;
pub use build::*;
pub use extract::*;
pub use parse::*;
pub use rewrite::*;

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use zeroass_core::profile::ProjectProfile;

/// Réglages de génération assembleur, lus depuis le profil du projet.
///
/// Remplace l'ancien état global (`Mutex` statiques) : la configuration est
/// explicite, passée aux fonctions, et donc testable sans effet de bord.
#[derive(Debug, Clone, Default)]
pub struct GenConfig {
    /// Jeu d'instructions demandé (`None` ou `generic` = portable).
    pub target_cpu: Option<String>,
    /// Repli portable conservé (compilé mais jamais exécuté).
    pub keep_fallback: bool,
}

impl GenConfig {
    /// Construit la configuration depuis le profil du projet.
    pub fn from_profile(profile: &ProjectProfile) -> Self {
        GenConfig {
            target_cpu: profile.asm.target_cpu.clone(),
            keep_fallback: profile.asm.keep_fallback,
        }
    }

    /// Vrai si l'asm cible un jeu d'instructions plus large que le x86-64
    /// générique (nécessite une détection à l'exécution + repli).
    pub fn native_enabled(&self) -> bool {
        self.target_cpu
            .as_deref()
            .map(|v| v != "generic")
            .unwrap_or(false)
    }
}

static PROGRESS_MSGS: OnceLock<Arc<Mutex<Vec<String>>>> = OnceLock::new();

pub fn progress_messages() -> Arc<Mutex<Vec<String>>> {
    PROGRESS_MSGS
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone()
}

pub fn clear_progress_messages() {
    if let Some(p) = PROGRESS_MSGS.get() {
        if let Ok(mut msgs) = p.lock() {
            msgs.clear();
        }
    }
}

/// Résultat de la génération.
#[derive(Debug, Clone)]
pub struct AsmOutcome {
    /// Message lisible.
    pub message: String,
    /// Chemin du fichier assembleur généré (dans le rapport).
    pub asm_file: PathBuf,
    /// Architecture ciblée.
    pub arch: String,
}

/// Signature analysée d'une fonction.
#[derive(Debug, Clone)]
pub struct FnSig {
    /// Visibilité (`pub`, etc.).
    pub vis: String,
    /// Fonction unsafe ?
    pub is_unsafe: bool,
    /// Fonction async ?
    pub is_async: bool,
    /// Fonction const ?
    pub is_const: bool,
    /// Fonction générique ?
    pub is_generic: bool,
    /// Nom de la fonction.
    pub name: String,
    /// Paramètres complets (`nom: Type`).
    pub params: Vec<String>,
    /// Noms des paramètres.
    pub args: Vec<String>,
    /// Type de retour précédé de ` -> ` (vide si `()`).
    pub ret: String,
    /// Corps complet, accolades comprises.
    pub body: String,
}

/// Une fonction dont on a généré l'implémentation assembleur.
#[derive(Debug, Clone)]
pub struct GenFn {
    /// Nom de la fonction d'origine.
    pub fn_name: String,
    /// Symbole assembleur dédié.
    pub symbol: String,
    /// Corps assembleur (instructions + ret).
    pub body: String,
    /// Données référencées (pool de constantes : chaînes, tables de saut…),
    /// extraites séparément pour être émises via `global_asm!`.
    pub data: String,
    /// Appels externes restés non résolus (vide = fonction autonome).
    pub external: Vec<String>,
    /// Shims pour les fonctions du projet appelées par l'asm mais non converties :
    /// `(symbole manglé, nom du shim, source Rust du shim)`.
    pub project_shims: Vec<(String, String, String)>,
    /// Bornes de la fonction dans la source (0-based, end exclusive).
    pub start: usize,
    pub end: usize,
    /// Signature analysée.
    pub sig: FnSig,
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_simple_fn_signature() {
        let sig = parse_fn("pub fn calculer(a: i32, b: i32) -> i32 { a + b }").unwrap();
        assert_eq!(sig.name, "calculer");
        assert!(!sig.is_async);
        assert!(!sig.is_const);
        assert!(!sig.is_generic);
        assert_eq!(sig.params.len(), 2);
        assert_eq!(sig.ret, " -> i32");
    }

    #[test]
    fn rejects_async_fn() {
        let sig = parse_fn("pub async fn charger() -> String { String::new() }");
        assert!(sig.is_some() && sig.unwrap().is_async);
    }

    #[test]
    fn strip_all_portable_removes_suffixes() {
        assert_eq!(strip_all_portable("calculer"), "calculer");
        assert_eq!(strip_all_portable("calculer_portable"), "calculer");
        assert_eq!(strip_all_portable("calculer_portable_portable"), "calculer");
    }

    #[test]
    fn defs_closure_resolves_nested_type_references() {
        let src = "pub struct SearchOutcome {\n    pub hits: Vec<Hit>,\n}\npub struct Hit {\n    pub id: String,\n}\n";
        let defs = extract_defs_closure(src, &["SearchOutcome".to_string()]);
        assert!(defs.contains("struct SearchOutcome"), "{defs}");
        assert!(defs.contains("struct Hit"), "dépendance manquante : {defs}");
    }

    #[test]
    fn defs_closure_does_not_duplicate_types() {
        let src = "pub struct SearchOutcome {\n    pub hits: Vec<Hit>,\n}\npub struct Hit {\n    pub id: String,\n}\npub struct Hit {\n    pub id: String,\n}\n";
        let defs = extract_defs_closure(src, &["SearchOutcome".to_string()]);
        let hit_count = defs.matches("struct Hit").count();
        assert_eq!(hit_count, 1, "Hit ne doit pas être dupliqué : {defs}");
        assert!(defs.contains("struct SearchOutcome"), "{defs}");
    }

    #[test]
    fn extract_missing_function_parses_stderr() {
        let stderr = "error[E0425]: cannot find function `git_text` in this scope\n";
        assert_eq!(
            extract_missing_function(stderr),
            Some("git_text".to_string())
        );
    }

    #[test]
    fn extract_missing_modules_parses_stderr() {
        let stderr = "error[E0433]: cannot find `mods` in the crate root\n";
        assert_eq!(extract_missing_modules(stderr), vec!["mods".to_string()]);
    }

    #[test]
    fn asm_braces_are_escaped_for_templates() {
        // `asm!`/`global_asm!` interprètent `{` et `}` : elles doivent être doublées.
        assert_eq!(asm_string_literal("mov {rax}"), "\"mov {{rax}}\"");
        assert_eq!(asm_string_block("a{b}c"), "\"a{{b}}c\"");
    }

    #[test]
    fn culprit_is_located_from_rustc_error() {
        use std::collections::BTreeMap;
        let dir = std::env::temp_dir().join(format!("0ass-culprit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.rs");
        let original = "fn a() {}\n\nfn b() {}\n".to_string();
        std::fs::write(&file, &original).unwrap();
        let sig = parse_fn("fn b() {}").unwrap();
        let shim = "\n\n// 0ass (lot) : shim temporaire d'extraction.\n#[no_mangle]\npub extern \"C\" fn _0assx_A1() {}\n";
        let item = BatchItem {
            id: "A1".into(),
            name: "b".into(),
            file: file.clone(),
            sig,
            shim: shim.to_string(),
            insert: original.len(),
        };
        let mut originals = BTreeMap::new();
        originals.insert(file.clone(), original.clone());

        // Ligne de l'erreur au cœur du shim.
        let injected = format!("{original}{shim}");
        let pos = injected.find("_0assx_A1").unwrap();
        let line = injected[..pos].matches('\n').count() + 1;
        let err = format!(
            "error: expected one of `!`\n  --> {}:{line}:5\n",
            file.display()
        );
        assert_eq!(
            culprit_from_error(&err, &[&item], &originals),
            Some("A1".to_string())
        );
        // Une ligne hors du shim ne désigne personne.
        let err2 = format!("error: x\n  --> {}:1:1\n", file.display());
        assert_eq!(culprit_from_error(&err2, &[&item], &originals), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extraction_keeps_all_return_blocks() {
        let asm = "sym:\n\tjne .LBB0_2\n\txorl %eax, %eax\n\tretq\n.LBB0_2:\n\tmovq $1, %rax\n\tretq\n.size sym, .-sym\n";
        let body = extract_function_asm(asm, "sym").unwrap();
        assert!(body.contains(".LBB0_2"), "{body}");
        assert_eq!(body.matches("retq").count(), 2, "{body}");
        assert!(!body.contains(".size"), "{body}");
    }

    #[test]
    fn naked_block_uniquifies_labels_and_flags_att() {
        let block = naked_asm_block(
            "\tje .LBB0_1\n\txorl %eax, %eax\n.LBB0_1:\n\tretq",
            "foo_0ass_asm",
        );
        assert!(block.contains("_0ass_foo_0ass_asm_BB0_1"), "{block}");
        assert!(block.contains("options(att_syntax)"), "{block}");
    }

    #[test]
    fn line_start_is_byte_accurate_with_crlf() {
        // a \r \n b b \r \n c c c \r \n
        let src = "a\r\nbb\r\nccc\r\n";
        assert_eq!(line_start(src, 0), 0);
        assert_eq!(line_start(src, 1), 3);
        assert_eq!(line_start(src, 2), 7);
    }

    #[test]
    fn replacement_is_well_formed_and_has_no_pubfn() {
        let sig = parse_fn("pub fn f(a: i32) -> i32 { a + 1 }").unwrap();
        let entry = GenFn {
            fn_name: "f".into(),
            symbol: "f_0ass_asm".into(),
            body: "\tmovl %edi, %eax\n\tretq".into(),
            data: String::new(),
            external: Vec::new(),
            project_shims: Vec::new(),
            start: 0,
            end: 1,
            sig,
        };
        let out = build_replacement(&entry, "x86_64", &GenConfig::default());
        assert!(!out.contains("pubfn"), "{out}");
        assert!(out.contains("pub fn f("), "{out}");
        assert!(out.contains("#[unsafe(naked)]"), "{out}");
        assert!(out.contains("core::arch::naked_asm!"), "{out}");
        assert!(out.contains("f_0ass_asm(a)"), "{out}");
        assert!(
            out.contains("#[cfg(not(target_arch = \"x86_64\"))]"),
            "{out}"
        );
    }

    #[test]
    fn test_functions_are_not_rewritable() {
        let src = "#[test]\nfn t() { let mut x = 0; for i in 0..3 { x += i; } }\n\npub fn f() { let mut x = 0; for i in 0..3 { x += i; } }\n";
        assert!(
            !is_rewritable("t", 2, 2, src),
            "la fonction de test doit être exclue"
        );
        assert!(
            is_rewritable("f", 4, 4, src),
            "la fonction normale doit rester"
        );
    }

    #[test]
    fn cfg_test_attribute_is_detected() {
        let src = "#[cfg(test)]\nfn helper() { let mut x = 0; for i in 0..3 { x += i; } }\n";
        assert!(is_test_fn(&src.lines().collect::<Vec<_>>(), 1));
    }

    #[test]
    fn strip_shim_restores_bytes_exactly() {
        let original = "pub fn f() -> u32 {\r\n    1\r\n}\r\n";
        let marker = &shim_markers()[0];
        let with_shim =
            format!("{original}\n\n{marker} x\n#[no_mangle]\npub extern \"C\" fn f() {{}}\n");
        assert_eq!(strip_shim(&with_shim), original, "CRLF doit être préservé");
        assert_eq!(strip_shim(original), original, "sans shim, inchangé");
    }

    #[test]
    fn strip_shim_ignores_marker_inside_source_string() {
        // Régression : le marqueur apparaissant dans une chaîne ne doit JAMAIS
        // tronquer le fichier (incident lors d'un export de 0ass par lui-même).
        let marker = &shim_markers()[0];
        let src = format!("const M: &str = \"{marker}\";\n\npub fn f() {{}}\n");
        assert_eq!(strip_shim(&src), src);
    }

    #[test]
    fn strip_shim_removes_batch_marker_too() {
        let original = "pub fn f() {}\n";
        let marker = &shim_markers()[1];
        let with_shim =
            format!("{original}\n\n{marker}\n#[no_mangle]\npub extern \"C\" fn _0assx_A1() {{}}\n");
        assert_eq!(strip_shim(&with_shim), original);
    }

    #[test]
    fn extraction_strips_unwind_directives() {
        let asm = "sym:\n\t.seh_proc sym\n\t.seh_pushreg %rbx\n\tpushq %rbx\n\t.seh_endprologue\n\tretq\n\t.cfi_endproc\n\t.loc 1 2 0\n.Lfunc_end0:\n\t.size sym, .-sym\n";
        let body = extract_function_asm(asm, "sym").unwrap();
        assert!(!body.contains(".seh_"), "{body}");
        assert!(!body.contains(".cfi_"), "{body}");
        assert!(!body.contains(".loc"), "{body}");
        assert!(body.contains("pushq %rbx"), "{body}");
        assert!(body.contains("retq"), "{body}");
        assert!(!body.contains(".size"), "{body}");
    }
}
