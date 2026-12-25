//! ain3 (D-8X04F, D-YQPB6, D-4W1ZR, D-A8N0E): agent instructions as one reply. A source is one
//! captured read state of a project; its layer says where it sits in the layer order. The
//! collector walks the source's canon once in doc order ([`collect`]) and gives its
//! contribution: the menu of its rulesets and the whole bodies of its required instructions and
//! of the rulesets the call loads. The merge ([`merge`]) combines the contributions in layer
//! order, resolves each requested load id and builds the [`Reply`] that MCP and the CLI
//! serialize. Neither step looks up a file or writes. A reply holds every rule it owes, or the
//! call is refused: there is no partial success, no paging and no budget cut.
//!
//! A ruleset is a doc with instructions under it. Its menu entry gives the doc's title, the
//! text of its first prose block (its lead), its layer, whether it is required, the estimated
//! tokens of its bodies and its selectors as hints. A hint never selects a rule, except that a
//! `profile:<name>` selector of a claimed profile takes its project or person ruleset whole
//! (D-5HE10).
use crate::embedded_guide;
use crate::error::{E_BAD_INPUT, E_INTERNAL, E_IO, E_LIMIT, E_NOT_FOUND, E_VALIDATION, RdyError};
use crate::identity::{RUN_FIX, is_run};
use crate::instructions_config::{PersonPath, PersonSource, resolve_person_from_env};
use crate::kungfu;
use crate::kungfu_session::{RulesetText, SessionValues};
use crate::query::source_body;
use crate::read_state::ReadState;
use crate::rule_types::RuleRequest;
use crate::session::{Scope, Session};
use crate::signing_crypto::SigningAgent;
use rdy_model::{Block, BlockId, FieldValue, decision};
use rdy_schema::instruction::{ALL, APPLIES_TO, INSTRUCTION, LOCKED, REQUIRED_FIELD};
use rdy_schema::{Issue, Severity, validate_read_block};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fmt;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The fix of every collector bound.
pub const LIMIT_FIX: &str = "reduce the selected rulesets or the required instruction set, then call rdy_instructions again";
/// The message of a load value that is not a list of ruleset ids.
pub const BAD_LOAD: &str = "load must be a list of ruleset ids";
/// Its fix.
pub const BAD_LOAD_FIX: &str = "call rdy_instructions and pass ids from its menu";
/// The fix of a load id that names no ruleset.
pub const NOT_FOUND_FIX: &str = "call rdy_instructions and load an id from its menu";
/// The fix of a bare load id that more than one layer holds.
pub const AMBIGUOUS_FIX: &str = "use the layer-qualified id from the rdy_instructions menu";
/// The most profile names one call claims.
const MAX_PROFILES: usize = 16;

/// The work and reply bounds of one call. [`BOUNDS`] holds the numbers every call uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bounds {
    /// The most blocks one source's walk visits.
    pub visits: usize,
    /// The most rulesets one source lists.
    pub rulesets: usize,
    /// The most load ids one call takes.
    pub load_ids: usize,
    /// The most UTF-8 bytes one load id holds.
    pub load_id_bytes: usize,
    /// The most selectors one instruction holds.
    pub selectors: usize,
    /// The most UTF-8 bytes one selector holds.
    pub selector_bytes: usize,
    /// The most bytes of serialized reply JSON.
    pub reply_bytes: u64,
}

/// The bounds of every call.
pub const BOUNDS: Bounds = Bounds {
    visits: 100_000,
    rulesets: 10_000,
    load_ids: 1_024,
    load_id_bytes: 256,
    selectors: 1_024,
    selector_bytes: 256,
    reply_bytes: 16_777_216,
};

/// The refusal of a bound: `instructions exceed <limit> <unit> (found <count>)`.
pub(crate) fn exceeded(limit: u64, unit: &str, found: u64) -> RdyError {
    RdyError::new(
        E_LIMIT,
        format!("instructions exceed {limit} {unit} (found {found})"),
        LIMIT_FIX,
    )
}

/// The estimated tokens of `bytes` UTF-8 bytes of instruction bodies: `ceil(bytes / 4)`, a
/// deterministic estimate (no tokenizer); a nonempty body is never zero.
pub fn estimate_tokens(bytes: u64) -> u64 {
    bytes.div_ceil(4)
}

/// A source's place in the layer order: rdy, organization, team sets, cited sets, project,
/// person. A later layer overrides an earlier one, except that a locked rdy, organization or team
/// rule wins. Delivery shows every layer's rules and removes none. Teams sort by name for display
/// only: every team has one precedence. The built-in guide is `rdy`; a repo link delivers its
/// adopted rules as `organization`, `team:<name>` or, with no set, `cited:<alias>`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Layer {
    Rdy,
    Organization,
    Team(String),
    Cited(String),
    Project,
    Person,
}

impl Layer {
    /// The layer's precedence: 0 for rdy up to 5 for person; equal for every team.
    pub fn precedence(&self) -> u8 {
        match self {
            Layer::Rdy => 0,
            Layer::Organization => 1,
            Layer::Team(_) => 2,
            Layer::Cited(_) => 3,
            Layer::Project => 4,
            Layer::Person => 5,
        }
    }

    /// Whether a locked rule of this layer wins over a later layer: only rdy, organization and
    /// team locks do. A local `locked: true` is shown and has no force.
    pub fn locks_have_force(&self) -> bool {
        matches!(self, Layer::Rdy | Layer::Organization | Layer::Team(_))
    }

    fn parse(s: &str) -> Option<Layer> {
        match s {
            "rdy" => Some(Layer::Rdy),
            "organization" => Some(Layer::Organization),
            "project" => Some(Layer::Project),
            "person" => Some(Layer::Person),
            _ => match s.split_once(':') {
                Some(("team", n)) if !n.is_empty() => Some(Layer::Team(n.to_string())),
                Some(("cited", n)) if !n.is_empty() => Some(Layer::Cited(n.to_string())),
                _ => None,
            },
        }
    }
}

impl fmt::Display for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Layer::Rdy => f.write_str("rdy"),
            Layer::Organization => f.write_str("organization"),
            Layer::Team(n) => write!(f, "team:{n}"),
            Layer::Cited(a) => write!(f, "cited:{a}"),
            Layer::Project => f.write_str("project"),
            Layer::Person => f.write_str("person"),
        }
    }
}

impl Serialize for Layer {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Layer {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Layer, D::Error> {
        let s = Cow::<str>::deserialize(d)?;
        Layer::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("unknown layer {s:?}")))
    }
}

/// What a load id names: a stored doc, or a built-in ruleset by name.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum LoadTarget {
    /// A stored doc: its layer when the handle is qualified (`None` for a bare id), the alias of
    /// its repo link when the handle names one (organization and team handles do), and its id.
    Doc {
        layer: Option<Layer>,
        link: Option<String>,
        doc: BlockId,
    },
    /// A built-in ruleset: the name after `rdy:`.
    Builtin(String),
}

/// One requested ruleset: `project:<doc-id>`, `person:<doc-id>`, `cited:<alias>:<doc-id>`,
/// `organization:<alias>:<doc-id>`, `team:<name>:<alias>:<doc-id>`, a bare doc id that loads
/// only when one layer holds it (D-A8N0E), or `rdy:<name>` for a built-in ruleset.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct LoadId {
    pub target: LoadTarget,
    /// The id as the caller gave it.
    pub given: String,
}

/// The load ids of one call, without duplicates, in first-occurrence order, whether the call
/// asks for every built-in ruleset (`full`), and the profiles its caller claims (D-5HE10).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LoadRequest {
    ids: Vec<LoadId>,
    full: bool,
    profiles: BTreeSet<String>,
}

impl LoadRequest {
    /// The request of `ids` under [`BOUNDS`].
    pub fn parse(ids: &[String]) -> Result<LoadRequest, RdyError> {
        LoadRequest::parse_with(ids, &BOUNDS)
    }

