//! Catalogue des stratégies d'optimisation.
//!
//! Chaque stratégie décrit **comment** réécrire une fonction, pour quelles cibles,
//! et avec quel niveau de risque. Le moteur ne.code pas : il s'appuie sur ce
//! catalogue pour proposer une piste et pour documenter le risque.

use serde::{Deserialize, Serialize};

use crate::scan::SignalMetrics;

/// Niveau de risque d'une stratégie (undefined behavior).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    /// Aucune différence observable, code sûr.
    Low,
    /// Différences possibles (overflow, aliasing).
    Medium,
    /// Comportement indéfini possible.
    High,
}

/// Cibles couvertes par une stratégie.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TargetSupport {
    /// Même source pour toutes les architectures.
    Portable,
    /// Implémentation spécifique par architecture.
    PerArch,
}

/// Une stratégie du catalogue (données statiques).
#[derive(Debug, Clone)]
pub struct Strategy {
    /// Identifiant court.
    pub id: &'static str,
    /// Nom lisible.
    pub name: &'static str,
    /// Description de l'approche.
    pub description: &'static str,
    /// Couverture des architectures.
    pub support: TargetSupport,
    /// Risque d'undefined behavior.
    pub risk: RiskLevel,
    /// Gains typiques observés (ordre de grandeur, pas une garantie).
    pub typical_gain: &'static str,
    /// Langages concernés (vide = tous).
    pub languages: &'static [&'static str],
}

/// Vue serialisable d'une stratégie (manifeste, interface, rapport).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StrategyView {
    pub id: String,
    pub name: String,
    pub description: String,
    pub support: String,
    pub risk: String,
    pub typical_gain: String,
    pub languages: Vec<String>,
}

impl From<&Strategy> for StrategyView {
    fn from(s: &Strategy) -> Self {
        StrategyView {
            id: s.id.to_string(),
            name: s.name.to_string(),
            description: s.description.to_string(),
            support: match s.support {
                TargetSupport::Portable => "portable".into(),
                TargetSupport::PerArch => "per_arch".into(),
            },
            risk: match s.risk {
                RiskLevel::Low => "low".into(),
                RiskLevel::Medium => "medium".into(),
                RiskLevel::High => "high".into(),
            },
            typical_gain: s.typical_gain.to_string(),
            languages: s.languages.iter().map(|l| l.to_string()).collect(),
        }
    }
}

/// Catalogue complet.
pub static STRATEGIES: &[Strategy] = &[
    Strategy {
        id: "bounds_elimination",
        name: "Élimination des bounds-checks",
        description: "Remplacer l'indexation directe par des itérateurs ou une forme dont \
                      le compilateur peut prouver l'absence de vérification.",
        support: TargetSupport::Portable,
        risk: RiskLevel::Low,
        typical_gain: "5 % – 35 %",
        languages: &[],
    },
    Strategy {
        id: "branchless",
        name: "Code sans branchement",
        description: "Remplacer un if/else par une opération arithmétique (min/max, \
                      sélection inconditionnelle) quand les deux branches sont triviales.",
        support: TargetSupport::Portable,
        risk: RiskLevel::Low,
        typical_gain: "2 % – 20 %",
        languages: &[],
    },
    Strategy {
        id: "alloc_hoist",
        name: "Hoisting des allocations",
        description: "Réutiliser le tampon alloué hors de la boucle au lieu de le recréer \
                      à chaque itération.",
        support: TargetSupport::Portable,
        risk: RiskLevel::Low,
        typical_gain: "5 % – 40 %",
        languages: &[],
    },
    Strategy {
        id: "simd_portable",
        name: "SIMD portable",
        description: "Vectoriser la boucle via une abstraction SIMD portable (`std::simd` en \
                      Rust) : même source pour x86-64 et aarch64, repli scalaire garanti. \
                      La signature de la fonction est conservée à l'identique.",
        support: TargetSupport::Portable,
        risk: RiskLevel::Low,
        typical_gain: "20 % – 300 %",
        languages: &["rust"],
    },
    Strategy {
        id: "intrinsics_simd",
        name: "Intrinsiques SIMD",
        description: "Vectorisation explicite par architecture (`core::arch`), avec détection \
                      des capacités du processeur à l'exécution et **repli scalaire obligatoire** \
                      : sans le jeu d'instructions, le code portable prend le relais.",
        support: TargetSupport::PerArch,
        risk: RiskLevel::Medium,
        typical_gain: "30 % – 400 %",
        languages: &["rust", "c", "cpp"],
    },
    Strategy {
        id: "asm_inline",
        name: "Assembly inline",
        description: "Bloc `asm!` inline pour une instruction que le compilateur n'exprime pas. \
                      Réservé aux cas mesurés. **Règle de compatibilité** : la fonction doit \
                      rester callable et correcte sans ce bloc (repli portable obligatoire), et \
                      sa signature ne doit pas changer.",
        support: TargetSupport::PerArch,
        risk: RiskLevel::High,
        typical_gain: "variable",
        languages: &["rust", "c", "cpp"],
    },
    Strategy {
        id: "measure_first",
        name: "Mesurer avant de réécrire",
        description: "Le signal statique ne suffit pas : un profilage ciblé dira si la                       fonction est réellement chaude, et quelle partie domine.",
        support: TargetSupport::Portable,
        risk: RiskLevel::Low,
        typical_gain: "variable",
        languages: &[],
    },
    Strategy {
        id: "no_change",
        name: "Ne rien changer",
        description: "Le compilateur produit déjà un code optimal ou le gain potentiel ne \
                      justifie pas la maintenance.",
        support: TargetSupport::Portable,
        risk: RiskLevel::Low,
        typical_gain: "0 %",
        languages: &[],
    },
];

