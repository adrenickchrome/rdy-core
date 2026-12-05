use crate::glob::Glob;
use crate::instruction;
use crate::pack::*;
use crate::policy;
use crate::publication;
use crate::repo_link;
use crate::supporting;
use rdy_model::assessment::MAX_PACK_BYTES;
use rdy_model::decision as d;
use rdy_model::tree;
use std::collections::{BTreeMap, BTreeSet};

pub const STANDARD_YAML: &str = include_str!("../packs/rdy-standard.yaml");

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum SchemaError {
    #[error("pack YAML is invalid: {0}")]
    Yaml(String),
    #[error("unknown pack {0:?}")]
    UnknownPack(String),
    #[error("pack inheritance cycle through {0:?}")]
    Cycle(String),
    #[error("invalid pack: {0}")]
    Invalid(String),
    #[error("pack {name:?} is defined twice: in {first} and in {second}")]
    Duplicate {
        name: String,
        first: String,
        second: String,
    },
}

/// The message of `e`; for a duplicate-key error, its location moved from where the repeated
/// mapping starts (all serde_yaml_ng gives) to the line and column of the second use of the key.
fn with_duplicate_line(e: &serde_yaml_ng::Error, yaml: &str) -> String {
    let text = e.to_string();
    let (Some(at), Some(loc)) = (text.find("duplicate entry with key \""), e.location()) else {
        return text;
    };
    let rest = &text[at + "duplicate entry with key \"".len()..];
    let Some(key) = rest.split('"').next() else {
        return text;
    };
    let Some((line, col)) = second_use_of(yaml, key, loc.line(), loc.column()) else {
        return text;
    };
    text.replace(
        &format!("at line {} column {}", loc.line(), loc.column()),
        &format!("at line {line} column {col}"),
    )
}

/// The 1-based line and column of the second `key:` at the indentation of the block mapping that
/// starts at `line`, `col` (both 1-based); None for a flow mapping or when it is not found.
fn second_use_of(yaml: &str, key: &str, line: usize, col: usize) -> Option<(usize, usize)> {
    let indent = col.checked_sub(1)?;
    let mut seen = 0;
    for (i, text) in yaml.lines().enumerate().skip(line.checked_sub(1)?) {
        let body = if i + 1 == line {
            text.get(indent..)?
        } else {
            let trimmed = text.trim_start();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let ind = text.len() - trimmed.len();
            if ind < indent {
                return None;
            }
            if ind > indent {
                continue;
            }
            trimmed
        };
        let is_key = [key.to_string(), format!("\"{key}\""), format!("'{key}'")]
            .iter()
            .any(|k| {
                body.strip_prefix(k.as_str())
                    .is_some_and(|r| r.trim_start().starts_with(':'))
            });
        if is_key {
            seen += 1;
            if seen == 2 {
                return Some((i + 1, indent + 1));
            }
        }
    }
    None
}

/// The engine link kind and field of a decision that departs from a cited decision (reserved).
const RESERVED_DEVIATES_FROM: &str = DEVIATES_FROM;
/// The engine field of a decision an upstream adoption supersedes (reserved).
const RESERVED_ADOPTED_AS: &str = "adopted_as";

/// A warning a pack raises when it loads: the pack still resolves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackWarning {
    pub code: &'static str,
    pub message: String,
    pub fix: String,
}

/// The fix of an unknown `tensions_across` key.
fn across_fix() -> String {
    let names: Vec<&str> = CROSS_PROJECT_KINDS.iter().map(|k| k.name()).collect();
    format!("use one of: {}", names.join(", "))
}

/// The `W_CONFIG_UNKNOWN` warnings of a pack file's `tensions_across` keys that name none of the
/// five cross-project kinds (semantic and the local kinds included), in key order.
fn across_warnings(name: &str, doc: &serde_yaml_ng::Value) -> Vec<PackWarning> {
    let Some(serde_yaml_ng::Value::Mapping(m)) = doc.get("tensions_across") else {
        return vec![];
    };
    let mut keys: Vec<String> = m
        .keys()
        .filter_map(|k| k.as_str().map(str::to_string))
        .filter(|k| !CROSS_PROJECT_KINDS.iter().any(|c| c.name() == k))
        .collect();
    keys.sort();
    keys.into_iter()
        .map(|k| PackWarning {
            code: "W_CONFIG_UNKNOWN",
            message: format!("pack {name}: tensions_across has no kind {k:?}; rdy ignores it"),
            fix: across_fix(),
        })
        .collect()
}

/// The first refusal of a rule of the pack file `doc`, in the order of its `rules`, as
/// [`crate::validate_rule_input`] gives it; `None` when every rule has its structure, or the file
/// has no list of rules.
fn first_rule_refusal(doc: &serde_yaml_ng::Value) -> Option<SchemaError> {
    let serde_yaml_ng::Value::Sequence(rules) = doc.get("rules")? else {
        return None;
    };
    rules
        .iter()
        .find_map(|rule| crate::validate_rule_input(rule).err())
}

#[derive(Clone, Debug, Default)]
pub struct PackSet {
    warnings: BTreeMap<String, Vec<PackWarning>>,
    raw: BTreeMap<String, Pack>,
    /// Where each pack came from (a file path, or the built-in), for error messages.
    sources: BTreeMap<String, String>,
}