    /// The request of `ids`: their count and each one's length are checked first (`E_LIMIT`),
    /// then each one's form (`E_BAD_INPUT`).
    pub fn parse_with(ids: &[String], b: &Bounds) -> Result<LoadRequest, RdyError> {
        if ids.len() > b.load_ids {
            return Err(exceeded(b.load_ids as u64, "load ids", ids.len() as u64));
        }
        if let Some(long) = ids.iter().find(|s| s.len() > b.load_id_bytes) {
            return Err(exceeded(
                b.load_id_bytes as u64,
                "bytes in one load id",
                long.len() as u64,
            ));
        }
        let mut out: Vec<LoadId> = Vec::with_capacity(ids.len());
        let mut seen = BTreeSet::new();
        for s in ids {
            let id = parse_load_id(s).ok_or_else(bad_load)?;
            if seen.insert(s.as_str()) {
                out.push(id);
            }
        }
        Ok(LoadRequest {
            ids: out,
            full: false,
            profiles: BTreeSet::new(),
        })
    }

    /// This request with the claimed profiles `names`; duplicates collapse. Their count is
    /// checked first (`E_LIMIT`), then each one's form, that of a run name (`E_BAD_INPUT`).
    pub fn with_profiles(mut self, names: &[String]) -> Result<LoadRequest, RdyError> {
        if names.len() > MAX_PROFILES {
            return Err(RdyError::new(
                E_LIMIT,
                format!("profile holds more than {MAX_PROFILES} names"),
                format!("state at most {MAX_PROFILES} profiles"),
            ));
        }
        if let Some(bad) = names.iter().find(|n| !is_run(n)) {
            return Err(RdyError::new(
                E_BAD_INPUT,
                format!(
                    "profile {:?} is not a profile name",
                    crate::views::clip(bad)
                ),
                RUN_FIX,
            ));
        }
        self.profiles = names.iter().cloned().collect();
        Ok(self)
    }

    /// The claimed profiles, sorted: what a host sends to another source, which checks them
    /// again.
    pub fn profiles(&self) -> Vec<&str> {
        self.profiles.iter().map(String::as_str).collect()
    }

    /// Whether a claimed profile takes a ruleset of `layer` with these selectors whole: only a
    /// project or a person ruleset, by a selector `profile:<name>` of a claimed name. In the
    /// other layers such a selector is a menu hint only (D-5HE10).
    fn claims<'a>(&self, layer: &Layer, mut selectors: impl Iterator<Item = &'a str>) -> bool {
        matches!(layer, Layer::Project | Layer::Person)
            && selectors.any(|s| {
                s.strip_prefix("profile:")
                    .is_some_and(|n| self.profiles.contains(n))
            })
    }

    /// This request with `full` set: every built-in ruleset arrives whole. Stored sources are
    /// unaffected.
    pub fn with_full(mut self, full: bool) -> LoadRequest {
        self.full = full;
        self
    }

    /// Whether the call asks for every built-in ruleset.
    pub fn full(&self) -> bool {
        self.full
    }

    /// The request of a tool's `load` value under [`BOUNDS`]: absent or null loads nothing; any
    /// value but a list of strings is `E_BAD_INPUT`.
    pub fn from_json(v: Option<&serde_json::Value>) -> Result<LoadRequest, RdyError> {
        LoadRequest::from_json_with(v, &BOUNDS)
    }

    /// [`LoadRequest::from_json`] under bounds `b`; the list's length is checked before its
    /// entries are read.
    pub fn from_json_with(
        v: Option<&serde_json::Value>,
        b: &Bounds,
    ) -> Result<LoadRequest, RdyError> {
        let items = match v {
            None | Some(serde_json::Value::Null) => return Ok(LoadRequest::default()),
            Some(serde_json::Value::Array(items)) => items,
            Some(_) => return Err(bad_load()),
        };
        if items.len() > b.load_ids {
            return Err(exceeded(b.load_ids as u64, "load ids", items.len() as u64));
        }
        let ids = items
            .iter()
            .map(|i| i.as_str().map(str::to_string).ok_or_else(bad_load))
            .collect::<Result<Vec<String>, RdyError>>()?;
        LoadRequest::parse_with(&ids, b)
    }

    pub fn ids(&self) -> &[LoadId] {
        &self.ids
    }

    /// The ids as the caller gave them, in order: what a host sends to another source, which
    /// parses them again.
    pub fn given(&self) -> Vec<&str> {
        self.ids.iter().map(|i| i.given.as_str()).collect()
    }

    /// Whether this request loads doc `doc` of `layer`, qualified or bare. `link` is the alias
    /// of the repo link that holds the doc (none for a project or person doc).
    pub(crate) fn names(&self, layer: &Layer, link: Option<&str>, doc: &BlockId) -> bool {
        self.ids.iter().any(|i| match &i.target {
            LoadTarget::Doc {
                layer: l,
                link: k,
                doc: d,
            } => {
                d == doc
                    && l.as_ref().is_none_or(|l| l == layer)
                    && k.as_deref().is_none_or(|k| Some(k) == link)
            }
            LoadTarget::Builtin(_) => false,
        })
    }

    /// Whether this request loads built-in ruleset `name`.
    fn names_builtin(&self, name: &str) -> bool {
        self.ids
            .iter()
            .any(|i| matches!(&i.target, LoadTarget::Builtin(n) if n == name))
    }
}

fn bad_load() -> RdyError {
    RdyError::new(E_BAD_INPUT, BAD_LOAD, BAD_LOAD_FIX)
}

/// Whether `n` is a built-in name: 1-64 ASCII kebab-case bytes.
fn builtin_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && !n.starts_with('-')
        && !n.ends_with('-')
        && !n.contains("--")
        && n.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

/// The layer and link alias a handle's qualifier names: `project`, `person`, `cited:<alias>`,
/// `organization:<alias>` or `team:<name>:<alias>`. An alias holds no colon, so a team name may.
pub(crate) fn parse_qualifier(q: &str) -> Option<(Layer, Option<String>)> {
    match q {
        "project" => return Some((Layer::Project, None)),
        "person" => return Some((Layer::Person, None)),
        _ => {}
    }
    let alias = |a: &str| rdy_schema::repo_link::is_valid_alias(a).then(|| a.to_string());
    match q.split_once(':')? {
        ("cited", a) => Some((Layer::Cited(alias(a)?), None)),
        ("organization", a) => Some((Layer::Organization, Some(alias(a)?))),
        ("team", rest) => {
            let (n, a) = rest.rsplit_once(':')?;
            if n.is_empty() {
                return None;
            }
            Some((Layer::Team(n.to_string()), Some(alias(a)?)))
        }
        _ => None,
    }
}

fn parse_load_id(s: &str) -> Option<LoadId> {
    let target = match s.split_once(':') {
        Some(("rdy", name)) => {
            if !builtin_name(name) {
                return None;
            }
            LoadTarget::Builtin(name.to_string())
        }
        Some(_) => {
            let (q, doc) = s.rsplit_once(':')?;
            let (layer, link) = parse_qualifier(q)?;
            LoadTarget::Doc {
                layer: Some(layer),
                link,
                doc: BlockId::parse(doc).ok()?,
            }
        }
        None => LoadTarget::Doc {
            layer: None,
            link: None,
            doc: BlockId::parse(s).ok()?,
        },
    };
    Some(LoadId {
        target,
        given: s.to_string(),
    })
}

/// The load handle of doc `doc` in `layer`: `<layer>:<doc-id>`.
fn handle(layer: &Layer, doc: &BlockId) -> String {
    format!("{layer}:{doc}")
}

/// The load handle of doc `doc` that the repo link `alias` delivers in `layer`: a `cited` layer
/// already names the link; an organization or team layer adds it, so two links of one layer, of
/// one repo under two profiles included, never share a handle.
pub(crate) fn link_handle(layer: &Layer, alias: &str, doc: &BlockId) -> String {
    match layer {
        Layer::Organization | Layer::Team(_) => format!("{layer}:{alias}:{doc}"),
        _ => handle(layer, doc),
    }
}