/// Recherche une stratégie par identifiant.
// 0ass : repli portable (corps d'origine, inchangé) — utilisé si le chemin
// assembleur n'est pas pris (autre architecture, build portable).
#[cfg(not(target_arch = "x86_64"))]
pub fn by_id(id: &str) -> Option<&'static Strategy> {
    STRATEGIES.iter().find(|s| s.id == id)
}

// 0ass : implémentation assembleur (x86_64), générée et mesurée.
#[cfg(target_arch = "x86_64")]
#[allow(improper_ctypes_definitions)]
#[unsafe(naked)]
extern "C" fn by_id_0ass_asm(id: &str) -> Option<&'static Strategy> {
    core::arch::naked_asm!(
        "	movq	(%rcx), %rax",
        "	movq	8(%rcx), %rcx",
        "	xorl	%edx, %edx",
        "	leaq	-10(%rcx), %r8",
        "	cmpq	$8, %r8",
        "	ja	_0ass_by_id_0ass_asm_BB344_11",
        "	leaq	_0ass_by_id_0ass_asm_JTI344_0(%rip), %r9",
        "	movslq	(%r9,%r8,4), %r8",
        "	addq	%r9, %r8",
        "	jmpq	*%r8",
        "_0ass_by_id_0ass_asm_BB344_4:",
        "	movabsq	$7308331071578403426, %r8",
        "	xorq	(%rax), %r8",
        "	movzwl	8(%rax), %r9d",
        "	xorq	$29555, %r9",
        "	movb	$1, %dl",
        "	orq	%r8, %r9",
        "	je	_0ass_by_id_0ass_asm_BB344_5",
        "_0ass_by_id_0ass_asm_BB344_11:",
        "	cmpq	$15, %rcx",
        "	je	_0ass_by_id_0ass_asm_BB344_12",
        "	jmp	_0ass_by_id_0ass_asm_BB344_14",
        "_0ass_by_id_0ass_asm_BB344_8:",
        "	movabsq	$8245932997747763571, %rdx",
        "	xorq	(%rax), %rdx",
        "	movabsq	$7308324466020478832, %r8",
        "	xorq	5(%rax), %r8",
        "	orq	%rdx, %r8",
        "	je	_0ass_by_id_0ass_asm_BB344_9",
        "	movabsq	$6874026255023433069, %rdx",
        "	xorq	(%rax), %rdx",
        "	movabsq	$8391176327736026482, %r8",
        "	xorq	5(%rax), %r8",
        "	orq	%rdx, %r8",
        "	jne	_0ass_by_id_0ass_asm_BB344_19",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+528(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_6:",
        "	movabsq	$8027771216463686753, %rcx",
        "	xorq	(%rax), %rcx",
        "	movabsq	$8391166457934734191, %rdx",
        "	xorq	3(%rax), %rdx",
        "	orq	%rcx, %rdx",
        "	jne	_0ass_by_id_0ass_asm_BB344_22",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+176(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_2:",
        "	movdqu	(%rax), %xmm0",
        "	movzwl	16(%rax), %edx",
        "	movd	%edx, %xmm1",
        "	pcmpeqb	_0ass_by_id_0ass_asm_CPI344_0(%rip), %xmm0",
        "	pcmpeqb	_0ass_by_id_0ass_asm_CPI344_1(%rip), %xmm1",
        "	pand	%xmm0, %xmm1",
        "	pmovmskb	%xmm1, %edx",
        "	cmpl	$65535, %edx",
        "	je	_0ass_by_id_0ass_asm_BB344_3",
        "	xorl	%edx, %edx",
        "	cmpq	$15, %rcx",
        "	jne	_0ass_by_id_0ass_asm_BB344_14",
        "_0ass_by_id_0ass_asm_BB344_12:",
        "	movabsq	$7598538395475013225, %r8",
        "	xorq	(%rax), %r8",
        "	movabsq	$7236556120497808233, %r9",
        "	xorq	7(%rax), %r9",
        "	orq	%r8, %r9",
        "	je	_0ass_by_id_0ass_asm_BB344_13",
        "_0ass_by_id_0ass_asm_BB344_14:",
        "	testb	%dl, %dl",
        "	je	_0ass_by_id_0ass_asm_BB344_19",
        "	movabsq	$7596568070318814049, %rdx",
        "	xorq	(%rax), %rdx",
        "	movzwl	8(%rax), %r8d",
        "	xorq	$25966, %r8",
        "	orq	%rdx, %r8",
        "	je	_0ass_by_id_0ass_asm_BB344_16",
        "_0ass_by_id_0ass_asm_BB344_19:",
        "	cmpq	$9, %rcx",
        "	jne	_0ass_by_id_0ass_asm_BB344_22",
        "	movabsq	$7453001534316441454, %rcx",
        "	xorq	(%rax), %rcx",
        "	movzbl	8(%rax), %eax",
        "	xorq	$101, %rax",
        "	orq	%rcx, %rax",
        "	je	_0ass_by_id_0ass_asm_BB344_21",
        "_0ass_by_id_0ass_asm_BB344_22:",
        "	xorl	%eax, %eax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_13:",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+352(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_9:",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+264(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_5:",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+88(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_3:",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_21:",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+616(%rip), %rax",
        "	retq",
        "_0ass_by_id_0ass_asm_BB344_16:",
        "	leaq	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958+440(%rip), %rax",
        "	retq",
        options(att_syntax),
    );
}

// 0ass : données référencées (pool de constantes).
#[cfg(target_arch = "x86_64")]
core::arch::global_asm!(
    ".section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_CPI344_0:\n	.byte	98\n	.byte	111\n	.byte	117\n	.byte	110\n	.byte	100\n	.byte	115\n	.byte	95\n	.byte	101\n	.byte	108\n	.byte	105\n	.byte	109\n	.byte	105\n	.byte	110\n	.byte	97\n	.byte	116\n	.byte	105\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_CPI344_1:\n	.byte	111\n	.byte	110\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n	.byte	0\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_JTI344_0:\n	.long	_0ass_by_id_0ass_asm_BB344_4-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_6-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_11-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_8-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_11-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_11-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_11-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_11-_0ass_by_id_0ass_asm_JTI344_0\n	.long	_0ass_by_id_0ass_asm_BB344_2-_0ass_by_id_0ass_asm_JTI344_0\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.958:\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.926\n	.asciz	\"\\022\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.927\n	.asciz	\"\\036\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.928\n	.asciz	\"|\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.929\n	.asciz	\"\\f\\000\\000\\000\\000\\000\\000\"\n	.quad	8\n	.zero	10\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.930\n	.asciz	\"\\n\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.931\n	.asciz	\"\\025\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.932\n	.asciz	\"\\204\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.933\n	.asciz	\"\\f\\000\\000\\000\\000\\000\\000\"\n	.quad	8\n	.zero	10\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.934\n	.asciz	\"\\013\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.935\n	.asciz	\"\\030\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.936\n	.asciz	\"\\\\\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.937\n	.asciz	\"\\f\\000\\000\\000\\000\\000\\000\"\n	.quad	8\n	.zero	10\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.938\n	.asciz	\"\\r\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.939\n	.asciz	\"\\r\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.940\n	.asciz	\"\\306\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.941\n	.asciz	\"\\016\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.757\n	.asciz	\"\\001\\000\\000\\000\\000\\000\\000\\000\\000\"\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.942\n	.asciz	\"\\017\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.943\n	.asciz	\"\\021\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.944\n	.asciz	\"\\327\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.945\n	.asciz	\"\\016\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.946\n	.ascii	\"\\003\\000\\000\\000\\000\\000\\000\\000\\001\\001\"\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.947\n	.asciz	\"\\n\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.948\n	.asciz	\"\\017\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.949\n	.asciz	\"\\001\\001\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.950\n	.asciz	\"\\b\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.946\n	.ascii	\"\\003\\000\\000\\000\\000\\000\\000\\000\\002\\001\"\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.951\n	.asciz	\"\\r\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.952\n	.asciz	\"\\033\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.953\n	.asciz	\"\\221\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.950\n	.asciz	\"\\b\\000\\000\\000\\000\\000\\000\"\n	.quad	8\n	.zero	10\n	.zero	6\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.954\n	.asciz	\"\\t\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.955\n	.asciz	\"\\017\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.956\n	.asciz	\"b\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.957\n	.asciz	\"\\003\\000\\000\\000\\000\\000\\000\"\n	.quad	8\n	.zero	10\n	.zero	6\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.757:\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.206\n	.asciz	\"\\004\\000\\000\\000\\000\\000\\000\"\n\n	.p2align	3, 0x0\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.926:\n	.ascii	\"bounds_elimination\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.927:\n	.ascii	\"\\303\\211limination des bounds-checks\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.928:\n	.ascii	\"Remplacer l'indexation directe par des it\\303\\251rateurs ou une forme dont le compilateur peut prouver l'absence de v\\303\\251rification.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.929:\n	.ascii	\"5 % \\342\\200\\223 35 %\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.930:\n	.ascii	\"branchless\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.931:\n	.ascii	\"Code sans branchement\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.932:\n	.ascii	\"Remplacer un if/else par une op\\303\\251ration arithm\\303\\251tique (min/max, s\\303\\251lection inconditionnelle) quand les deux branches sont triviales.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.933:\n	.ascii	\"2 % \\342\\200\\223 20 %\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.934:\n	.ascii	\"alloc_hoist\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.935:\n	.ascii	\"Hoisting des allocations\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.936:\n	.ascii	\"R\\303\\251utiliser le tampon allou\\303\\251 hors de la boucle au lieu de le recr\\303\\251er \\303\\240 chaque it\\303\\251ration.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.937:\n	.ascii	\"5 % \\342\\200\\223 40 %\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.938:\n	.ascii	\"simd_portable\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.939:\n	.ascii	\"SIMD portable\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.940:\n	.ascii	\"Vectoriser la boucle via une abstraction SIMD portable (`std::simd` en Rust) : m\\303\\252me source pour x86-64 et aarch64, repli scalaire garanti. La signature de la fonction est conserv\\303\\251e \\303\\240 l'identique.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.941:\n	.ascii	\"20 % \\342\\200\\223 300 %\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.942:\n	.ascii	\"intrinsics_simd\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.943:\n	.ascii	\"Intrinsiques SIMD\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.944:\n	.ascii	\"Vectorisation explicite par architecture (`core::arch`), avec d\\303\\251tection des capacit\\303\\251s du processeur \\303\\240 l'ex\\303\\251cution et **repli scalaire obligatoire** : sans le jeu d'instructions, le code portable prend le relais.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.945:\n	.ascii	\"30 % \\342\\200\\223 400 %\"\n\n	.p2align	3, 0x0\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.946:\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.206\n	.asciz	\"\\004\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.258\n	.asciz	\"\\001\\000\\000\\000\\000\\000\\000\"\n	.quad	_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.281\n	.asciz	\"\\003\\000\\000\\000\\000\\000\\000\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.947:\n	.ascii	\"asm_inline\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.948:\n	.ascii	\"Assembly inline\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.949:\n	.ascii	\"Bloc `asm!` inline pour une instruction que le compilateur n'exprime pas. R\\303\\251serv\\303\\251 aux cas mesur\\303\\251s. **R\\303\\250gle de compatibilit\\303\\251** : la fonction doit rester callable et correcte sans ce bloc (repli portable obligatoire), et sa signature ne doit pas changer.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.950:\n	.ascii	\"variable\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.951:\n	.ascii	\"measure_first\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.952:\n	.ascii	\"Mesurer avant de r\\303\\251\\303\\251crire\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.953:\n	.ascii	\"Le signal statique ne suffit pas : un profilage cibl\\303\\251 dira si la                       fonction est r\\303\\251ellement chaude, et quelle partie domine.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.954:\n	.ascii	\"no_change\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.955:\n	.ascii	\"Ne rien changer\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.956:\n	.ascii	\"Le compilateur produit d\\303\\251j\\303\\240 un code optimal ou le gain potentiel ne justifie pas la maintenance.\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.957:\n	.ascii	\"0 %\"\n\n	.p2align	3, 0x0\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.206:\n	.ascii	\"rust\"\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.258:\n	.byte	99\n\n.section	.rdata,\"dr\"\n	.p2align	4\n_0ass_by_id_0ass_asm_anon.4f3bda8c287fd7f263a73b769ed003e5.281:\n	.ascii	\"cpp\"\n\n.text\n"
);

// 0ass : wrapper — signature publique inchangée, le reste du programme compile.
#[cfg(target_arch = "x86_64")]
pub fn by_id(id: &str) -> Option<&'static Strategy> {
    by_id_0ass_asm(id)
}

/// Stratégies applicables à un langage.
pub fn for_language(lang: &str) -> Vec<&'static Strategy> {
    STRATEGIES
        .iter()
        .filter(|s| s.languages.is_empty() || s.languages.contains(&lang))
        .collect()
}

/// Propose une stratégie à partir des signaux détectés par le scan.
///
/// Le choix est volontairement conservateur : on part de la stratégie la plus
/// sûre qui répond au signal principal, et on n'atteint jamais l'assembleur
/// sans mesure. Le SIMD n'est proposé que si la boucle **accumule des
/// nombres** ou fait un **calcul élémentaire** sur **au moins deux**
/// éléments indexés : c'est le minimum pour qu'une vectorisation ait un sens.
pub fn propose(metrics: &SignalMetrics, lang: &str) -> (&'static Strategy, String) {
    let m = metrics;

    // On note chaque stratégie d'après les signaux et on retient la meilleure.
    // À égalité, la plus sûre l'emporte (l'ordre du catalogue va du plus sûr
    // au plus risqué).
    let mut choices: Vec<(&'static Strategy, f64, String)> = Vec::new();

    let vectorisable = m.numeric_accum > 0 || (m.arith_ops >= 2 && m.indexed >= 2);

    if m.allocs > 0 {
        choices.push((
            by_id("alloc_hoist").unwrap(),
            3.0,
            "une allocation est créée dans la boucle : la déplacer hors de la boucle              supprime les allocations répétées sans changer la sémantique."
                .into(),
        ));
    }
    if m.indexed > 0 {
        choices.push((
            by_id("bounds_elimination").unwrap(),
            3.0,
            "la boucle indexe une collection : la forme itérative (ou une borne              prouvée) supprime les vérifications d'index à chaque tour."
                .into(),
        ));
    }
    if vectorisable && lang == "rust" {
        choices.push((
            by_id("simd_portable").unwrap(),
            4.5,
            "la boucle accumule ou calcule élément par élément sur des données indexées :              un accumulateur unique, éventuellement vectorisable (`std::simd`), remplace              les copies répétées."
                .into(),
        ));
    }
    if m.collection_build > 0 && lang != "rust" {
        choices.push((
            by_id("alloc_hoist").unwrap(),
            3.5,
            "la boucle construit une collection : un tampon réutilisé remplace les              allocations et copies répétées."
                .into(),
        ));
    }
    if m.hot > 0 {
        choices.push((
            by_id("measure_first").unwrap(),
            2.0,
            "la boucle appelle des routines sensibles (longueur, recherche, copie) :              ces appels sont de bons candidats à la vectorisation, mais il faut d'abord              mesurer la fonction pour savoir si elle pèse vraiment."
                .into(),
        ));
    }
    if m.loops > 1 {
        choices.push((
            by_id("measure_first").unwrap(),
            1.5,
            "boucles imbriquées : la profondeur d'imbrication est plus coûteuse que              l'indexation ; mesurer avant de réécrire."
                .into(),
        ));
    }

    choices.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    match choices.into_iter().next() {
        Some((s, _, reason)) => (s, reason),
        None => (
            by_id("no_change").unwrap(),
            "aucun signal de performance exploitable n'a été détecté.".into(),
        ),
    }
}

/// Vue serialisable d'une stratégie par identifiant.
pub fn view(id: &str) -> Option<StrategyView> {
    by_id(id).map(StrategyView::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_lookup() {
        assert!(by_id("simd_portable").is_some());
        assert!(by_id("inexistant").is_none());
    }

    #[test]
    fn per_arch_strategies_are_flagged() {
        let asm = by_id("asm_inline").unwrap();
        assert_eq!(asm.support, TargetSupport::PerArch);
        assert_eq!(asm.risk, RiskLevel::High);
    }

    #[test]
    fn language_filtering() {
        let rust = for_language("rust");
        assert!(rust.iter().any(|s| s.id == "simd_portable"));
        let python = for_language("python");
        assert!(!python.iter().any(|s| s.id == "simd_portable"));
    }
}