/// How many times the built-in pack has been parsed in this process. Test support only.
static BUILTIN_PARSES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many times this process has parsed the built-in pack ([`PackSet::with_builtin`] parses
/// it once and copies it after). A cost bound counted, never timed.
#[doc(hidden)]
pub fn builtin_parses_for_tests() -> u64 {
    BUILTIN_PARSES.load(std::sync::atomic::Ordering::Relaxed)
}

/// The set of the built-in pack alone, parsed on first use.
static BUILTIN: std::sync::OnceLock<PackSet> = std::sync::OnceLock::new();

impl PackSet {
    /// The set of the built-in pack alone. The pack is parsed once per process (the text is
    /// compiled in, so every parse is the same set) and copied after.
    pub fn with_builtin() -> PackSet {
        BUILTIN
            .get_or_init(|| {
                BUILTIN_PARSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut s = PackSet::default();
                s.add_yaml_from(STANDARD_YAML, "the built-in pack")
                    .expect("built-in pack parses");
                s
            })
            .clone()
    }

    pub fn add_yaml(&mut self, yaml: &str) -> Result<String, SchemaError> {
        self.add_yaml_from(yaml, "an inline pack")
    }

    /// Adds a pack read from `source`. A name already taken is refused (pack1): a pack is
    /// replaced only by a differently named pack, which may extend it (spec §4.5).
    pub fn add_yaml_from(&mut self, yaml: &str, source: &str) -> Result<String, SchemaError> {
        // pkdup1: a repeated map key anywhere in the file is refused (the typed parse would keep
        // the last value silently). serde_yaml_ng's `Value` mapping refuses it and names the key.
        let doc = serde_yaml_ng::from_str::<serde_yaml_ng::Value>(yaml)
            .map_err(|e| SchemaError::Yaml(with_duplicate_line(&e, yaml)))?;
        // a rule's own refusal (D-N1GG5) keeps its kind and words: the typed parse would bury
        // it in serde's text, so a failed parse looks for it first
        let pack: Pack = serde_yaml_ng::from_str(yaml).map_err(|e| {
            first_rule_refusal(&doc).unwrap_or_else(|| SchemaError::Yaml(e.to_string()))
        })?;
        // an assessment records the pack's name and version, each 1 to 256 bytes
        // (`Assessment::validate`), so a pack outside them is refused here, in its file
        if !(1..=MAX_PACK_BYTES).contains(&pack.name.len()) {
            return Err(SchemaError::Invalid(
                "the pack name must be 1 to 256 bytes".to_string(),
            ));
        }
        if !(1..=MAX_PACK_BYTES).contains(&pack.version.len()) {
            return Err(SchemaError::Invalid(
                "the pack version must be 1 to 256 bytes".to_string(),
            ));
        }
        let name = pack.name.clone();
        if let Some(first) = self.sources.get(&name) {
            return Err(SchemaError::Duplicate {
                name,
                first: first.clone(),
                second: source.to_string(),
            });
        }
        self.sources.insert(name.clone(), source.to_string());
        self.warnings
            .insert(name.clone(), across_warnings(&name, &doc));
        self.raw.insert(name.clone(), pack);
        Ok(name)
    }

    /// The load warnings of `name` and every pack it extends, nearest first.
    pub fn warnings(&self, name: &str) -> Result<Vec<PackWarning>, SchemaError> {
        Ok(self
            .lineage(name)?
            .iter()
            .flat_map(|n| self.warnings.get(n).cloned().unwrap_or_default())
            .collect())
    }

    pub fn resolve(&self, name: &str) -> Result<Pack, SchemaError> {
        let mut pack = self.merged(name, &mut Vec::new())?;
        // D-2K8Q5, D-WMCFW: a semantic tension blocks only when a person accepts the advice
        if pack.tensions.contains_key(&TensionKind::Semantic) {
            return Err(SchemaError::Invalid(format!(
                "pack {} cannot set the severity of semantic tensions; a person accepts a reviewer's advice to block",
                pack.name
            )));
        }
        for ext in extensions() {
            check_extension(&pack, &ext)?;
        }
        if pack.block_types.contains_key(publication::PROFILE_TYPE) {
            return Err(SchemaError::Invalid(format!(
                "{} is an engine type and cannot be declared by a pack",
                publication::PROFILE_TYPE
            )));
        }
        if pack.block_types.contains_key(repo_link::REPO_LINK) {
            return Err(SchemaError::Invalid(format!(
                "{} is an engine type and cannot be declared by a pack",
                repo_link::REPO_LINK
            )));
        }
        // rpl4: deviation links are the engine's, declared by no pack
        if pack.link_types.contains(RESERVED_DEVIATES_FROM) {
            return Err(SchemaError::Invalid(format!(
                "{RESERVED_DEVIATES_FROM} is an engine link kind and cannot be declared by a pack"
            )));
        }
        if pack.block_types.contains_key(policy::POLICY_TYPE) {
            return Err(SchemaError::Invalid(format!(
                "{} is an engine type and cannot be declared by a pack",
                policy::POLICY_TYPE
            )));
        }
        // D-4WC6R: the engine adds the reflects link kind to every pack
        if pack.link_types.contains(supporting::REFLECTS_LINK) {
            return Err(SchemaError::Invalid(format!(
                "{} is an engine link kind and cannot be declared by a pack",
                supporting::REFLECTS_LINK
            )));
        }
        inject_engine_types(&mut pack)?;
        check(&pack)?;
        Ok(pack)
    }

    /// `name` followed by every pack it extends, nearest first.
    pub fn lineage(&self, name: &str) -> Result<Vec<String>, SchemaError> {
        let mut out: Vec<String> = vec![];
        let mut cur = Some(name.to_string());
        while let Some(n) = cur {
            if out.contains(&n) {
                return Err(SchemaError::Cycle(n));
            }
            cur = self
                .raw
                .get(&n)
                .ok_or_else(|| SchemaError::UnknownPack(n.clone()))?
                .extends
                .clone();
            out.push(n);
        }
        Ok(out)
    }

    fn merged(&self, name: &str, seen: &mut Vec<String>) -> Result<Pack, SchemaError> {
        if seen.iter().any(|s| s == name) {
            return Err(SchemaError::Cycle(name.to_string()));
        }
        seen.push(name.to_string());
        let child = self
            .raw
            .get(name)
            .ok_or_else(|| SchemaError::UnknownPack(name.to_string()))?
            .clone();
        let Some(parent_name) = child.extends.clone() else {
            return Ok(child);
        };
        let mut out = self.merged(&parent_name, seen)?;
        out.name = child.name;
        out.version = child.version;
        out.extends = Some(parent_name);
        out.link_types.extend(child.link_types);
        for (tname, mut tdef) in child.block_types {
            if let Some(parent_def) = out.block_types.get(&tname) {
                let mut fields = parent_def.fields.clone();
                fields.extend(tdef.fields);
                tdef.fields = fields;
                if tdef.class.is_none() {
                    tdef.class = parent_def.class;
                }
                let mut tracking = parent_def.tracking.clone();
                tracking.extend(tdef.tracking);
                tdef.tracking = tracking;
            }
            out.block_types.insert(tname, tdef);
        }
        if child.default_doc_type.is_some() {
            out.default_doc_type = child.default_doc_type;
        }
        out.doc_types.extend(child.doc_types);
        out.tensions.extend(child.tensions);
        out.tensions_across.extend(child.tensions_across);
        if child.duplicate_text_min_words.is_some() {
            out.duplicate_text_min_words = child.duplicate_text_min_words;
        }
        out.areas.extend(child.areas);
        out.rules.extend(child.rules);
        if let Some(c) = child.coverage {
            let o = out.coverage.get_or_insert_with(CoverageSettings::default);
            o.weights.extend(c.weights);
            if c.dismissed_weight.is_some() {
                o.dismissed_weight = c.dismissed_weight;
            }
            if c.drift_threshold.is_some() {
                o.drift_threshold = c.drift_threshold;
            }
            if c.max_docs_per_level.is_some() {
                o.max_docs_per_level = c.max_docs_per_level;
            }
        }
        Ok(out)
    }
}

fn f(kind: FieldKind, required: bool, values: &[&str]) -> FieldDef {
    FieldDef {
        kind,
        required,
        values: values.iter().map(|s| s.to_string()).collect(),
    }
}

/// The core fields the engine gives every doc.
fn doc_core() -> BTreeMap<String, FieldDef> {
    [
        ("name", f(FieldKind::Str, true, &[])),
        ("title", f(FieldKind::Str, true, &[])),
        ("doc_type", f(FieldKind::Str, true, &[])),
        (
            "lifecycle",
            f(FieldKind::Enum, false, &["draft", "stable", "deprecated"]),
        ),
        // ain1 (D-8X04F): `required: true` makes the doc's instructions a required ruleset
        (instruction::REQUIRED_FIELD, instruction::required_field()),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// The core fields the engine gives every decision.
fn decision_core() -> BTreeMap<String, FieldDef> {
    [
        ("statement", f(FieldKind::Str, true, &[])),
        (
            "status",
            f(FieldKind::Enum, true, &["proposed", "accepted", "rejected"]),
        ),
        ("options", f(FieldKind::List, false, &[])),
        (
            "authority_basis",
            f(
                FieldKind::Enum,
                false,
                &[
                    "direct_ruling",
                    "recorded_ruling",
                    "delegated",
                    "precedent",
                    "elimination",
                    "none",
                    "reconstructed",
                ],
            ),
        ),
        ("attested_by", f(FieldKind::Str, false, &[])),
        (
            "reversibility",
            f(FieldKind::Enum, false, &["one_way", "two_way"]),
        ),
        ("decided_at", f(FieldKind::Str, false, &[])),
        ("recorded_at", f(FieldKind::Str, false, &[])),
        ("effective_from", f(FieldKind::Str, false, &[])),
        ("review_by", f(FieldKind::Str, false, &[])),
        ("kind", f(FieldKind::Str, false, &[])),
        ("placeholders", f(FieldKind::List, false, &[])),
        ("needs_content", f(FieldKind::Bool, false, &[])),
        // The authored words of the decision's card (FW-I1).
        ("title", f(FieldKind::Str, false, &[])),
        ("why", f(FieldKind::Str, false, &[])),
        (
            "recommend",
            f(FieldKind::Enum, false, &["confirm", "reject"]),
        ),
        ("recommend_reason", f(FieldKind::Str, false, &[])),
        // How the team knows the decision is kept (D-JQD5X): part of the ruling's frozen content.
        (
            crate::validate::CONFIRMATION_FIELD,
            f(FieldKind::Str, false, &[]),
        ),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// The authored words of the question's card (FW-I1): `options` holds two to four labels.
fn question_core() -> BTreeMap<String, FieldDef> {
    [
        ("prompt", f(FieldKind::Str, true, &[])),
        ("title", f(FieldKind::Str, false, &[])),
        ("why", f(FieldKind::Str, false, &[])),
        ("options", f(FieldKind::List, false, &[])),
        ("recommended", f(FieldKind::Str, false, &[])),
        ("recommend_reason", f(FieldKind::Str, false, &[])),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

fn inject_engine_types(pack: &mut Pack) -> Result<(), SchemaError> {
    // rf1: every children list that holds decision may hold a finding and a source too; done
    // before the doc's publication profile is placed, which closes the doc's list
    for def in pack.block_types.values_mut() {
        if def.children.iter().any(|c| c == d::DECISION) {
            for ty in [supporting::FINDING, supporting::SOURCE] {
                if !def.children.iter().any(|c| c == ty) {
                    def.children.push(ty.to_string());
                }
            }
        }
    }
    force(pack, tree::DOC, "d", Trait::Structural, doc_core(), None);
    force(
        pack,
        tree::FOLDER,
        "fd",
        Trait::Structural,
        folder_core(),
        None,
    );
    for t in [tree::DOC, tree::FOLDER] {
        let def = pack.block_types.get_mut(t).expect("forced above");
        def.traits = BTreeSet::from([Trait::Structural]);
        def.body = BodyRule::Forbidden;
    }
    // a folder holds folders and docs, and the four types that may sit outside a doc
    // (D-P3YD5, D-X3136), whatever a pack lists
    pack.block_types
        .get_mut(tree::FOLDER)
        .expect("forced above")
        .children = [tree::FOLDER, tree::DOC]
        .into_iter()
        .chain(tree::OUTSIDE_DOC_TYPES)
        .map(str::to_string)
        .collect();
    // ain1 (D-4W1ZR): the instruction, a child of the doc and of a section, placed before the
    // doc's profile and policy
    instruction::inject(pack);
    // A publication profile (D-KDFZ3): one closed definition, a direct child of a doc only.
    // rpl4: the repo link, a direct child of a doc only, placed before the profile
    pack.block_types
        .insert(repo_link::REPO_LINK.to_string(), repo_link::type_def());
    let doc_children = &mut pack
        .block_types
        .get_mut(tree::DOC)
        .expect("forced above")
        .children;
    doc_children.retain(|c| c != repo_link::REPO_LINK);
    doc_children.push(repo_link::REPO_LINK.to_string());
    pack.block_types.insert(
        publication::PROFILE_TYPE.to_string(),
        publication::type_def(),
    );
    let doc_children = &mut pack
        .block_types
        .get_mut(tree::DOC)
        .expect("forced above")
        .children;
    doc_children.retain(|c| c != publication::PROFILE_TYPE);
    doc_children.push(publication::PROFILE_TYPE.to_string());
    // The authority policy (D-ZWP7Q): one closed definition, a direct child of a doc only, placed
    // after the profile.
    pack.block_types
        .insert(policy::POLICY_TYPE.to_string(), policy::type_def());
    let doc_children = &mut pack
        .block_types
        .get_mut(tree::DOC)
        .expect("forced above")
        .children;
    doc_children.retain(|c| c != policy::POLICY_TYPE);
    doc_children.push(policy::POLICY_TYPE.to_string());

    force(
        pack,
        d::DECISION,
        "D",
        Trait::Normative,
        decision_core(),
        Some(TypeClass::Supporting),
    );
    force(
        pack,
        d::QUESTION,
        "Q",
        Trait::Informative,
        question_core(),
        Some(TypeClass::Supporting),
    );
    // rf1 (D-Z8P09): a finding and a source, informative supporting types with an optional body
    // and no children; `check_extension` has already refused any other pack definition.
    for (name, prefix, core) in [
        (
            supporting::FINDING,
            supporting::FINDING_PREFIX,
            supporting::finding_core(),
        ),
        (
            supporting::SOURCE,
            supporting::SOURCE_PREFIX,
            supporting::source_core(),
        ),
    ] {
        force(
            pack,
            name,
            prefix,
            Trait::Informative,
            core,
            Some(TypeClass::Supporting),
        );
        pack.block_types.get_mut(name).expect("forced above").body = BodyRule::Optional;
    }
    // A rationale explains a decision, so it may sit under one.
    if pack.block_types.contains_key("rationale") {
        let decision = pack.block_types.get_mut(d::DECISION).expect("forced above");
        if !decision.children.iter().any(|c| c == "rationale") {
            decision.children.push("rationale".to_string());
        }
    }
    for l in ENGINE_LINKS {
        pack.link_types.insert(l.to_string());
    }
    inject_everyday(pack)?;
    inject_as_built(pack)
}

/// The link kinds the engine adds to every pack.
const ENGINE_LINKS: [&str; 11] = [
    d::SUPERSEDES,
    d::REFINES,
    d::DEPENDS_ON,
    d::CONDITIONAL_ON,
    d::REVOKES,
    d::ANSWERS,
    d::DECIDED_BY,
    d::IMPLEMENTS,
    d::DESCRIBES,
    d::AFFECTS,
    supporting::REFLECTS_LINK,
];

/// The types the engine forces into every pack, each with its core fields, its trait, and the
/// body rule it has when no pack declares it.
fn forced_types() -> [(&'static str, BTreeMap<String, FieldDef>, Trait, BodyRule); 7] {
    [
        (
            tree::DOC,
            doc_core(),
            Trait::Structural,
            BodyRule::Forbidden,
        ),
        (
            tree::FOLDER,
            folder_core(),
            Trait::Structural,
            BodyRule::Forbidden,
        ),
        (
            d::DECISION,
            decision_core(),
            Trait::Normative,
            BodyRule::Optional,
        ),
        (
            d::QUESTION,
            question_core(),
            Trait::Informative,
            BodyRule::Optional,
        ),
        (
            supporting::FINDING,
            supporting::finding_core(),
            Trait::Informative,
            BodyRule::Optional,
        ),
        (
            supporting::SOURCE,
            supporting::source_core(),
            Trait::Informative,
            BodyRule::Optional,
        ),
        (
            instruction::INSTRUCTION,
            instruction::core(),
            Trait::Normative,
            BodyRule::Required,
        ),
    ]
}

/// The source form of the resolved pack `pack`: a pack that a `.rdy/packs` file can hold, which
/// [`PackSet::resolve`] turns back into `pack`. It takes out what [`inject_engine_types`] adds:
/// the engine types (the repo link, the publication profile and the policy), the engine link
/// kinds, the core fields of each forced type, the fields the engine gives every type that
/// defines something or holds content, a folder's children, the instruction's place among the
/// children, and the decision's `built` tracking. A forced type with nothing of the pack's own
/// left goes too. Every other member stays as `pack` holds it.
///
/// The inverse follows this rdy's engine types. A caller proves that nothing is lost by comparing
/// the resolved source form with `pack`.
pub fn source_form(pack: &Pack) -> Pack {
    use crate::as_built::{
        BUILT_FIELD, PLANNED_FIELD, SINCE_FIELD, is_content_type, optional_bool, optional_str,
    };
    let engine_types = [
        publication::PROFILE_TYPE,
        repo_link::REPO_LINK,
        policy::POLICY_TYPE,
    ];
    let mut out = pack.clone();
    for t in engine_types {
        out.block_types.remove(t);
    }
    for l in ENGINE_LINKS {
        out.link_types.remove(l);
    }
    let everyday = f(FieldKind::Bool, false, &[]);
    for (name, def) in out.block_types.iter_mut() {
        def.children
            .retain(|c| c != instruction::INSTRUCTION && !engine_types.contains(&c.as_str()));
        let mut drop_field = |field: &str, want: &FieldDef| {
            if def.fields.get(field) == Some(want) {
                def.fields.remove(field);
            }
        };
        if def.traits.contains(&Trait::Defines) {
            drop_field(EVERYDAY_FIELD, &everyday);
        }
        if is_content_type(pack, name) {
            drop_field(PLANNED_FIELD, &optional_bool());
            drop_field(SINCE_FIELD, &optional_str());
        }
        if name == tree::DOC {
            drop_field(PLANNED_FIELD, &optional_bool());
        }
        if name == d::DECISION {
            drop_field(BUILT_FIELD, &optional_str());
            def.tracking.remove(BUILT_FIELD);
        }
        if name == tree::FOLDER {
            def.children.clear();
        }
    }
    for (name, core, tr, body) in forced_types() {
        let Some(def) = out.block_types.get_mut(name) else {
            continue;
        };
        def.fields.retain(|k, _| !core.contains_key(k));
        let bare = def.fields.is_empty()
            && def.children.is_empty()
            && def.tracking.is_empty()
            && def.traits == BTreeSet::from([tr])
            && def.body == body;
        if bare {
            out.block_types.remove(name);
        }
    }
    out
}

/// The field a type that defines something may set to make its mentions count only when linked
/// (D-YXBXH): an optional bool, never stored unless an author writes it.
const EVERYDAY_FIELD: &str = "everyday";

/// Gives every type with the `defines` trait the optional bool `everyday`, custom types too. A
/// predeclared field that is exactly that is kept; any other declaration is refused.
fn inject_everyday(pack: &mut Pack) -> Result<(), SchemaError> {
    let want = f(FieldKind::Bool, false, &[]);
    for (name, def) in pack.block_types.iter_mut() {
        if !def.traits.contains(&Trait::Defines) {
            continue;
        }
        match def.fields.get(EVERYDAY_FIELD) {
            None => {
                def.fields.insert(EVERYDAY_FIELD.to_string(), want.clone());
            }
            Some(have) if *have == want => {}
            Some(_) => {
                return Err(SchemaError::Invalid(format!(
                    "type {name}: field {EVERYDAY_FIELD} must be an optional bool"
                )));
            }
        }
    }
    Ok(())
}

/// D-WJ0SJ: gives the decision the optional string `built`, and counts it among the decision's
/// tracking fields, so it stays writable on an accepted decision. Gives every content type the
/// optional bool `planned` and the optional string `since`, and the doc the bool `planned`
/// (a doc covers the blocks below it). A predeclared field that is exactly that is kept; any
/// other declaration is refused before anything is injected or marked.
fn inject_as_built(pack: &mut Pack) -> Result<(), SchemaError> {
    use crate::as_built::{
        BUILT_FIELD, PLANNED_FIELD, SINCE_FIELD, is_content_type, optional_bool, optional_str,
    };
    let mut wants: Vec<(String, &'static str, FieldDef)> = vec![];
    wants.push((d::DECISION.to_string(), BUILT_FIELD, optional_str()));
    let names: Vec<String> = pack.block_types.keys().cloned().collect();
    for name in names {
        if is_content_type(pack, &name) {
            wants.push((name.clone(), PLANNED_FIELD, optional_bool()));
            wants.push((name, SINCE_FIELD, optional_str()));
        }
    }
    wants.push((tree::DOC.to_string(), PLANNED_FIELD, optional_bool()));
    for (name, field, want) in &wants {
        let def = &pack.block_types[name];
        if let Some(have) = def.fields.get(*field)
            && have != want
        {
            let kind = if want.kind == FieldKind::Bool {
                "bool"
            } else {
                "string"
            };
            return Err(SchemaError::Invalid(format!(
                "type {name}: field {field} must be an optional {kind}"
            )));
        }
    }
    for (name, field, want) in wants {
        let def = pack.block_types.get_mut(&name).expect("listed above");
        def.fields.entry(field.to_string()).or_insert(want);
    }
    pack.block_types
        .get_mut(d::DECISION)
        .expect("forced above")
        .tracking
        .insert(BUILT_FIELD.to_string());
    Ok(())
}

fn folder_core() -> BTreeMap<String, FieldDef> {
    [
        ("name", f(FieldKind::Str, true, &[])),
        ("title", f(FieldKind::Str, false, &[])),
        ("description", f(FieldKind::Str, false, &[])),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect()
}

/// An engine type a pack may declare only to add optional fields.
struct Extension {
    ty: &'static str,
    prefix: &'static str,
    trait_ok: fn(Trait) -> bool,
    core: BTreeMap<String, FieldDef>,
    /// Whether a pack may repeat a core field exactly; a folder's may not be named at all.
    repeat_core: bool,
    /// Whether a pack may give the type body rule `b`.
    body_ok: fn(BodyRule) -> bool,
}

/// The body rule a pack may give a type whose core body is optional: anything but required.
fn optional_body(b: BodyRule) -> bool {
    b != BodyRule::Required
}

fn extensions() -> [Extension; 4] {
    [
        Extension {
            ty: tree::FOLDER,
            prefix: "fd",
            trait_ok: |t| t == Trait::Structural,
            core: folder_core(),
            repeat_core: false,
            body_ok: optional_body,
        },
        Extension {
            ty: supporting::FINDING,
            prefix: supporting::FINDING_PREFIX,
            trait_ok: supporting::trait_allowed,
            core: supporting::finding_core(),
            repeat_core: true,
            body_ok: optional_body,
        },
        Extension {
            ty: supporting::SOURCE,
            prefix: supporting::SOURCE_PREFIX,
            trait_ok: supporting::trait_allowed,
            core: supporting::source_core(),
            repeat_core: true,
            body_ok: optional_body,
        },
        // ain1: an instruction's body is required; a pack that names no body rule gets it
        Extension {
            ty: instruction::INSTRUCTION,
            prefix: instruction::INSTRUCTION_PREFIX,
            trait_ok: instruction::trait_allowed,
            core: instruction::core(),
            repeat_core: true,
            body_ok: |b| b != BodyRule::Forbidden,
        },
    ]
}

/// A pack may add optional fields to `folder`, `finding`, `source` and `instruction`, nothing
/// else: checked in the order prefix, children, body, traits, then fields in key order. Its class
/// is forced, so it is not checked.
fn check_extension(pack: &Pack, ext: &Extension) -> Result<(), SchemaError> {
    let Some(def) = pack.block_types.get(ext.ty) else {
        return Ok(());
    };
    let refuse = |what: &str| {
        Err(SchemaError::Invalid(format!(
            "pack {} cannot redefine {} ({what}); it may only add optional fields",
            pack.name, ext.ty
        )))
    };
    if def.prefix != ext.prefix {
        return refuse("prefix");
    }
    if !def.children.is_empty() {
        return refuse("children");
    }
    if !(ext.body_ok)(def.body) {
        return refuse("body");
    }
    if !def.traits.iter().all(|t| (ext.trait_ok)(*t)) {
        return refuse("traits");
    }
    for (name, fd) in &def.fields {
        let bad = match ext.core.get(name) {
            Some(core) => !ext.repeat_core || core != fd,
            None => fd.required,
        };
        if bad {
            return refuse(&format!("field {name}"));
        }
    }
    Ok(())
}

fn force(
    pack: &mut Pack,
    name: &str,
    prefix: &str,
    tr: Trait,
    core: BTreeMap<String, FieldDef>,
    class: Option<TypeClass>,
) {
    let def = pack
        .block_types
        .entry(name.to_string())
        .or_insert_with(|| BlockTypeDef {
            prefix: prefix.to_string(),
            traits: BTreeSet::new(),
            fields: BTreeMap::new(),
            children: vec![],
            body: BodyRule::Optional,
            class: None,
            tracking: BTreeSet::new(),
        });
    def.prefix = prefix.to_string();
    def.class = class;
    def.traits.insert(tr);
    def.fields.extend(core);
}

/// The block-type prefix that proposal refs (`P-<id>@<n>`) use; no pack type may take it.
pub const PROPOSAL_PREFIX: &str = "P";

fn check(pack: &Pack) -> Result<(), SchemaError> {
    let mut prefixes = BTreeMap::new();
    for (name, t) in &pack.block_types {
        if !(1..=3).contains(&t.prefix.len()) || !t.prefix.bytes().all(|b| b.is_ascii_alphabetic())
        {
            return Err(SchemaError::Invalid(format!(
                "type {name:?} has invalid prefix {:?}",
                t.prefix
            )));
        }
        if t.prefix == PROPOSAL_PREFIX {
            return Err(SchemaError::Invalid(format!(
                "type {name:?} has prefix \"P\", which is reserved for proposal refs (P-<id>@<n>)"
            )));
        }
        if let Some(other) = prefixes.insert(t.prefix.clone(), name.clone()) {
            return Err(SchemaError::Invalid(format!(
                "prefix {:?} used by both {other:?} and {name:?}",
                t.prefix
            )));
        }
        for c in &t.children {
            if !pack.block_types.contains_key(c) {
                return Err(SchemaError::Invalid(format!(
                    "type {name:?} allows unknown child type {c:?}"
                )));
            }
        }
        if t.fields.contains_key("key") {
            return Err(SchemaError::Invalid(format!(
                "type {name}: field key is reserved for the engine on every type"
            )));
        }
        if t.fields.contains_key(crate::validate::REFLECTS_FIELD) {
            return Err(SchemaError::Invalid(format!(
                "type {name}: field reflects is reserved for the engine on content types"
            )));
        }
        if let Some(f) = [RESERVED_ADOPTED_AS, RESERVED_DEVIATES_FROM]
            .iter()
            .find(|f| t.fields.contains_key(**f))
        {
            return Err(SchemaError::Invalid(format!(
                "type {name}: field {f} is reserved for the engine"
            )));
        }
        if let Some(f) = rdy_model::engine_fields::ENGINE_FIELDS
            .iter()
            .find(|f| t.fields.contains_key(**f))
        {
            return Err(SchemaError::Invalid(format!(
                "type {name}: field {f} is reserved for the engine"
            )));
        }
        check_tracking(name, t)?;
        for (fname, fd) in &t.fields {
            if fd.kind == FieldKind::Enum && fd.values.is_empty() {
                return Err(SchemaError::Invalid(format!(
                    "enum field {name}.{fname} has no values"
                )));
            }
        }
        if t.traits.contains(&Trait::Presentational)
            && (t.traits.contains(&Trait::Normative) || t.traits.contains(&Trait::Defines))
        {
            return Err(SchemaError::Invalid(format!(
                "type {name}: presentational excludes normative and defines"
            )));
        }
    }
    if let Some(d) = &pack.default_doc_type
        && !pack.doc_types.contains_key(d)
    {
        return Err(SchemaError::Invalid(format!(
            "default_doc_type {d:?} is not one of the pack's doc_types"
        )));
    }
    check_areas(pack)?;
    check_coverage(pack)?;
    // after the engine types and links exist: the filters read them
    checked_rules(pack, pack.rules.iter().map(crate::rules::RuleView::from))
        .map_err(SchemaError::Invalid)?;
    Ok(())
}

/// The rules of the resolved `pack`, of either kind, checked and parsed, in exact name order: at
/// most [`crate::MAX_RULES`] rules, each name declared once, each module rule's module, `args`
/// and `depth` as [`crate::check_module_test`] checks them, each name, text and filter as
/// [`crate::compile_rules`] checks them, then at most [`crate::MAX_PACK_MODULE_BYTES`] of decoded
/// modules in all. `rules` holds the parent's rules first, as the resolved pack lists them; each
/// module counts, an identical one too. Err: the first refusal, in the order of `rules`.
pub fn check_resolved_rules(
    pack: &Pack,
    rules: &[crate::RuleInput],
) -> Result<Vec<crate::CompiledRule>, SchemaError> {
    let parsed = checked_rules(pack, rules.iter().map(crate::rules::RuleView::from))
        .map_err(SchemaError::Invalid)?;
    let mut checked: Vec<crate::CompiledRule> = rules
        .iter()
        .zip(parsed)
        .map(|(rule, (select, require))| crate::CompiledRule {
            rule: rule.clone(),
            select,
            require,
        })
        .collect();
    checked.sort_by(|a, b| a.rule.name.cmp(&b.rule.name));
    Ok(checked)
}

/// The checks of [`check_resolved_rules`] over borrowed `rules`, the count first, before any rule
/// is read: each rule's parsed `select` and `require`, in the order of `rules`, its refusal as the
/// detail.
pub(crate) fn checked_rules<'a>(
    pack: &Pack,
    rules: impl ExactSizeIterator<Item = crate::rules::RuleView<'a>>,
) -> Result<Vec<(crate::filter::Filter, Option<crate::filter::Filter>)>, String> {
    if rules.len() > crate::MAX_RULES {
        return Err(format!("a pack takes at most {} rules", crate::MAX_RULES));
    }
    let mut names = BTreeSet::new();
    let mut parsed = Vec::with_capacity(rules.len());
    let mut total = 0usize;
    for rule in rules {
        crate::rules::check_name(rule.name)?;
        if !names.insert(rule.name) {
            return Err(format!("rule {} is declared more than once", rule.name));
        }
        if let Some(m) = rule.module {
            crate::rules::check_module_test(rule.name, m)?;
        }
        parsed.push(crate::rules::check_rule(pack, &rule)?);
        total = total.saturating_add(rule.module_bytes);
    }
    if total > crate::MAX_PACK_MODULE_BYTES {
        return Err(format!(
            "the pack's modules hold {total} bytes; a pack takes at most {}",
            crate::MAX_PACK_MODULE_BYTES
        ));
    }
    Ok(parsed)
}

/// The ranges of the pack's `coverage:` numbers, and at least one dimension with a weight.
fn check_coverage(pack: &Pack) -> Result<(), SchemaError> {
    let Some(c) = &pack.coverage else {
        return Ok(());
    };
    if let Some(n) = c.dismissed_weight
        && n > 100
    {
        return Err(SchemaError::Invalid(format!(
            "coverage.dismissed_weight is {n}; it must be 0 to 100"
        )));
    }
    if let Some(n) = c.drift_threshold
        && !(1..=100).contains(&n)
    {
        return Err(SchemaError::Invalid(format!(
            "coverage.drift_threshold is {n}; it must be 1 to 100"
        )));
    }
    if let Some(n) = c.max_docs_per_level
        && !(1..=100_000).contains(&n)
    {
        return Err(SchemaError::Invalid(format!(
            "coverage.max_docs_per_level is {n}; it must be 1 to 100000"
        )));
    }
    if CoverageDimension::ALL
        .iter()
        .all(|d| pack.coverage_weight(*d) == 0)
    {
        return Err(SchemaError::Invalid(
            "coverage.weights are all 0; at least one dimension needs a weight".to_string(),
        ));
    }
    Ok(())
}

/// trk1: each tracking field of `t` is a field of the type, and neither part of a decision's
/// ruling nor derived or reserved by the engine. An engine metadata field (`reaffirmed`,
/// `reflects_at`) gets the same diagnostic as a pack field of that name.
fn check_tracking(name: &str, t: &BlockTypeDef) -> Result<(), SchemaError> {
    for f in &t.tracking {
        if rdy_model::engine_fields::is_engine_field(f) {
            return Err(SchemaError::Invalid(format!(
                "type {name}: field {f} is reserved for the engine"
            )));
        }
        let why = if name == d::DECISION && d::RULING_FIELDS.contains(&f.as_str()) {
            "is part of the ruling"
        } else if rdy_model::block::DERIVED_FIELDS.contains(&f.as_str())
            || f == "key"
            || f == crate::validate::REFLECTS_FIELD
        {
            "is derived or reserved by the engine"
        } else if !t.fields.contains_key(f) {
            "is not a field of the type"
        } else {
            continue;
        };
        return Err(SchemaError::Invalid(format!(
            "type {name}: tracking field {f} {why}"
        )));
    }
    Ok(())
}

/// Area names are `^[a-z0-9][a-z0-9_-]{0,63}$` and every path pattern compiles.
fn check_areas(pack: &Pack) -> Result<(), SchemaError> {
    for (name, area) in &pack.areas {
        let b = name.as_bytes();
        let valid = (1..=64).contains(&b.len())
            && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
            && b.iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-');
        if !valid {
            return Err(SchemaError::Invalid(format!(
                "area {name:?} has an invalid name: use a-z, 0-9, '_' and '-', 1 to 64 characters, starting with a letter or digit"
            )));
        }
        for pattern in &area.paths {
            if let Err(e) = Glob::compile(pattern) {
                return Err(SchemaError::Invalid(format!(
                    "area {name:?} path {pattern:?}: {e}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_yaml(name: &str, version: &str) -> String {
        format!("name: '{name}'\nversion: '{version}'\nextends: rdy-standard\n")
    }

    #[test]
    fn rg6_a_pack_with_an_empty_version_is_refused() {
        let mut s = PackSet::with_builtin();
        let e = s
            .add_yaml_from(&pack_yaml("team", ""), "team.yaml")
            .expect_err("an empty version is refused");
        assert_eq!(
            e,
            SchemaError::Invalid("the pack version must be 1 to 256 bytes".to_string())
        );
        assert_eq!(
            e.to_string(),
            "invalid pack: the pack version must be 1 to 256 bytes"
        );
        let e = s
            .add_yaml_from(&pack_yaml("team", &"v".repeat(257)), "team.yaml")
            .expect_err("a version over 256 bytes is refused");
        assert_eq!(
            e.to_string(),
            "invalid pack: the pack version must be 1 to 256 bytes"
        );
        // nothing refused was added; 256 bytes is in bounds
        assert_eq!(
            s.resolve("team"),
            Err(SchemaError::UnknownPack("team".into()))
        );
        s.add_yaml_from(&pack_yaml("team", &"v".repeat(256)), "team.yaml")
            .expect("a version of 256 bytes is in bounds");
        assert_eq!(s.resolve("team").unwrap().version, "v".repeat(256));
        // the built-in pack is in bounds
        let std = PackSet::with_builtin().resolve("rdy-standard").unwrap();
        assert!((1..=256).contains(&std.name.len()));
        assert!((1..=256).contains(&std.version.len()));
    }

    #[test]
    fn rg6_a_pack_name_over_256_bytes_is_refused() {
        let mut s = PackSet::with_builtin();
        // 129 two-byte chars: 258 bytes, 129 chars
        let long = "é".repeat(129);
        let e = s
            .add_yaml_from(&pack_yaml(&long, "1"), "long.yaml")
            .expect_err("a name over 256 bytes is refused");
        assert_eq!(
            e.to_string(),
            "invalid pack: the pack name must be 1 to 256 bytes"
        );
        let e = s
            .add_yaml_from(&pack_yaml("", "1"), "empty.yaml")
            .expect_err("an empty name is refused");
        assert_eq!(
            e,
            SchemaError::Invalid("the pack name must be 1 to 256 bytes".to_string())
        );
        let name = "n".repeat(256);
        s.add_yaml_from(&pack_yaml(&name, "1"), "max.yaml")
            .expect("a name of 256 bytes is in bounds");
        assert_eq!(s.resolve(&name).unwrap().name, name);
    }

    /// Resolves the source form of `effective` from a pack file named `name`, beside the
    /// built-in packs.
    fn resolve_source(effective: &Pack, name: &str) -> Pack {
        let mut source = source_form(effective);
        source.name = name.to_string();
        let yaml = serde_yaml_ng::to_string(&source).unwrap();
        let mut set = PackSet::with_builtin();
        set.add_yaml_from(&yaml, "source.yaml").unwrap();
        let mut back = set.resolve(name).unwrap();
        back.name = effective.name.clone();
        back
    }

    /// The source form holds none of the members the engine adds.
    fn assert_no_engine_members(source: &Pack) {
        for t in [
            publication::PROFILE_TYPE,
            repo_link::REPO_LINK,
            policy::POLICY_TYPE,
        ] {
            assert!(!source.block_types.contains_key(t), "{t}");
            assert!(
                source
                    .block_types
                    .values()
                    .all(|def| !def.children.iter().any(|c| c == t)),
                "{t}"
            );
        }
        for l in ENGINE_LINKS {
            assert!(!source.link_types.contains(l), "{l}");
        }
        for (name, core, _, _) in forced_types() {
            if let Some(def) = source.block_types.get(name) {
                assert!(core.keys().all(|k| !def.fields.contains_key(k)), "{name}");
            }
        }
    }

    /// scc9: the source form of a resolved pack resolves to that pack again, for the built-in
    /// pack and for a custom pack that extends it, adds optional fields to the engine types it may
    /// extend, and declares types of its own.
    #[test]
    fn scc9_source_form_resolves_to_the_effective_pack() {
        let builtin = PackSet::with_builtin().resolve("rdy-standard").unwrap();
        let source = source_form(&builtin);
        assert_no_engine_members(&source);
        assert!(!source.block_types.contains_key(tree::FOLDER));
        assert!(!source.block_types.contains_key(instruction::INSTRUCTION));
        assert_eq!(resolve_source(&builtin, "copy"), builtin);
        let custom = r#"
name: team
version: "2"
extends: rdy-standard
link_types: [cites]
block_types:
  folder:
    prefix: fd
    traits: [structural]
    fields:
      owner: { kind: str }
  finding:
    prefix: F
    fields:
      severity: { kind: enum, values: [low, high] }
  source:
    prefix: S
    fields:
      publisher: { kind: str }
  instruction:
    prefix: ai
    fields:
      audience: { kind: str }
  glossary_entry:
    prefix: ge
    traits: [defines]
    fields:
      name: { kind: str, required: true }
  risk:
    prefix: rk
    traits: [normative]
    body: required
    children: [decision, note]
  section:
    prefix: s
    traits: [structural]
    fields:
      title: { kind: str, required: true }
    children: [section, prose, risk, glossary_entry, decision]
tensions:
  area_overlap: blocking
tensions_across:
  value_disagreement: blocking
areas:
  api:
    description: The API docs
    paths: ["api/**"]
"#;
        let mut set = PackSet::with_builtin();
        set.add_yaml_from(custom, "team.yaml").unwrap();
        let team = set.resolve("team").unwrap();
        let source = source_form(&team);
        assert_no_engine_members(&source);
        // the pack's own members stay: its fields on the engine types and its own types
        for (ty, field) in [
            (tree::FOLDER, "owner"),
            (supporting::FINDING, "severity"),
            (supporting::SOURCE, "publisher"),
            (instruction::INSTRUCTION, "audience"),
            ("glossary_entry", "name"),
        ] {
            assert!(source.block_types[ty].fields.contains_key(field), "{ty}");
        }
        assert!(source.link_types.contains("cites"));
        assert_eq!(resolve_source(&team, "team"), team);
    }
}