/// The alias of the repo link that a menu entry's handle names, for a layer that adds one.
fn handle_link<'a>(layer: &Layer, id: &'a str) -> Option<&'a str> {
    match layer {
        Layer::Organization | Layer::Team(_) => id.rsplit(':').nth(1),
        _ => None,
    }
}

/// One reason of an instruction: a `decided_by` decision's id and its statement (the source
/// read's notice when its content was removed).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reason<S = String> {
    pub id: S,
    pub statement: S,
}

/// One delivered instruction: its source block id, its ruleset's load handle, its whole body,
/// its layer, its stored lock and its reasons.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionRow<S = String> {
    pub id: S,
    pub ruleset: S,
    pub text: S,
    pub layer: Layer,
    pub locked: bool,
    pub reason: Vec<Reason<S>>,
}

/// One ruleset on the menu: its load handle, the doc's title, its lead, its layer, whether the
/// doc is required, the estimated tokens of its bodies and its distinct selectors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MenuEntry<S = String> {
    pub id: S,
    pub name: S,
    pub when: S,
    pub layer: Layer,
    pub required: bool,
    pub tokens: u64,
    pub hints: Vec<S>,
}

/// The reply of one instructions call, the same for MCP and the CLI: the required and loaded
/// instructions, the menu, and the host's warnings and hint.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reply {
    pub instructions: Vec<InstructionRow>,
    pub menu: Vec<MenuEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl Reply {
    /// The reply's JSON under [`BOUNDS`].
    pub fn to_json(&self) -> Result<Vec<u8>, RdyError> {
        self.to_json_with(&BOUNDS)
    }

    /// The reply's JSON: its bytes are counted first, without being kept, and a reply past
    /// `b.reply_bytes` is `E_LIMIT` before any buffer is allocated.
    pub fn to_json_with(&self, b: &Bounds) -> Result<Vec<u8>, RdyError> {
        let n = json_len(self);
        if n > b.reply_bytes {
            return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
        }
        let mut out = Vec::with_capacity(n as usize);
        serde_json::to_writer(&mut out, self)
            .map_err(|e| RdyError::new(E_INTERNAL, e.to_string(), "report this as a bug in rdy"))?;
        Ok(out)
    }
}

/// One source's part of a reply: its layer, its menu and its delivered rows. Only [`collect`]
/// makes one; a host carries it between processes as JSON and [`merge`] consumes it. It is not
/// a tool, a reply or a stored object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Contribution {
    layer: Layer,
    menu: Vec<MenuEntry>,
    instructions: Vec<InstructionRow>,
}

impl Contribution {
    /// The layer the source was collected as.
    pub fn layer(&self) -> &Layer {
        &self.layer
    }

    /// The menu: every ruleset of the source, with its distinct selectors as hints.
    pub fn menu(&self) -> &[MenuEntry] {
        &self.menu
    }

    /// Whether the menu lists a ruleset with load handle `handle`.
    pub fn holds(&self, handle: &str) -> bool {
        self.menu.iter().any(|m| m.id == handle)
    }

    /// The contribution of `layer` with these entries and rows, once their JSON fits
    /// `b.reply_bytes` (`E_LIMIT`). The foreign collector builds its parts here.
    pub(crate) fn assemble(
        layer: Layer,
        menu: Vec<MenuEntry>,
        instructions: Vec<InstructionRow>,
        b: &Bounds,
    ) -> Result<Contribution, RdyError> {
        let n = json_len(&ReplyView {
            instructions: &instructions,
            menu: &menu,
        });
        if n > b.reply_bytes {
            return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
        }
        Ok(Contribution {
            layer,
            menu,
            instructions,
        })
    }
}

/// A writer that counts the bytes written to it and keeps none.
struct Count(u64);

impl std::io::Write for Count {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(buf.len() as u64);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The bytes of `v`'s JSON, escapes included, counted without building it.
pub fn json_len<T: Serialize + ?Sized>(v: &T) -> u64 {
    let mut c = Count(0);
    // a count never fails to write, and these types always serialize
    let _ = serde_json::to_writer(&mut c, v);
    c.0
}

/// The borrowed shape of a reply, for counting a source's bytes before anything is copied.
#[derive(Serialize)]
struct ReplyView<'a, S: Serialize> {
    instructions: &'a [InstructionRow<S>],
    menu: &'a [MenuEntry<S>],
}

/// One doc met on the walk: its block, its first prose block and its instructions.
struct DocAcc<'a> {
    doc: &'a Block,
    lead: Option<&'a Block>,
    rules: Vec<&'a Block>,
}

/// [`collect_with`] under [`BOUNDS`].
pub fn collect(
    state: &ReadState,
    layer: Layer,
    load: &LoadRequest,
) -> Result<Contribution, RdyError> {
    collect_with(state, layer, load, &BOUNDS)
}

/// The contribution of the source `state` as layer `layer`: its canon (never a view, D-A8N0E),
/// walked once in doc order. The menu lists every ruleset. The rows are, in doc order, every
/// instruction of a required doc, of a ruleset `load` names in this layer or of one that a
/// claimed profile of `load` takes whole, and every instruction whose selectors hold `all`. Each
/// delivered instruction must pass the read schema and name decisions as its reasons
/// (`E_VALIDATION`, labelled with the source). Every count is checked before anything is copied
/// (`E_LIMIT`). A store refusal stays the refusal.
pub fn collect_with(
    state: &ReadState,
    layer: Layer,
    load: &LoadRequest,
    b: &Bounds,
) -> Result<Contribution, RdyError> {
    if layer == Layer::Rdy {
        return Err(RdyError::new(
            E_INTERNAL,
            "a stored source cannot be the rdy layer",
            "report this as a bug in the host",
        ));
    }
    let m = state.materialized(&Scope::Canon)?;
    let sets = rulesets_of(&m, b)?;
    let pack = state.pack();
    let mut menu: Vec<MenuEntry<Cow<str>>> = Vec::with_capacity(sets.len());
    let mut rows: Vec<InstructionRow<Cow<str>>> = vec![];
    for set in &sets {
        let id = handle(&layer, &set.doc.id);
        let required = set.doc.fields.get(REQUIRED_FIELD) == Some(&FieldValue::Bool(true));
        let whole = required
            || load.names(&layer, None, &set.doc.id)
            || load.claims(&layer, set.rules.iter().flat_map(|r| selectors(r)));
        let mut bytes: u64 = 0;
        let mut hints: Vec<Cow<str>> = vec![];
        let mut seen = BTreeSet::new();
        for r in &set.rules {
            let text = text_of(r);
            bytes = bytes
                .checked_add(text.len() as u64)
                .ok_or_else(|| exceeded(u64::MAX, "bytes of instruction bodies", u64::MAX))?;
            let sels = selectors(r);
            for s in &sels {
                if seen.insert(*s) {
                    hints.push(Cow::Borrowed(*s));
                }
            }
            if whole || sels.contains(&ALL) {
                check(pack, &m, r, &layer)?;
                rows.push(InstructionRow {
                    id: Cow::Borrowed(r.id.as_str()),
                    ruleset: Cow::Owned(id.clone()),
                    text,
                    layer: layer.clone(),
                    locked: r.fields.get(LOCKED) == Some(&FieldValue::Bool(true)),
                    reason: reasons(&m, r),
                });
            }
        }
        menu.push(MenuEntry {
            id: Cow::Owned(id),
            name: Cow::Borrowed(set.doc.field_str("title").unwrap_or("")),
            when: set.lead.map(text_of).unwrap_or(Cow::Borrowed("")),
            layer: layer.clone(),
            required,
            tokens: estimate_tokens(bytes),
            hints,
        });
    }
    let n = json_len(&ReplyView {
        instructions: &rows,
        menu: &menu,
    });
    if n > b.reply_bytes {
        return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
    }
    Ok(Contribution {
        layer,
        menu: menu.into_iter().map(owned_entry).collect(),
        instructions: rows.into_iter().map(owned_row).collect(),
    })
}

/// The rulesets of the canon `m`, in doc order: each doc that holds an instruction, with its
/// lead and its instructions in walk order. The walk visits at most `b.visits` blocks; the
/// rulesets and every instruction's selectors are bounded before anything is copied (`E_LIMIT`).
fn rulesets_of<'m>(m: &'m crate::Materialized, b: &Bounds) -> Result<Vec<DocAcc<'m>>, RdyError> {
    if m.len() > b.visits {
        return Err(exceeded(
            b.visits as u64,
            "blocks in one source",
            m.len() as u64,
        ));
    }
    // the walk: depth first, in order; each block knows the doc it is in
    let mut docs: Vec<DocAcc> = vec![];
    let mut stack: Vec<(&Block, Option<usize>)> = m
        .children(None)
        .into_iter()
        .rev()
        .map(|c| (c, None))
        .collect();
    let mut visited = 0usize;
    while let Some((blk, inside)) = stack.pop() {
        visited += 1;
        if visited > b.visits {
            return Err(exceeded(
                b.visits as u64,
                "blocks in one source",
                visited as u64,
            ));
        }
        let here = if blk.block_type == rdy_model::tree::DOC {
            docs.push(DocAcc {
                doc: blk,
                lead: None,
                rules: vec![],
            });
            Some(docs.len() - 1)
        } else {
            inside
        };
        if let Some(i) = here.filter(|_| blk.block_type != rdy_model::tree::DOC) {
            let acc = &mut docs[i];
            if blk.block_type == INSTRUCTION {
                acc.rules.push(blk);
            } else if blk.block_type == "prose"
                && acc.lead.is_none()
                && !source_body(blk).trim().is_empty()
            {
                acc.lead = Some(blk);
            }
        }
        stack.extend(
            m.children(Some(&blk.id))
                .into_iter()
                .rev()
                .map(|c| (c, here)),
        );
    }
    let sets: Vec<DocAcc> = docs.into_iter().filter(|d| !d.rules.is_empty()).collect();
    if sets.len() > b.rulesets {
        return Err(exceeded(b.rulesets as u64, "rulesets", sets.len() as u64));
    }
    // the selectors of every rule, bounded before any is copied
    for set in &sets {
        for r in &set.rules {
            if let Some(FieldValue::List(items)) = r.fields.get(APPLIES_TO) {
                if items.len() > b.selectors {
                    return Err(exceeded(
                        b.selectors as u64,
                        "selectors in one instruction",
                        items.len() as u64,
                    ));
                }
                if let Some(n) = items
                    .iter()
                    .filter_map(FieldValue::as_str)
                    .map(str::len)
                    .find(|n| *n > b.selector_bytes)
                {
                    return Err(exceeded(
                        b.selector_bytes as u64,
                        "bytes in one selector",
                        n as u64,
                    ));
                }
            }
        }
    }
    Ok(sets)
}

/// A block's text as a source read shows it: its body, or the notice of removed content.
pub(crate) fn text_of(b: &Block) -> Cow<'_, str> {
    if b.is_redacted() {
        Cow::Owned(source_body(b))
    } else {
        Cow::Borrowed(b.body.as_str())
    }
}

/// The string selectors of an instruction, in order.
pub(crate) fn selectors(b: &Block) -> Vec<&str> {
    match b.fields.get(APPLIES_TO) {
        Some(FieldValue::List(items)) => items.iter().filter_map(FieldValue::as_str).collect(),
        _ => vec![],
    }
}

/// The read schema's issues of a delivered instruction, and its reason check: every
/// `decided_by` target is a decision of the source (a removed version keeps no links and is
/// not checked). Any error refuses the call with the source's label and the original issues.
fn check(
    pack: &rdy_schema::Pack,
    m: &crate::Materialized,
    r: &Block,
    layer: &Layer,
) -> Result<(), RdyError> {
    let parent = r.parent.as_ref().and_then(|p| m.get(p));
    let mut issues: Vec<Issue> = validate_read_block(pack, r, parent)
        .into_iter()
        .filter(|i| i.severity == Severity::Error)
        .collect();
    if !r.is_redacted() && issues.is_empty() {
        let targets = r.links.get(decision::DECIDED_BY);
        let ok = targets.is_some_and(|ls| {
            !ls.is_empty()
                && ls.iter().all(|l| {
                    m.get(&l.target)
                        .is_some_and(|t| t.block_type == decision::DECISION)
                })
        });
        if !ok {
            issues.push(rdy_schema::instruction::reason_issue(r));
        }
    }
    match issues.first() {
        None => Ok(()),
        Some(first) => {
            let mut e = RdyError::new(
                E_VALIDATION,
                format!("{layer} source: {}", first.message),
                first.fix.clone(),
            );
            e.issues = issues;
            Err(e)
        }
    }
}

/// The reasons of a delivered instruction, in link order: each decision's id and statement.
fn reasons<'a>(m: &'a crate::Materialized, r: &'a Block) -> Vec<Reason<Cow<'a, str>>> {
    r.links
        .get(decision::DECIDED_BY)
        .map(|ls| {
            ls.iter()
                .filter_map(|l| m.get(&l.target))
                .map(|t| Reason {
                    id: Cow::Borrowed(t.id.as_str()),
                    statement: if t.is_redacted() {
                        Cow::Owned(source_body(t))
                    } else {
                        Cow::Borrowed(t.field_str("statement").unwrap_or(""))
                    },
                })
                .collect()
        })
        .unwrap_or_default()
}

fn owned_row(r: InstructionRow<Cow<str>>) -> InstructionRow {
    InstructionRow {
        id: r.id.into_owned(),
        ruleset: r.ruleset.into_owned(),
        text: r.text.into_owned(),
        layer: r.layer,
        locked: r.locked,
        reason: r
            .reason
            .into_iter()
            .map(|x| Reason {
                id: x.id.into_owned(),
                statement: x.statement.into_owned(),
            })
            .collect(),
    }
}

fn owned_entry(e: MenuEntry<Cow<str>>) -> MenuEntry {
    MenuEntry {
        id: e.id.into_owned(),
        name: e.name.into_owned(),
        when: e.when.into_owned(),
        layer: e.layer,
        required: e.required,
        tokens: e.tokens,
        hints: e.hints.into_iter().map(Cow::into_owned).collect(),
    }
}

/// [`merge_with`] under [`BOUNDS`].
pub fn merge(sources: Vec<Contribution>, load: &LoadRequest) -> Result<Reply, RdyError> {
    merge_with(sources, load, &BOUNDS)
}

/// The reply of `sources`: their rows and menus in layer order (each source's in its doc
/// order), once every id of `load` names exactly one ruleset. A qualified id needs its layer's
/// ruleset; a bare id one layer's only (`E_BAD_INPUT` when more hold it). An id that names no
/// ruleset is `E_NOT_FOUND`. The reply's JSON bytes are bounded (`E_LIMIT`). Two sources of
/// one layer are a host error.
pub fn merge_with(
    mut sources: Vec<Contribution>,
    load: &LoadRequest,
    b: &Bounds,
) -> Result<Reply, RdyError> {
    sources.sort_by(|x, y| {
        x.layer
            .precedence()
            .cmp(&y.layer.precedence())
            .then(x.layer.cmp(&y.layer))
    });
    if let Some(w) = sources.windows(2).find(|w| w[0].layer == w[1].layer) {
        return Err(RdyError::new(
            E_INTERNAL,
            format!("two instruction sources are layer {}", w[0].layer),
            "report this as a bug in the host",
        ));
    }
    for id in load.ids() {
        let holders: Vec<&Layer> = sources
            .iter()
            .filter(|s| match &id.target {
                LoadTarget::Builtin(_) => s.layer == Layer::Rdy,
                LoadTarget::Doc { layer, .. } => {
                    s.layer != Layer::Rdy && layer.as_ref().is_none_or(|l| *l == s.layer)
                }
            })
            .filter(|s| match &id.target {
                LoadTarget::Builtin(name) => {
                    let h = format!("rdy:{name}");
                    s.menu.iter().any(|m| m.id == h)
                }
                LoadTarget::Doc { link, doc, .. } => s.menu.iter().any(|m| {
                    m.id.rsplit(':').next() == Some(doc.as_str())
                        && link
                            .as_deref()
                            .is_none_or(|k| handle_link(&s.layer, &m.id) == Some(k))
                }),
            })
            .map(|s| &s.layer)
            .collect();
        match holders.len() {
            0 => {
                return Err(RdyError::new(
                    E_NOT_FOUND,
                    format!("ruleset {} was not found", id.given),
                    NOT_FOUND_FIX,
                ));
            }
            1 => {}
            _ => {
                let names: Vec<String> = holders.iter().map(|l| l.to_string()).collect();
                return Err(RdyError::new(
                    E_BAD_INPUT,
                    format!("ruleset {} occurs in {}", id.given, names.join(" and ")),
                    AMBIGUOUS_FIX,
                ));
            }
        }
    }
    let mut reply = Reply::default();
    for s in sources {
        reply.instructions.extend(s.instructions);
        reply.menu.extend(s.menu);
    }
    let n = json_len(&reply);
    if n > b.reply_bytes {
        return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
    }
    Ok(reply)
}

/// The line a session's overview and briefings carry until one of its instructions calls
/// succeeds (ain4). It is part of the reply, never of the briefing's facts or tokens.
pub const REMINDER: &str = "Call rdy_instructions at the start of every task.";

/// The reply key that carries [`REMINDER`].
pub const REMINDER_KEY: &str = "reminder";

/// The hint of a person layer with no meta project at `path`.
pub fn create_hint(path: &Path) -> String {
    format!(
        "Run rdy setup to create your own rules project at {}. Tell the person when setup finishes.",
        path.display()
    )
}

/// What a projectless connection adds to [`create_hint`]: its server needs a new connection.
pub const PROJECTLESS_SUFFIX: &str = "Reconnect this MCP server after setup.";

/// The hint of a session whose project is the meta project.
pub const META_SESSION_HINT: &str = "This session is on your own rules project. Use it for your rules. For other work, run rdy init in a folder and reconnect.";

/// The hint of a projectless connection whose meta project now exists.
pub const META_READY_HINT: &str = "Your own rules project is ready. Reconnect this MCP server to use it. For other work, run rdy init in a folder and reconnect.";

/// The contribution of the built-in guide (layer `rdy`): every ruleset on the menu, whole when
/// required, named by `load` or asked for by `load.full()`. It is made from the static
/// catalogue alone: no store, disk or network is read. Its rows are the catalogue's source rows;
/// the value line of a ruleset that owns tools is added for the caller by [`deliver_valued`], and
/// a menu size counts that line (D-Y18E1), which has one length for every value. Its reply bytes
/// are bounded like a stored source's (`E_LIMIT`).
pub fn builtin(load: &LoadRequest) -> Result<Contribution, RdyError> {
    builtin_with(load, &BOUNDS)
}

/// [`builtin`] under bounds `b`.
pub fn builtin_with(load: &LoadRequest, b: &Bounds) -> Result<Contribution, RdyError> {
    let mut menu = Vec::with_capacity(embedded_guide::RULESETS.len());
    let mut rows = vec![];
    for set in embedded_guide::RULESETS {
        let id = format!("rdy:{}", set.name);
        let whole = set.required || load.full() || load.names_builtin(set.name);
        let owner = kungfu::owner(set.name);
        let added = owner
            .zip(set.rows.last())
            .map_or(0, |(o, last)| o.added_bytes(last.text));
        let bytes: u64 = set.rows.iter().map(|r| r.text.len() as u64).sum::<u64>() + added;
        if whole {
            rows.extend(set.rows.iter().map(|r| InstructionRow {
                id: r.id.to_string(),
                ruleset: id.clone(),
                text: r.text.to_string(),
                layer: Layer::Rdy,
                locked: r.locked,
                reason: vec![],
            }));
        }
        menu.push(MenuEntry {
            id,
            name: set.title.to_string(),
            when: set.when.to_string(),
            layer: Layer::Rdy,
            required: set.required,
            tokens: estimate_tokens(bytes),
            hints: vec![],
        });
    }
    let n = json_len(&ReplyView {
        instructions: &rows,
        menu: &menu,
    });
    if n > b.reply_bytes {
        return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
    }
    Ok(Contribution {
        layer: Layer::Rdy,
        menu,
        instructions: rows,
    })
}

/// One instruction as an inventory lists it: its id, its string selectors in order, and the
/// lower-case hex SHA-256 of its text as a source read shows it (a removed body's notice). An
/// inventory row never holds the text.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryRow {
    pub id: String,
    pub selectors: Vec<String>,
    pub digest: String,
}

/// One ruleset as an inventory lists it: its load handle, its layer, whether it is required,
/// whether it has a session value, the digest of its handle and rows, and its rows in delivery
/// order. A built-in ruleset that owns no tool and a standalone instruction (a cited rule whose
/// doc the delivery does not hold) have no value. The digest is the lower-case hex SHA-256 of
/// [`RULESET_DOMAIN`], then the handle, the row count and each row's id and text, each string
/// as its UTF-8 bytes after their length, every length and the count unsigned 64-bit
/// little-endian. `rows` serializes last.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryEntry {
    pub handle: String,
    pub layer: Layer,
    pub required: bool,
    pub valued: bool,
    pub digest: String,
    pub rows: Vec<InventoryRow>,
}

/// The domain of a ruleset digest in an inventory.
pub const RULESET_DOMAIN: &[u8] = b"rdy-instruction-ruleset-1\0";

/// The rulesets of one or more sources, without their text: each layer in layer order, each
/// source's rulesets in its delivery order. A host carries one between processes as JSON; it is
/// not a tool reply and not a stored object. Its JSON is bounded like a reply's (`E_LIMIT`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    entries: Vec<InventoryEntry>,
}

impl Inventory {
    pub fn entries(&self) -> &[InventoryEntry] {
        &self.entries
    }

    /// The ruleset with load handle `handle`.
    pub fn entry(&self, handle: &str) -> Option<&InventoryEntry> {
        self.entries.iter().find(|e| e.handle == handle)
    }

    /// The inventories `parts` as one, in layer order, each part's order kept within its
    /// layers. Two parts that hold one layer are a host error; the merged JSON is bounded by
    /// `b.reply_bytes` (`E_LIMIT`).
    pub fn merge(parts: Vec<Inventory>, b: &Bounds) -> Result<Inventory, RdyError> {
        let mut owner: Vec<(&Layer, usize)> = vec![];
        for (i, part) in parts.iter().enumerate() {
            for e in &part.entries {
                match owner.iter().find(|(l, _)| **l == e.layer) {
                    Some((_, j)) if *j != i => {
                        return Err(RdyError::new(
                            E_INTERNAL,
                            format!("two instruction sources are layer {}", e.layer),
                            "report this as a bug in the host",
                        ));
                    }
                    Some(_) => {}
                    None => owner.push((&e.layer, i)),
                }
            }
        }
        let mut entries: Vec<InventoryEntry> = parts.into_iter().flat_map(|p| p.entries).collect();
        entries.sort_by(|x, y| {
            x.layer
                .precedence()
                .cmp(&y.layer.precedence())
                .then(x.layer.cmp(&y.layer))
        });
        let merged = Inventory { entries };
        let n = json_len(&merged);
        if n > b.reply_bytes {
            return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
        }
        Ok(merged)
    }
}

/// One instruction a source hands to an [`InventoryBuilder`], borrowed from the source.
pub(crate) struct RowSource<'r> {
    pub(crate) id: &'r str,
    pub(crate) text: Cow<'r, str>,
    pub(crate) selectors: Vec<&'r str>,
}

/// The borrowed shape of an [`InventoryRow`], for counting its JSON before anything is copied.
#[derive(Serialize)]
struct RowView<'a> {
    id: &'a str,
    selectors: &'a [&'a str],
    digest: &'a str,
}

/// Builds an inventory under one reply-byte bound. It counts the exact JSON bytes of every
/// entry before copying it and keeps no entry once the count passes the bound, so a refused
/// inventory holds at most one ruleset's borrowed selectors at a time; the refusal still names
/// the whole count.
pub(crate) struct InventoryBuilder<'b> {
    b: &'b Bounds,
    total: u64,
    added: usize,
    entries: Vec<InventoryEntry>,
}

impl<'b> InventoryBuilder<'b> {
    pub(crate) fn new(b: &'b Bounds) -> InventoryBuilder<'b> {
        InventoryBuilder {
            b,
            total: json_len(&Inventory::default()),
            added: 0,
            entries: vec![],
        }
    }

    /// Adds the ruleset `handle` of `layer` with the instructions `rows`, in their order.
    pub(crate) fn add(
        &mut self,
        handle: String,
        layer: Layer,
        required: bool,
        valued: bool,
        rows: Vec<RowSource<'_>>,
    ) {
        let mut set = Sha256::new();
        set.update(RULESET_DOMAIN);
        prefixed(&mut set, &handle);
        set.update((rows.len() as u64).to_le_bytes());
        let mut digests = Vec::with_capacity(rows.len());
        let mut row_bytes: u64 = 0;
        for r in &rows {
            prefixed(&mut set, r.id);
            prefixed(&mut set, &r.text);
            let digest = hex(&Sha256::digest(r.text.as_bytes()));
            row_bytes = row_bytes.saturating_add(json_len(&RowView {
                id: r.id,
                selectors: &r.selectors,
                digest: &digest,
            }));
            digests.push(digest);
        }
        let mut entry = InventoryEntry {
            handle,
            layer,
            required,
            valued,
            digest: hex(&set.finalize()),
            rows: vec![],
        };
        // the entry's bytes: its head with empty rows, the rows, the commas between them, and the
        // comma before it
        let bytes = json_len(&entry)
            .saturating_add(row_bytes)
            .saturating_add(rows.len().saturating_sub(1) as u64)
            .saturating_add(u64::from(self.added > 0));
        self.added += 1;
        self.total = self.total.saturating_add(bytes);
        if self.total > self.b.reply_bytes {
            self.entries = vec![];
            return;
        }
        entry.rows = rows
            .into_iter()
            .zip(digests)
            .map(|(r, digest)| InventoryRow {
                id: r.id.to_string(),
                selectors: r.selectors.into_iter().map(str::to_string).collect(),
                digest,
            })
            .collect();
        self.entries.push(entry);
    }

    pub(crate) fn finish(self) -> Result<Inventory, RdyError> {
        if self.total > self.b.reply_bytes {
            return Err(exceeded(
                self.b.reply_bytes,
                "bytes of reply JSON",
                self.total,
            ));
        }
        let inv = Inventory {
            entries: self.entries,
        };
        debug_assert_eq!(json_len(&inv), self.total);
        Ok(inv)
    }
}

fn prefixed(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// [`inventory_with`] under [`BOUNDS`].
pub fn inventory(state: &ReadState, layer: Layer) -> Result<Inventory, RdyError> {
    inventory_with(state, layer, &BOUNDS)
}

/// The inventory of the source `state` as layer `layer`: the rulesets [`collect_with`] lists, in
/// its menu order, each with every instruction in its row order, under the collector's bounds
/// and with its refusals. It copies no instruction text and delivers nothing, so it checks no
/// read schema.
pub fn inventory_with(state: &ReadState, layer: Layer, b: &Bounds) -> Result<Inventory, RdyError> {
    if layer == Layer::Rdy {
        return Err(RdyError::new(
            E_INTERNAL,
            "a stored source cannot be the rdy layer",
            "report this as a bug in the host",
        ));
    }
    let m = state.materialized(&Scope::Canon)?;
    let sets = rulesets_of(&m, b)?;
    let mut out = InventoryBuilder::new(b);
    for set in &sets {
        let rows = set
            .rules
            .iter()
            .map(|r| RowSource {
                id: r.id.as_str(),
                text: text_of(r),
                selectors: selectors(r),
            })
            .collect();
        out.add(
            handle(&layer, &set.doc.id),
            layer.clone(),
            set.doc.fields.get(REQUIRED_FIELD) == Some(&FieldValue::Bool(true)),
            true,
            rows,
        );
    }
    out.finish()
}

/// [`cited_inventory_with`] under [`BOUNDS`].
pub fn cited_inventory(state: &ReadState) -> Result<Inventory, RdyError> {
    cited_inventory_with(state, &BOUNDS)
}

/// The inventory of the layers the project's repo links add: the rulesets their delivery lists,
/// in its order, under its bounds.
pub fn cited_inventory_with(state: &ReadState, b: &Bounds) -> Result<Inventory, RdyError> {
    crate::foreign_instructions::inventory(state, b)
}

/// [`builtin_inventory_with`] under [`BOUNDS`].
pub fn builtin_inventory() -> Result<Inventory, RdyError> {
    builtin_inventory_with(&BOUNDS)
}

/// The inventory of the built-in guide: all its compiled rulesets in catalogue order, each row's
/// digest taken over its source text (a value line is never part of it). Only the rulesets that
/// own tools have a value.
pub fn builtin_inventory_with(b: &Bounds) -> Result<Inventory, RdyError> {
    let mut out = InventoryBuilder::new(b);
    for set in embedded_guide::RULESETS {
        let rows = set
            .rows
            .iter()
            .map(|r| RowSource {
                id: r.id,
                text: Cow::Borrowed(r.text),
                selectors: vec![],
            })
            .collect();
        out.add(
            format!("rdy:{}", set.name),
            Layer::Rdy,
            set.required,
            kungfu::owner(set.name).is_some(),
            rows,
        );
    }
    out.finish()
}

/// Who asks for instructions: the caller's actor and run. A host that reads another source
/// asks it as this caller, never as the human.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Caller {
    pub actor: String,
    pub run: Option<String>,
}

/// A rule request for the meta project (FW-MH.rules, D-ZSRBN), with all a host needs to carry it:
/// who asks, what they ask, and the signer of this one call.
#[derive(Clone)]
pub struct ForwardedRule<'a> {
    /// The caller's whole session. A host checks its role here, before any connection, and never
    /// claims the person's actor.
    pub session: &'a Session,
    /// The agent a command line names; absent over MCP, where the session is the relay.
    pub relayed_by: Option<&'a str>,
    pub request: &'a RuleRequest,
    /// The caller's signer for this call: meta's daemon asks it while no writer waits.
    pub agent: Arc<dyn SigningAgent>,
}

/// The refusal of a rule for the meta project on a host that cannot write it.
pub fn no_rule_host() -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        "rdy_rule needs a host that can write the meta project",
        "use rdy mcp or rdy rule with the daemon",
    )
}

/// The host's reader of the person layer (D-YQPB6): where the meta project is, and its
/// contribution. The engine never opens another project's store itself; the host reads it
/// through that project's own daemon, or opens it when no process holds it. A host that can also
/// write that project implements [`PersonHost::write_rule`].
pub trait PersonHost: Send + Sync {
    /// The person source, from the user config alone.
    fn locate(&self) -> Result<PersonSource, RdyError> {
        resolve_person_from_env()
    }

    /// The human actor of the project at `project`, from the same config as [`PersonHost::locate`].
    fn person_actor(&self, project: &Path) -> Result<String, RdyError> {
        crate::config_levels::human_actor_for_env(project)
    }

    /// The contribution of the meta project at `meta`, its path as configured, as the person
    /// layer for `load`. A refusal of that project stays the refusal.
    fn fetch(
        &self,
        meta: &Path,
        load: &LoadRequest,
        caller: &Caller,
    ) -> Result<Contribution, RdyError>;

    /// Runs `rule` in the meta project at `meta`, its path as configured, and returns the reply as
    /// `rdy_rule` gives it. A refusal of that project stays the refusal, whole. The default opens
    /// nothing and refuses: a host that only reads cannot write another project.
    fn write_rule(
        &self,
        meta: &Path,
        rule: &ForwardedRule<'_>,
    ) -> Result<serde_json::Value, RdyError> {
        let _ = (meta, rule);
        Err(no_rule_host())
    }

    /// Counts `observations`, the person layer's misses of one instructions call, in the meta
    /// project at `meta` for `caller` (D-YQPB6, D-FPHWP): its own count file, through the same
    /// route as [`PersonHost::fetch`]. The meta project counts only a ruleset its contribution
    /// holds. No value, secret or instruction text is sent. The default counts nothing; a
    /// failure is the caller's to ignore, never the call's.
    fn record(
        &self,
        meta: &Path,
        caller: &Caller,
        observations: &[crate::kungfu_counts::Observation],
    ) -> Result<(), RdyError> {
        let _ = (meta, caller, observations);
        Ok(())
    }
}

/// Where the person layer is for one call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PersonPlace {
    /// The meta project is the project the call reads: it is read once, as the person layer.
    ThisProject,
    /// Another project, at its path as configured (its refusals name it so).
    Elsewhere(PathBuf),
    /// No meta project: an empty person layer, with this hint.
    Missing(String),
}

/// The place of `person` for a call whose project root is `project` (none outside a project).
/// A path with neither `.rdy.yaml` nor `.rdy` is no project (an empty person layer and the
/// setup hint naming it); any other path is a project, and its open says what is wrong with
/// it. The same directory under another spelling is the same project.
pub fn place_person(project: Option<&Path>, person: &PersonPath) -> Result<PersonPlace, RdyError> {
    let meta = match person {
        PersonPath::Unavailable => {
            return Ok(PersonPlace::Missing(
                crate::instructions_config::NO_HOME_MESSAGE.to_string(),
            ));
        }
        PersonPath::Override(p) | PersonPath::Default(p) => p,
    };
    let marked = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if !marked(&meta.join(crate::config_levels::PROJECT_FILE)) && !marked(&meta.join(".rdy")) {
        let mut hint = create_hint(meta);
        if project.is_none() {
            hint.push(' ');
            hint.push_str(PROJECTLESS_SUFFIX);
        }
        return Ok(PersonPlace::Missing(hint));
    }
    let canonical = |p: &Path| {
        std::fs::canonicalize(p).map_err(|e| {
            RdyError::new(
                E_IO,
                format!("cannot resolve {}: {e}", p.display()),
                "check that the path exists and that you can read it",
            )
        })
    };
    let same = match project {
        Some(root) => canonical(root)? == canonical(meta)?,
        None => false,
    };
    Ok(if same {
        PersonPlace::ThisProject
    } else {
        PersonPlace::Elsewhere(meta.clone())
    })
}

/// The refusal of a call whose person layer is another project while its host has no reader.
fn no_person_reader(meta: &Path) -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        format!(
            "rdy_instructions reads the person layer at {} through the daemon, and this session runs without one",
            meta.display()
        ),
        "drop --no-daemon",
    )
}

/// Counts `observations` of `caller` in the count file of the project whose `.rdy` directory is
/// `rdy_dir`: the person layer's misses that a host forwards to the meta project (D-YQPB6). Only
/// a ruleset that `part`, this project's own person contribution, lists is counted, and at most
/// [`crate::kungfu_counts::MAX_OBSERVATIONS`]. A count that cannot be made is dropped.
pub fn count_person(
    rdy_dir: &Path,
    part: &Contribution,
    caller: &Caller,
    observations: &[crate::kungfu_counts::Observation],
) {
    let held: Vec<&crate::kungfu_counts::Observation> = observations
        .iter()
        .take(crate::kungfu_counts::MAX_OBSERVATIONS)
        .filter(|o| part.layer == Layer::Person && part.holds(&o.ruleset))
        .collect();
    if held.is_empty() {
        return;
    }
    let Ok(rec) = crate::kungfu_counts::Recorder::for_project(rdy_dir) else {
        return;
    };
    for o in held {
        rec.record(&caller.actor, caller.run.as_deref(), &o.ruleset, o.case);
    }
}

/// [`deliver_with`] under [`BOUNDS`].
pub fn deliver(
    project: Option<(&ReadState, &Path)>,
    load: &LoadRequest,
    caller: &Caller,
    host: Option<&dyn PersonHost>,
) -> Result<Reply, RdyError> {
    deliver_with(project, load, caller, host, &BOUNDS)
}

/// One public instructions call: the project's captured state (none outside a project) and the
/// person layer, each read once, merged into one reply. The person source is located first (a
/// config refusal is the call's); the project's contribution is collected from its captured
/// state before the host reads another project. A missing meta project is an empty person
/// layer with the setup hint. The built-in guide (layer `rdy`) is added here once, so no host
/// adds it. The user config's warnings ride on the reply. The whole reply is bounded (`E_LIMIT`).
pub fn deliver_with(
    project: Option<(&ReadState, &Path)>,
    load: &LoadRequest,
    caller: &Caller,
    host: Option<&dyn PersonHost>,
    b: &Bounds,
) -> Result<Reply, RdyError> {
    deliver_placed(project, load, caller, host, b).map(|(reply, _)| reply)
}

/// [`deliver_with`], with the meta project's path when the person layer is another project.
fn deliver_placed(
    project: Option<(&ReadState, &Path)>,
    load: &LoadRequest,
    caller: &Caller,
    host: Option<&dyn PersonHost>,
    b: &Bounds,
) -> Result<(Reply, Option<PathBuf>), RdyError> {
    let mut elsewhere = None;
    let source = match host {
        Some(h) => h.locate()?,
        None => resolve_person_from_env()?,
    };
    let place = place_person(project.map(|p| p.1), &source.path)?;
    let mut sources = Vec::with_capacity(3);
    sources.push(builtin_with(load, b)?);
    let mut hint = None;
    match place {
        PersonPlace::ThisProject => {
            if let Some((state, _)) = project {
                sources.push(collect_with(state, Layer::Person, load, b)?);
            }
            hint = Some(META_SESSION_HINT.to_string());
        }
        PersonPlace::Elsewhere(meta) => {
            if project.is_none() {
                hint = Some(META_READY_HINT.to_string());
            }
            if let Some((state, _)) = project {
                sources.push(collect_with(state, Layer::Project, load, b)?);
            }
            let host = host.ok_or_else(|| no_person_reader(&meta))?;
            let person = host.fetch(&meta, load, caller)?;
            elsewhere = Some(meta.clone());
            if person.layer != Layer::Person {
                return Err(RdyError::new(
                    E_INTERNAL,
                    format!("the person source answered as layer {}", person.layer),
                    "report this as a bug in the host",
                ));
            }
            sources.push(person);
        }
        PersonPlace::Missing(h) => {
            if let Some((state, _)) = project {
                sources.push(collect_with(state, Layer::Project, load, b)?);
            }
            hint = Some(h);
        }
    }
    // the cited layers of the project: read once, from the one captured state
    if let Some((state, _)) = project {
        sources.extend(crate::foreign_instructions::collect(state, load, b)?);
    }
    let mut reply = merge_with(sources, load, b)?;
    reply.warnings = source
        .warnings
        .iter()
        .map(|w| serde_json::to_value(w).unwrap_or(serde_json::Value::Null))
        .collect();
    reply.hint = hint;
    let n = json_len(&reply);
    if n > b.reply_bytes {
        return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
    }
    Ok((reply, elsewhere))
}

/// One complete ruleset a reply delivered with a session value: its load handle, its layer and
/// the value its line states.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Valued {
    pub handle: String,
    pub layer: Layer,
    pub value: String,
}

/// One public instructions reply with its session values (D-FPHWP): the reply as the caller gets
/// it, every value line in place, and the complete rulesets it delivered with a value, in reply
/// order. `valued` is for the host's marks and checks; it is never part of the reply's JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Delivered {
    pub reply: Reply,
    pub valued: Vec<Valued>,
    /// The meta project at its configured path, when the person layer is another project: where
    /// its misses are counted.
    pub person: Option<PathBuf>,
}

/// [`deliver_valued_with`] under [`BOUNDS`].
pub fn deliver_valued(
    project: Option<(&ReadState, &Path)>,
    load: &LoadRequest,
    caller: &Caller,
    host: Option<&dyn PersonHost>,
    values: &SessionValues,
) -> Result<Delivered, RdyError> {
    deliver_valued_with(project, load, caller, host, values, &BOUNDS)
}

/// [`deliver_with`], then each complete ruleset that has a value gets one line at the end of its
/// final row, stating `caller`'s value of it under `values`, the serving project's secret. A
/// built-in owner's line is the base line with its value; a stored ruleset's is
/// [`crate::kungfu::stored_line`]. A ruleset is complete when the reply holds it whole: required,
/// loaded, or (a built-in one) asked for by `full`, with every row of a cited ruleset there. A
/// partial ruleset, a menu entry, a standalone cited group and a built-in ruleset that owns no
/// tool get no value and no line. A project or person ruleset that a claimed profile takes is
/// complete too. The whole reply, lines included, is bounded (`E_LIMIT`).
pub fn deliver_valued_with(
    project: Option<(&ReadState, &Path)>,
    load: &LoadRequest,
    caller: &Caller,
    host: Option<&dyn PersonHost>,
    values: &SessionValues,
    b: &Bounds,
) -> Result<Delivered, RdyError> {
    let (mut reply, person) = deliver_placed(project, load, caller, host, b)?;
    let valued = add_values(&mut reply, load, project.map(|p| p.0), caller, values, b)?;
    let n = json_len(&reply);
    if n > b.reply_bytes {
        return Err(exceeded(b.reply_bytes, "bytes of reply JSON", n));
    }
    Ok(Delivered {
        reply,
        valued,
        person,
    })
}

/// The doc id a stored handle ends with.
fn doc_of_handle(handle: &str) -> Option<BlockId> {
    BlockId::parse(handle.rsplit(':').next()?).ok()
}

/// Adds the value lines of the complete rulesets of `reply` and names them, in menu order.
fn add_values(
    reply: &mut Reply,
    load: &LoadRequest,
    state: Option<&ReadState>,
    caller: &Caller,
    values: &SessionValues,
    b: &Bounds,
) -> Result<Vec<Valued>, RdyError> {
    let Reply {
        instructions, menu, ..
    } = reply;
    let mut cited: Option<Inventory> = None;
    let mut out = vec![];
    for entry in menu.iter() {
        let whole = entry.required
            || match &entry.layer {
                Layer::Rdy => entry
                    .id
                    .strip_prefix("rdy:")
                    .is_some_and(|n| load.full() || load.names_builtin(n)),
                layer => {
                    let link = match layer {
                        Layer::Cited(alias) => Some(alias.as_str()),
                        _ => handle_link(layer, &entry.id),
                    };
                    doc_of_handle(&entry.id).is_some_and(|doc| load.names(layer, link, &doc))
                        || load.claims(layer, entry.hints.iter().map(String::as_str))
                }
            };
        if !whole {
            continue;
        }
        let at: Vec<usize> = instructions
            .iter()
            .enumerate()
            .filter(|(_, r)| r.ruleset == entry.id)
            .map(|(i, _)| i)
            .collect();
        let Some(&last) = at.last() else {
            continue;
        };
        let owner = match &entry.layer {
            Layer::Rdy => match entry.id.strip_prefix("rdy:").and_then(kungfu::owner) {
                Some(o) => Some(o),
                None => continue,
            },
            Layer::Project | Layer::Person => None,
            _ => {
                let Some(state) = state else {
                    continue;
                };
                if cited.is_none() {
                    cited = Some(crate::foreign_instructions::inventory(state, b)?);
                }
                let complete = cited
                    .as_ref()
                    .and_then(|inv| inv.entry(&entry.id))
                    .is_some_and(|e| {
                        e.valued
                            && e.rows.len() == at.len()
                            && e.rows
                                .iter()
                                .zip(&at)
                                .all(|(r, i)| r.id == instructions[*i].id)
                    });
                if !complete {
                    continue;
                }
                None
            }
        };
        let text = RulesetText {
            handle: entry.id.clone(),
            rows: at
                .iter()
                .map(|i| (instructions[*i].id.clone(), instructions[*i].text.clone()))
                .collect(),
        };
        let value = values.value(caller, &text);
        let row = &mut instructions[last];
        row.text = match owner {
            Some(o) => o.delivered(&row.text, &value),
            None => kungfu::stored_delivered(&row.text, &value),
        };
        out.push(Valued {
            handle: entry.id.clone(),
            layer: entry.layer.clone(),
            value,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ain3_tokens_round_up_over_utf8_bytes() {
        assert_eq!(estimate_tokens(0), 0);
        assert_eq!(estimate_tokens(1), 1);
        assert_eq!(estimate_tokens(4), 1);
        assert_eq!(estimate_tokens(5), 2);
        assert_eq!(estimate_tokens(u64::MAX), u64::MAX / 4 + 1);
        assert_eq!("é".len(), 2);
    }

    #[test]
    fn ain3_layer_order_is_reserved_and_teams_share_a_rank() {
        let mut ls = [
            Layer::Person,
            Layer::Rdy,
            Layer::Project,
            Layer::Cited("c".into()),
            Layer::Team("b".into()),
            Layer::Team("a".into()),
            Layer::Organization,
        ];
        ls.sort();
        assert_eq!(
            ls.iter().map(Layer::to_string).collect::<Vec<_>>(),
            vec![
                "rdy",
                "organization",
                "team:a",
                "team:b",
                "cited:c",
                "project",
                "person"
            ]
        );
        assert_eq!(
            Layer::Team("a".into()).precedence(),
            Layer::Team("b".into()).precedence()
        );
        assert_eq!(Layer::parse("team:"), None);
        assert_eq!(parse_qualifier("team"), None);
        assert_eq!(parse_qualifier("team:a"), None);
        assert_eq!(
            parse_qualifier("team:a:b:c"),
            Some((Layer::Team("a:b".into()), Some("c".into())))
        );
        assert_eq!(
            parse_qualifier("organization:org"),
            Some((Layer::Organization, Some("org".into())))
        );
        assert_eq!(parse_qualifier("organization"), None);
        assert_eq!(
            parse_qualifier("cited:lib"),
            Some((Layer::Cited("lib".into()), None))
        );
        assert_eq!(parse_qualifier("cited:Lib"), None);
    }

    #[test]
    fn ain3_counted_json_is_the_written_json() {
        let r = Reply {
            instructions: vec![InstructionRow {
                id: "ai-AAAAA".into(),
                ruleset: "project:d-AAAAA".into(),
                text: "\"q\"\n\té€\u{1}".into(),
                layer: Layer::Project,
                locked: true,
                reason: vec![Reason {
                    id: "D-AAAAA".into(),
                    statement: "s\\".into(),
                }],
            }],
            menu: vec![],
            warnings: vec![],
            hint: Some("h".into()),
        };
        assert_eq!(json_len(&r), serde_json::to_vec(&r).unwrap().len() as u64);
        let view = ReplyView {
            instructions: &[InstructionRow {
                id: Cow::Borrowed("ai-AAAAA"),
                ruleset: Cow::Borrowed("project:d-AAAAA"),
                text: Cow::Borrowed("\"q\"\n\té€\u{1}"),
                layer: Layer::Project,
                locked: true,
                reason: vec![Reason {
                    id: Cow::Borrowed("D-AAAAA"),
                    statement: Cow::Borrowed("s\\"),
                }],
            }],
            menu: &[],
        };
        let without_hint = Reply { hint: None, ..r };
        assert_eq!(json_len(&view), json_len(&without_hint));
    }
}
