//! Selection (D-48NYM, D-0VCQ5, D-KDFZ3): one profile, read in one snapshot, resolved to its
//! whole docs and folders, their ancestor folders' own records, the selected state and induced
//! graph, the digests, the attachments and the reference check. Nothing here is stored.

use super::hidden::HiddenPlanned;
use super::references::{self, CheckStatus, ReferenceReport};
use super::source::{PublicationSource, ReadPublicationSource};
use crate::as_built::{Resolver, Status};
use crate::error::*;
use crate::materialize::Materialized;
use crate::{ReadState, Scope};
use rdy_graph::{EdgeKind, GoverningCache, GoverningStatuses, Graph};
use rdy_model::{Block, BlockId, FieldValue, Hash, StateSnapshot, tree};
use rdy_schema::as_built::PLANNED_FIELD;
use rdy_schema::publication::{self as schema, Audience, PlannedSetting, SinceSetting};
use rdy_schema::{Issue, Pack, Severity, TypeClass};
use rdy_store::kinds::BlobManifest;
use serde::Serialize;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The fixed bounds of one resolution and its asset load. Each is checked before the row,
/// block, edge or byte that would pass it is kept; a bound never truncates silently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// UTF-8 bytes of the profile id or key a caller gives.
    pub profile_name: usize,
    /// Retained blocks, ancestor folders included.
    pub selection: usize,
    /// Candidate graph edges of the selected blocks, before induction.
    pub graph: usize,
    /// UTF-8 bytes of one selected body or string field value.
    pub text_value: usize,
    /// UTF-8 bytes of every selected body and string field value together.
    pub text: usize,
    /// Reference and link occurrences in the selected blocks.
    pub references: usize,
    /// Attachment rows.
    pub attachments: usize,
    /// Levels of a field value (the top-level value is level 1).
    pub field_depth: usize,
    /// UTF-8 bytes of one reference row's location.
    pub location: usize,
    /// UTF-8 bytes of one reference row's target token.
    pub token: usize,
    /// UTF-8 bytes of one selected doc's or folder's path.
    pub path: usize,
    /// Bytes of one attachment blob.
    pub blob: u64,
    /// Bytes of every distinct attachment blob together.
    pub assets: u64,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            profile_name: 128,
            selection: 100_000,
            graph: 1_000_000,
            text_value: 1_048_576,
            text: 67_108_864,
            references: 1_000_000,
            attachments: 100_000,
            field_depth: 64,
            location: 1024,
            token: 128,
            path: 4096,
            blob: 67_108_864,
            assets: 268_435_456,
        }
    }
}

#[cfg(feature = "test-support")]
thread_local! {
    static LIMITS: Cell<Option<Limits>> = const { Cell::new(None) };
}

thread_local! {
    static BLOB_READS: Cell<u64> = const { Cell::new(0) };
    static SELECTION_RESOLUTIONS: Cell<u64> = const { Cell::new(0) };
}

/// The bounds this thread resolves under: the fixed defaults (a build with the `test-support`
/// feature lets a test replace them for its thread).
pub fn limits() -> Limits {
    #[cfg(feature = "test-support")]
    if let Some(l) = LIMITS.with(Cell::get) {
        return l;
    }
    Limits::default()
}

/// Tests only (the `test-support` feature, which no normal build enables): resolves and loads
/// assets on this thread under `l` until the guard drops.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn override_limits_for_tests(l: Limits) -> LimitsGuard {
    LimitsGuard(LIMITS.with(|c| c.replace(Some(l))))
}

/// Restores the bounds [`override_limits_for_tests`] replaced when dropped.
#[cfg(feature = "test-support")]
#[doc(hidden)]
#[must_use = "the bounds are lowered only while the guard lives"]
pub struct LimitsGuard(Option<Limits>);

#[cfg(feature = "test-support")]
impl Drop for LimitsGuard {
    fn drop(&mut self) {
        LIMITS.with(|c| c.set(self.0));
    }
}

/// Tests only: how many blobs [`load_assets`] has read on this thread, so a test can check that
/// a bound refuses before any byte is read.
#[doc(hidden)]
pub fn blob_reads_for_tests() -> u64 {
    BLOB_READS.with(Cell::get)
}

/// Tests only: how many selections [`resolve_in`] has expanded on this thread, the one place
/// every resolution (`resolve`, `resolve_inspection`, `resolve_revision`, `resolve_source`) goes
/// through. A metadata read ([`profile_at`]) is not one. A test can check that a caller resolves
/// only the selections it needs.
#[doc(hidden)]
pub fn selection_resolutions_for_tests() -> u64 {
    SELECTION_RESOLUTIONS.with(Cell::get)
}

/// `E_LIMIT` for one of the closed (part, limit, unit) rows.
pub(crate) fn limit(part: &str, limit: impl std::fmt::Display, unit: &str) -> RdyError {
    RdyError::new(
        E_LIMIT,
        format!("Publication {part} exceeds the limit of {limit} {unit}."),
        "Reduce the selection or split the source project.",
    )
}

/// The profile metadata output and report code read. `id`, `version` and `key` are `None` only
/// for the implicit profile; a profile block fills all three.
///
/// `planned` is the profile's effective planned setting: its own, else the audience's default
/// (D-WJ0SJ: hide for the public, mark for an org; the implicit profile marks). `since` is the
/// since setting as written: `None` when the profile sets none, which the per-block
/// [`ShownStatus::pill`] already resolves (D-69YCN).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedProfile {
    pub id: Option<BlockId>,
    pub version: Option<Hash>,
    pub key: Option<String>,
    pub title: String,
    pub description: Option<String>,
    pub audience: Audience,
    pub trail: bool,
    pub planned: PlannedSetting,
    pub since: Option<SinceSetting>,
}

/// The as-built status a resolution shows for one kept content block (D-WJ0SJ, D-69YCN): the
/// effective status and its normalized version, worked out in the full source scope, and whether
/// a since pill shows. It holds no derivation and no override, so no excluded decision or block
/// reaches output through it. A shell has none.
///
/// `pill` is true only for a `since` status whose profile shows it: an explicit `show`, or an
/// omitted setting in a doc whose type is `reference`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShownStatus {
    pub status: Status,
    pub since: Option<String>,
    pub pill: bool,
}

/// One retained block: its source version and, for a removed version's stub, the request that
/// removed it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SelectionEntry {
    pub id: BlockId,
    pub version: Hash,
    pub redaction: Option<Hash>,
}

/// One selected doc: its path in the selected tree and the digest of it and its descendants.
/// `redacted` is true when a removal replaced the doc's own name or an ancestor folder's name in
/// that path with the block's id (D-3M81W).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocEntry {
    pub id: BlockId,
    pub path: String,
    pub digest: Hash,
    pub redacted: bool,
}

/// One selected figure's blob: its nearest selected doc, and whether the store can read the
/// blob (`false` for a blob the store lacks or a redaction removed, with no error). A figure with
/// a dark image has two rows (D-TBDA1): the light row, whose `variant` is none, and the dark
/// row, whose `variant` is [`AttachmentVariant::Dark`] and whose `blob` is the dark image's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AttachmentEntry {
    pub block: BlockId,
    pub home_doc: BlockId,
    pub blob: Hash,
    pub available: bool,
    pub variant: Option<AttachmentVariant>,
}

/// Which image of a figure an attachment row names, other than the light one (D-TBDA1). A light
/// row has no variant, so output with no dark image keeps its bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AttachmentVariant {
    /// The image the site shows under the dark theme (`dark_blob`).
    Dark,
}

impl AttachmentVariant {
    /// `dark`.
    pub fn as_str(self) -> &'static str {
        match self {
            AttachmentVariant::Dark => "dark",
        }
    }
}

/// A warning on an output: `W_PUBLICATION_REFERENCE` for an org profile whose selection
/// references blocks outside it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PublicationWarning {
    pub code: &'static str,
    pub message: String,
    pub fix: String,
}

/// One profile resolved in one snapshot. `m` and `graph` hold the selected blocks alone;
/// `entries` (every retained block), `docs` and `attachments` are sorted, and with
/// `selection_hash` they identify the selection. None of it is stored or written beside output.
///
/// `selection_identity` (D-Z8Q4N, D-075QD) hashes each entry's id and version and nothing else,
/// so a removal, which keeps a block's recorded version, keeps it, while `selection_hash` moves.
/// `redactions` lists, sorted and once each, the approved removal requests this resolution
/// applies: those of the selected blocks and of the selected attachments' manifests and chunks.
///
/// `shells` (D-69YCN) lists the planned docs and sections a hiding profile keeps only because a
/// shown block sits under them: in `m` each is a bare projection with its id, type, parent,
/// place, title, name and key, and nothing else; its entry keeps the source version. `as_built`
/// holds the [`ShownStatus`] of every other kept content block. Status comes from the full source
/// scope, before the filter, and is never worked out again from the selected state.
///
/// `removed_outside_docs` lists, in id order, the removed versions of blocks outside a doc that
/// the source state holds and the selection does not keep (a named profile only; the implicit
/// profile keeps every block). None of them is published or counted in the selection; the
/// disclosure comparison reads them, so a block outside a doc that a baseline disclosed and that
/// was removed since shows as a removal, never as a block that left the selection (ruling final
/// item 4: a stub has no links, so it can no longer govern through its own `affects`).
#[derive(Clone, Debug)]
pub struct Resolved {
    pub profile: ResolvedProfile,
    pub m: Materialized,
    pub graph: Graph,
    pub entries: Vec<SelectionEntry>,
    pub docs: Vec<DocEntry>,
    pub attachments: Vec<AttachmentEntry>,
    pub references: ReferenceReport,
    pub selection_hash: Hash,
    pub selection_identity: Hash,
    pub redactions: Vec<Hash>,
    pub removed_outside_docs: Vec<SelectionEntry>,
    pub shells: BTreeSet<BlockId>,
    pub as_built: BTreeMap<BlockId, ShownStatus>,
    /// The planned blocks the profile hid, for the report alone (D-B2AC3). Nothing else reads it.
    pub hidden_planned: HiddenPlanned,
}

impl Resolved {
    /// What an output caller asks first: `E_PUBLICATION_REFERENCE` when the reference check of
    /// a public profile is blocked. An inspection reads `references` instead.
    pub fn require_output(&self) -> Result<(), RdyError> {
        self.references.require_output()
    }
}

/// The facts of one resolved profile that every surface shows the same way (D-91DZW): its stable
/// selector, its metadata, the complete id-sorted selection with its hash and identity, and the
/// status of its reference check. `selector` is the full profile id, or [`IMPLICIT_ORG`], whose
/// id, version and key are None.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProfileFacts {
    pub selector: String,
    pub id: Option<BlockId>,
    pub version: Option<Hash>,
    pub key: Option<String>,
    pub title: String,
    pub audience: Audience,
    pub trail: bool,
    pub selection: Vec<SelectionEntry>,
    pub selection_hash: Hash,
    pub selection_identity: Hash,
    pub references: CheckStatus,
}

/// The [`ProfileFacts`] of `r`, copied from its resolution: no title, selector or hash of its own.
pub fn profile_facts(r: &Resolved) -> ProfileFacts {
    ProfileFacts {
        selector: r
            .profile
            .id
            .as_ref()
            .map_or_else(|| IMPLICIT_ORG.to_string(), BlockId::to_string),
        id: r.profile.id.clone(),
        version: r.profile.version,
        key: r.profile.key.clone(),
        title: r.profile.title.clone(),
        audience: r.profile.audience,
        trail: r.profile.trail,
        selection: r.entries.clone(),
        selection_hash: r.selection_hash,
        selection_identity: r.selection_identity,
        references: r.references.status,
    }
}

/// The most distinct removal requests one resolution, or one comparison, lists.
pub(crate) const REDACTION_REQUESTS: usize = 1_000_000;

/// A sorted set of removal requests, bounded by [`REDACTION_REQUESTS`] before each new request
/// is kept; a request already held costs nothing.
#[derive(Default)]
pub(crate) struct RequestSet(BTreeSet<Hash>);

impl RequestSet {
    pub(crate) fn insert(&mut self, request: Hash) -> Result<(), RdyError> {
        if self.0.contains(&request) {
            return Ok(());
        }
        if self.0.len() >= REDACTION_REQUESTS {
            return Err(limit(
                "redaction request list",
                REDACTION_REQUESTS,
                "requests",
            ));
        }
        self.0.insert(request);
        Ok(())
    }

    pub(crate) fn into_sorted(self) -> Vec<Hash> {
        self.0.into_iter().collect()
    }
}

/// The selection identity of `entries` (D-075QD), which are in id order: the one encoding
/// [`rdy_model::foreign::selection_identity`] (D-C94DV) of each entry's id and version. Nothing
/// else enters: no attachment row, removal mark, availability, title, path, selector or audience.
/// A count or id length past a u32 is the selection limit.
fn selection_identity(entries: &[SelectionEntry], l: &Limits) -> Result<Hash, RdyError> {
    rdy_model::foreign::selection_identity(entries.iter().map(|e| (&e.id, &e.version)))
        .ok_or_else(|| limit("selection", l.selection, "blocks"))
}

/// Whether a removal replaced the name of the doc or folder `id`, or of a folder above it, in
/// `m`: a removed version's stub names itself by its id (D-3M81W). Iterative and bounded by the
/// state's size, so a damaged chain cannot loop.
pub(crate) fn name_replaced(m: &Materialized, id: &BlockId) -> bool {
    let mut cur = m.get(id);
    for _ in 0..=m.len() {
        let Some(b) = cur else { break };
        if b.is_redacted() {
            return true;
        }
        cur = b.parent.as_ref().and_then(|p| m.get(p));
    }
    false
}

/// `profile` (a full profile id or an existing key) resolved in `scope`, which must be canon or
/// a landing (a tag resolves to one). The profile is the version that scope holds: a tag selects
/// what its own profile revision selected. A blocked check is returned, not refused. This is the
/// stable entry durable output resolves through; [`resolve_inspection`] also reads review scopes.
///
/// The exact value [`IMPLICIT_ORG`] names the implicit profile instead (D-48NYM, RULING F5): no
/// profile block, every block of the snapshot, a null id, version and key, the project's title
/// and description, and audience org (FW-PB9a). No key or id holds a colon, so it never names a
/// block; any other `implicit:` value is refused.
pub fn resolve(read: &ReadState, scope: &Scope, profile: &str) -> Result<Resolved, RdyError> {
    match scope {
        Scope::Canon | Scope::At(_) => {}
        Scope::View(_) | Scope::Inflight | Scope::Proposal(_) => {
            return Err(RdyError::new(
                E_BAD_INPUT,
                "A publication profile requires canon, a tag, or a landing.",
                "Use scope canon, tag:<name>, or landing:<hash>.",
            ));
        }
    }
    resolve_scoped(read, scope, profile)
}

/// `E_BAD_INPUT` for a scope an inspection does not read: the in-flight scope, an empty scope
/// text or an empty view name (D-CWC91).
pub(crate) fn bad_inspection_scope() -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        "Publication check scope must be canon, tag:<name>, landing:<hash>, a view, or proposal:P-x@n.",
        "Use canon, tag:<name>, landing:<hash>, view:<name>, or proposal:P-x@n.",
    )
}

/// The scopes an inspection reads: canon, a landing, a view and a proposal version; the
/// in-flight scope merges every open view and selects no one state, so it is refused.
fn check_inspection_scope(scope: &Scope) -> Result<(), RdyError> {
    match scope {
        Scope::Canon | Scope::At(_) | Scope::View(_) | Scope::Proposal(_) => Ok(()),
        Scope::Inflight => Err(bad_inspection_scope()),
    }
}

/// [`resolve`] for an inspection (D-CWC91): the live site and the publication check also read a
/// view or a proposal version, with the same selection, bounds and errors. A blocked check is
/// returned, not refused; output still asks [`Resolved::require_output`]. The caller owns
/// whether a view exists ([`ReadState::resolve_read_scope`]).
pub fn resolve_inspection(
    read: &ReadState,
    scope: &Scope,
    profile: &str,
) -> Result<Resolved, RdyError> {
    check_inspection_scope(scope)?;
    resolve_scoped(read, scope, profile)
}

/// The revision of profile `id` that `scope` holds, resolved for an inspection: None only when
/// `scope`'s state holds no block `id`. A block of another type, a removed profile, invalid
/// fields or a missing selected doc are the errors [`resolve_inspection`] gives.
pub fn resolve_revision(
    read: &ReadState,
    scope: &Scope,
    id: &BlockId,
) -> Result<Option<Resolved>, RdyError> {
    check_inspection_scope(scope)?;
    let l = limits();
    check_name(id.as_str(), &l)?;
    let m = read.materialized(scope)?;
    if m.get(id).is_none() {
        return Ok(None);
    }
    with_read_source(read, |source| resolve_in(source, &m, id.as_str(), &l)).map(Some)
}

/// The metadata of `profile` in `scope`, an inspection scope, by the lookup every resolution
/// makes: the same name bound, key, type, parent, removal and field checks and errors, but no
/// selection is expanded and no blob is read. A valid result does not stand for the selection
/// and reference checks a build still makes.
pub fn profile_at(
    read: &ReadState,
    scope: &Scope,
    profile: &str,
) -> Result<ResolvedProfile, RdyError> {
    check_inspection_scope(scope)?;
    let l = limits();
    check_name(profile, &l)?;
    let m = read.materialized(scope)?;
    with_read_source(read, |source| {
        lookup(source, &m, profile, &l).map(|(p, _)| p)
    })
}

/// `profile` resolved in `scope`'s state through `read`'s store, with no scope rule.
fn resolve_scoped(read: &ReadState, scope: &Scope, profile: &str) -> Result<Resolved, RdyError> {
    check_name(profile, &limits())?;
    let m = read.materialized(scope)?;
    with_read_source(read, |source| resolve_in(source, &m, profile, &limits()))
}

/// `profile` (a full profile id or an existing key, or [`IMPLICIT_ORG`]) resolved in the
/// snapshot `m` through `source`, with no store open: the selection [`resolve`] makes, by the
/// same rules and with the same errors. `m` is checked whole by the snapshot limits a take keeps
/// before any of it is scanned; the caller owns the scope rule, which `m` alone cannot show.
pub fn resolve_source(
    source: &dyn PublicationSource,
    m: &Materialized,
    profile: &str,
) -> Result<Resolved, RdyError> {
    let l = limits();
    check_name(profile, &l)?;
    check_snapshot_limits(m.iter(), |h| source.manifest(h))?;
    resolve_in(source, m, profile, &l)
}

/// `f` over the store source of `read`, with the settings `read` captured when it was published.
fn with_read_source<T>(
    read: &ReadState,
    f: impl FnOnce(&dyn PublicationSource) -> Result<T, RdyError>,
) -> Result<T, RdyError> {
    let (title, description) = (read.project_name(), read.project_description());
    f(&ReadPublicationSource::with_settings(
        read,
        read.pack(),
        &title,
        description.as_deref(),
    ))
}

/// Tests only: [`resolve`] over the state `m`, which may be built in memory (for trees and
/// values a store refuses). The pack and the store reader are `read`'s.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn resolve_in_for_tests(
    read: &ReadState,
    m: &Materialized,
    profile: &str,
) -> Result<Resolved, RdyError> {
    with_read_source(read, |source| resolve_in(source, m, profile, &limits()))
}

fn check_name(profile: &str, l: &Limits) -> Result<(), RdyError> {
    if profile.len() > l.profile_name {
        return Err(limit("profile name", l.profile_name, "bytes"));
    }
    Ok(())
}

/// The request value that names the implicit profile, compared byte for byte (O10, FW-PB9a).
pub const IMPLICIT_ORG: &str = "implicit:org";

/// What a profile request names: the implicit profile with its audience, or a profile block.
enum Request {
    Implicit(Audience),
    Named,
}

/// The closed set of `implicit:` values: [`IMPLICIT_ORG`] alone; `implicit:public` and every
/// other value with the prefix are refused. Any other text names a profile block.
fn request(name: &str) -> Result<Request, RdyError> {
    match name {
        IMPLICIT_ORG => Ok(Request::Implicit(Audience::Org)),
        "implicit:public" => Err(RdyError::new(
            E_BAD_INPUT,
            "the implicit profile is always org (FW-PB9a)",
            "name an explicit publication profile whose audience is public",
        )),
        _ if name.starts_with("implicit:") => Err(RdyError::new(
            E_BAD_INPUT,
            format!("Implicit profile \"{name}\" is not known."),
            "Use implicit:org.",
        )),
        _ => Ok(Request::Named),
    }
}

/// The longest stable selector a take reads, in UTF-8 bytes; a longer one is refused before it
/// is parsed.
const STABLE_SELECTOR_BYTES: usize = 128;

/// The selector a publication take names its profile by (D-91DZW): a full profile block id or
/// [`IMPLICIT_ORG`], never a key, which a later landing may move. The implicit values keep the
/// request parser's refusals; any other text, or one over 128 bytes, is refused with one text the
/// render process shares. Only the text is checked: a well-formed id need name no block.
pub fn check_stable_selector(selector: &str) -> Result<(), RdyError> {
    let unstable = || {
        RdyError::new(
            E_BAD_INPUT,
            "A publication take names its profile by a full profile id or implicit:org.",
            "Pass the site's profile id, or implicit:org.",
        )
    };
    if selector.len() > STABLE_SELECTOR_BYTES {
        return Err(unstable());
    }
    match request(selector)? {
        Request::Implicit(_) => Ok(()),
        Request::Named if BlockId::parse(selector).is_ok() => Ok(()),
        Request::Named => Err(unstable()),
    }
}

fn not_found(name: &str) -> RdyError {
    RdyError::new(
        E_NOT_FOUND,
        format!("Publication profile \"{name}\" was not found."),
        "Use a publication profile id or key from this scope.",
    )
}

pub(crate) fn invalid_tree() -> RdyError {
    RdyError::new(
        E_BAD_INPUT,
        "Publication selection has an invalid document tree.",
        "Run rdy fsck and fix the document tree.",
    )
}

/// The schema's issues as the existing validation error: the first error's text, every issue.
fn issues_error(issues: Vec<Issue>) -> RdyError {
    let first = issues
        .iter()
        .find(|i| i.severity == Severity::Error)
        .or(issues.first());
    let (message, fix) = first
        .map(|i| (i.message.clone(), i.fix.clone()))
        .unwrap_or_default();
    let mut e = RdyError::new(E_VALIDATION, message, fix);
    e.issues = issues;
    e
}

/// Step 1: the profile block `name` names in `m`, read and parsed.
fn find_profile(
    pack: &Pack,
    m: &Materialized,
    name: &str,
) -> Result<(BlockId, schema::ProfileFields), RdyError> {
    let id = match crate::keys::resolve_text(m, name) {
        Ok(id) => id,
        Err(e) if e.code == E_UNKNOWN_BLOCK => return Err(not_found(name)),
        Err(e) => return Err(e),
    };
    let block = m.get(&id).ok_or_else(|| not_found(name))?;
    if block.block_type != schema::PROFILE_TYPE {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("Block {id} is not a publication profile."),
            "Use a publication profile id or key.",
        ));
    }
    if block.is_redacted() {
        return Err(RdyError::new(
            E_BAD_INPUT,
            format!("Publication profile {id} has been redacted."),
            "Choose a profile whose content is available.",
        ));
    }
    let parent = block.parent.as_ref().and_then(|p| m.get(p));
    let fields = schema::parse(pack, block, parent).map_err(issues_error)?;
    Ok((id, fields))
}

/// Adds `id` to `keep`, unless that passes the selection bound.
fn retain(keep: &mut BTreeSet<BlockId>, id: &BlockId, l: &Limits) -> Result<bool, RdyError> {
    if keep.contains(id) {
        return Ok(false);
    }
    if keep.len() >= l.selection {
        return Err(limit("selection", l.selection, "blocks"));
    }
    keep.insert(id.clone());
    Ok(true)
}

/// Steps 2 and 3: each selector's whole subtree, then each selector's ancestor folders, then
/// the decisions with no doc and the blocks they bring ([`governing_outside_docs`]), each
/// without its folder or any other ancestor outside a doc (D-P3YD5), with the tree checked on
/// the way up and then by
/// [`check_tree`], all before any text is scanned. Iterative: a damaged store may nest deep or
/// loop.
fn select(
    m: &Materialized,
    selectors: &[BlockId],
    pack: &Pack,
    l: &Limits,
) -> Result<BTreeSet<BlockId>, RdyError> {
    let mut keep = BTreeSet::new();
    for sel in selectors {
        let b = m.get(sel).ok_or_else(|| {
            RdyError::new(
                E_NOT_FOUND,
                format!("Publication selector {sel} was not found in this scope."),
                "Remove this selector or choose a scope that contains it.",
            )
        })?;
        if !tree::is_tree_type(&b.block_type) {
            return Err(RdyError::new(
                E_BAD_INPUT,
                format!("Publication selector {sel} must name a doc or folder."),
                "Select the containing doc or folder.",
            ));
        }
        let mut stack = vec![sel.clone()];
        while let Some(id) = stack.pop() {
            if !retain(&mut keep, &id, l)? {
                continue;
            }
            stack.extend(m.children(Some(&id)).iter().map(|c| c.id.clone()));
        }
    }
    for sel in selectors {
        let mut chain = BTreeSet::from([sel.clone()]);
        let mut cur = m.get(sel).ok_or_else(invalid_tree)?;
        while let Some(pid) = &cur.parent {
            let p = m.get(pid).ok_or_else(invalid_tree)?;
            if p.block_type != tree::FOLDER || !chain.insert(pid.clone()) {
                return Err(invalid_tree());
            }
            retain(&mut keep, pid, l)?;
            cur = p;
        }
    }
    governing_outside_docs(m, pack, &mut keep, l)?;
    check_tree(&|id| m.get(id), &keep)?;
    Ok(keep)
}

/// D-P3YD5, in three rules over the blocks of `m` with no doc, each kept with the selection
/// bound:
///
/// 1. Each decision not yet kept, in id order, that governs a block of `keep` as it stands on
///    entry, by any route and whatever its status ([`Graph::governed_through`]), is kept with
///    its whole subtree. A removed version (a stub) has no status, so it governs nothing; it is
///    kept when a block of `keep` links to it through [`STUB_LINKS`], as a removed decision in a
///    selected doc is (ruling task-4 item 2). The routes are read in the source state, so a
///    decision kept through an entity the selection holds back is published but shows on no
///    trail (it over-reports in the comparison and the reference check, and discloses nothing
///    more than the decision itself).
/// 2. Each decision with no doc that supersedes or revokes a kept decision, in a selected doc or
///    not, is kept with its whole subtree, transitively, so the selected graph derives the
///    status the source derives and a trail never shows a replaced or withdrawn ruling as
///    current (ruling final item 1, ruling final-round2 items 1 and 2).
/// 3. Each decision, question, finding or source with no doc that a kept decision, in a selected
///    doc or not, links to through [`HOP_LINKS`] is kept on its own, one hop only, as the base
///    kept such a target in the selected doc that held both (ruling final item 2, ruling
///    final-round2 items 1 and 2). Its own links are scanned as usual.
///
/// None of them brings its folder or any other ancestor outside a doc.
fn governing_outside_docs(
    m: &Materialized,
    pack: &Pack,
    keep: &mut BTreeSet<BlockId>,
    l: &Limits,
) -> Result<(), RdyError> {
    let candidates: BTreeSet<&BlockId> = m
        .iter()
        .filter(|b| b.block_type == rdy_model::decision::DECISION && m.doc_of(&b.id).is_none())
        .map(|b| &b.id)
        .collect();
    if !m
        .iter()
        .any(|b| tree::may_sit_outside_a_doc(&b.block_type) && m.doc_of(&b.id).is_none())
    {
        return Ok(());
    }
    let graph = Graph::build_with(m.iter(), Arc::new(pack.tracking()));
    let mut cache = GoverningCache::default();
    let selected = keep.clone();
    let mut governing = vec![];
    for &d in &candidates {
        if selected.contains(d) {
            continue;
        }
        if m.get(d).is_some_and(Block::is_redacted) {
            let linked = graph.incoming(d).iter().any(|e| {
                matches!(&e.kind, EdgeKind::Link(n) if STUB_LINKS.contains(&n.as_str()))
                    && selected.contains(&e.from)
            });
            if linked {
                governing.push(d.clone());
            }
            continue;
        }
        let governed = graph.governed_through(
            d,
            GoverningStatuses::All,
            |e| crate::query::is_entity_in(pack, m, e),
            &mut cache,
        );
        if governed.iter().any(|g| selected.contains(g)) {
            governing.push(d.clone());
        }
    }
    for d in governing {
        retain_subtree(m, keep, d, l)?;
    }
    // 2. the decisions with no doc that supersede or revoke a kept one, transitively
    let kept_decisions = |keep: &BTreeSet<BlockId>| -> Vec<BlockId> {
        keep.iter()
            .filter(|d| {
                m.get(d)
                    .is_some_and(|b| b.block_type == rdy_model::decision::DECISION)
            })
            .cloned()
            .collect()
    };
    let mut todo = kept_decisions(keep);
    while let Some(d) = todo.pop() {
        for e in graph.incoming(&d) {
            let EdgeKind::Link(n) = &e.kind else { continue };
            if (n == rdy_model::decision::SUPERSEDES || n == rdy_model::decision::REVOKES)
                && !keep.contains(&e.from)
                && candidates.contains(&e.from)
            {
                retain_subtree(m, keep, e.from.clone(), l)?;
                todo.push(e.from.clone());
            }
        }
    }
    // 3. one hop from each kept decision, in a selected doc or not
    for d in kept_decisions(keep) {
        for e in graph.outgoing(&d) {
            let EdgeKind::Link(n) = &e.kind else { continue };
            if HOP_LINKS.contains(&n.as_str())
                && m.get(&e.to)
                    .is_some_and(|t| tree::may_sit_outside_a_doc(&t.block_type))
                && m.doc_of(&e.to).is_none()
            {
                retain(keep, &e.to, l)?;
            }
        }
    }
    Ok(())
}

/// Keeps `id` and its whole subtree in `m`, each with the selection bound.
fn retain_subtree(
    m: &Materialized,
    keep: &mut BTreeSet<BlockId>,
    id: BlockId,
    l: &Limits,
) -> Result<(), RdyError> {
    let mut stack = vec![id];
    while let Some(id) = stack.pop() {
        if !retain(keep, &id, l)? {
            continue;
        }
        stack.extend(m.children(Some(&id)).iter().map(|c| c.id.clone()));
    }
    Ok(())
}

/// The links of a kept decision, in a selected doc or not, whose targets outside a doc are kept
/// with it, one hop (ruling final item 2, ruling final-round2 item 2).
const HOP_LINKS: [&str; 4] = [
    rdy_model::decision::ANSWERS,
    rdy_model::decision::DEPENDS_ON,
    rdy_model::decision::SUPERSEDES,
    rdy_model::decision::REVOKES,
];

/// The links through which a selected block keeps the removed version of a decision with no
/// doc (ruling task-4 item 2). `affects` here is a selected block's own `affects` link to the
/// decision; the decision's own `affects` is gone with its content, and the disclosure
/// comparison shows that removal from the baseline's side
/// ([`Resolved::removed_outside_docs`], ruling final item 4).
const STUB_LINKS: [&str; 3] = [
    rdy_model::decision::DECIDED_BY,
    rdy_model::decision::IMPLEMENTS,
    rdy_model::decision::AFFECTS,
];

/// The tree check every retained set passes before any text is scanned, for a named profile and
/// the implicit one alike. Every retained node's chain of parents reaches the top through
/// retained nodes, with no missing parent and no loop, except that a decision, a question, a
/// finding or a source kept without its parent is rooted there when that parent sits outside a
/// doc: a folder, or a block whose chain reaches a folder or the top before any doc (D-P3YD5,
/// ruling task-4 item 1: a decision under a question at the root); then every
/// retained node sits where the tree allows: a doc or folder at the top or in a folder; a
/// decision, a question, a finding or a source anywhere its chain is rooted, at the top and in a
/// folder too (D-P3YD5, [`tree::may_sit_outside_a_doc`]); and any other block in a doc or in
/// another such block. With every chain rooted, the first tree node above other content is its
/// home doc or, for content under a block outside a doc, its folder or the top. Iterative, and
/// each chain is walked once.
///
/// `get` reads a block of the state; a selection reads its source state, a snapshot check its
/// own blocks.
fn check_tree<'m>(
    get: &dyn Fn(&BlockId) -> Option<&'m Block>,
    keep: &BTreeSet<BlockId>,
) -> Result<(), RdyError> {
    let mut rooted: BTreeSet<&BlockId> = BTreeSet::new();
    let mut outside: BTreeMap<&'m BlockId, bool> = BTreeMap::new();
    for id in keep {
        let mut chain: BTreeSet<&BlockId> = BTreeSet::new();
        let mut cur = id;
        while !rooted.contains(cur) {
            if !chain.insert(cur) {
                return Err(invalid_tree());
            }
            let b = get(cur).ok_or_else(invalid_tree)?;
            match &b.parent {
                Some(p) => match keep.get(p) {
                    Some(p) => cur = p,
                    // a block outside a doc kept without its parent (D-P3YD5) is rooted there
                    // when that parent sits outside a doc
                    None if tree::may_sit_outside_a_doc(&b.block_type)
                        && sits_outside_a_doc(get, p, &mut outside)? =>
                    {
                        break;
                    }
                    None => return Err(invalid_tree()),
                },
                None => break,
            }
        }
        rooted.extend(chain);
    }
    for id in keep {
        let b = get(id).ok_or_else(invalid_tree)?;
        let parent = match &b.parent {
            Some(p) => Some(get(p).ok_or_else(invalid_tree)?),
            None => None,
        };
        let placed = if tree::is_tree_type(&b.block_type) {
            parent.is_none_or(|p| p.block_type == tree::FOLDER)
        } else if tree::may_sit_outside_a_doc(&b.block_type) {
            true
        } else {
            parent.is_some_and(|p| p.block_type != tree::FOLDER)
        };
        if !placed {
            return Err(invalid_tree());
        }
    }
    Ok(())
}

/// Whether `id` sits outside a doc: it is a folder, or its chain of parents reaches a folder or
/// the top before any doc. A missing block or a loop is an invalid tree. `memo` holds each block
/// already decided, so each chain is walked once.
fn sits_outside_a_doc<'m>(
    get: &dyn Fn(&BlockId) -> Option<&'m Block>,
    id: &BlockId,
    memo: &mut BTreeMap<&'m BlockId, bool>,
) -> Result<bool, RdyError> {
    let mut chain: Vec<&'m BlockId> = vec![];
    let mut seen: BTreeSet<&'m BlockId> = BTreeSet::new();
    let mut b = get(id).ok_or_else(invalid_tree)?;
    let found = loop {
        if let Some(known) = memo.get(&b.id) {
            break *known;
        }
        if !seen.insert(&b.id) {
            return Err(invalid_tree());
        }
        chain.push(&b.id);
        if b.block_type == tree::FOLDER {
            break true;
        }
        if b.block_type == tree::DOC {
            break false;
        }
        match &b.parent {
            Some(p) => b = get(p).ok_or_else(invalid_tree)?,
            None => break true,
        }
    };
    memo.extend(chain.into_iter().map(|c| (c, found)));
    Ok(found)
}

/// Step 6: one row per selected figure whose `blob` field is a hash, and one more for its
/// `dark_blob` when that is a hash (D-TBDA1), sorted by (home doc, block, variant), light first.
/// A removed figure's stub has no fields, so no row. Both rows count toward the row bound. The
/// rows are bounded and sorted first, then each distinct blob is checked once in that order, so
/// the first damaged manifest reported is the first row's. Availability is the source's, per
/// row: no blob byte is read.
fn attachments(
    source: &dyn PublicationSource,
    sel: &Materialized,
    l: &Limits,
) -> Result<Vec<AttachmentEntry>, RdyError> {
    let mut rows = vec![];
    for b in sel.iter() {
        for (variant, blob) in attachment_blobs(b) {
            check_attachment_row(rows.len(), l)?;
            let home_doc = sel.doc_of(&b.id).ok_or_else(invalid_tree)?.id.clone();
            rows.push(AttachmentEntry {
                block: b.id.clone(),
                home_doc,
                blob,
                available: false,
                variant,
            });
        }
    }
    rows.sort_by(|a, b| {
        (&a.home_doc, &a.block, a.variant).cmp(&(&b.home_doc, &b.block, b.variant))
    });
    let mut seen: BTreeMap<Hash, bool> = BTreeMap::new();
    for row in &mut rows {
        row.available = match seen.get(&row.blob) {
            Some(ok) => *ok,
            None => {
                let ok = source.blob_available(&row.blob)?;
                seen.insert(row.blob, ok);
                ok
            }
        };
    }
    Ok(rows)
}

/// The blobs of `b`'s attachment rows, light first: a figure's `blob` and `dark_blob` fields
/// that are hashes. A removed figure's stub has no fields, so no row.
fn attachment_blobs(b: &Block) -> Vec<(Option<AttachmentVariant>, Hash)> {
    if b.block_type != "figure" || b.is_redacted() {
        return vec![];
    }
    let hash = |field: &str| b.field_str(field).and_then(|t| t.parse::<Hash>().ok());
    hash("blob")
        .map(|h| (None, h))
        .into_iter()
        .chain(hash(rdy_schema::DARK_BLOB_FIELD).map(|h| (Some(AttachmentVariant::Dark), h)))
        .collect()
}

/// The bound on one more attachment row after `rows`.
fn check_attachment_row(rows: usize, l: &Limits) -> Result<(), RdyError> {
    if rows >= l.attachments {
        return Err(limit("attachments", l.attachments, "rows"));
    }
    Ok(())
}

/// The graph bound of `blocks`: each block's edges and its parent edge, counted before
/// induction.
fn check_graph<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
    l: &Limits,
) -> Result<(), RdyError> {
    let mut edges = 0usize;
    for b in blocks {
        edges += rdy_graph::edges_of(b).len() + usize::from(b.parent.is_some());
        if edges > l.graph {
            return Err(limit("graph", l.graph, "edges"));
        }
    }
    Ok(())
}

/// The bound on one selected doc's or folder's path.
fn check_path(path: &str, l: &Limits) -> Result<(), RdyError> {
    if path.len() > l.path {
        return Err(limit("selected path", l.path, "bytes"));
    }
    Ok(())
}

/// The asset bounds of the distinct blobs `hashes`, in their order: each manifest's length, then
/// the running total, before any blob byte is read. `manifest` reads a blob's manifest; None
/// (a manifest that is missing) is skipped, and the caller owns completeness.
fn check_assets<'h>(
    hashes: impl IntoIterator<Item = &'h Hash>,
    manifest: &mut dyn FnMut(&Hash) -> Result<Option<BlobManifest>, RdyError>,
    l: &Limits,
) -> Result<(), RdyError> {
    let mut total = 0u64;
    for h in hashes {
        let Some(manifest) = manifest(h)? else {
            continue;
        };
        if manifest.len > l.blob {
            return Err(limit("blob", l.blob, "bytes"));
        }
        total = total.saturating_add(manifest.len);
        if total > l.assets {
            return Err(limit("assets", l.assets, "bytes"));
        }
    }
    Ok(())
}

fn put(out: &mut Vec<u8>, part: &str) {
    out.extend_from_slice(part.as_bytes());
    out.push(0);
}

fn put_entry(out: &mut Vec<u8>, e: &SelectionEntry) {
    put(out, e.id.as_str());
    put(out, &e.version.to_string());
    put(
        out,
        &e.redaction
            .map_or_else(|| "-".to_string(), |h| h.to_string()),
    );
}

/// A light row writes what it always wrote; a dark row adds its variant, so a selection with no
/// dark image keeps its hash.
fn put_attachment(out: &mut Vec<u8>, a: &AttachmentEntry) {
    put(out, a.block.as_str());
    put(out, &a.blob.to_string());
    put(out, if a.available { "1" } else { "0" });
    if let Some(v) = a.variant {
        put(out, v.as_str());
    }
}

/// The ids of `id` and every block below it in `sel`, in id order.
fn subtree(sel: &Materialized, id: &BlockId) -> BTreeSet<BlockId> {
    let mut out = BTreeSet::new();
    let mut stack = vec![id.clone()];
    while let Some(cur) = stack.pop() {
        if out.insert(cur.clone()) {
            stack.extend(sel.children(Some(&cur)).iter().map(|c| c.id.clone()));
        }
    }
    out
}

/// Step 1: the profile `name` names in `m`, as metadata, with the selectors of a profile block
/// (None for the implicit profile, which selects every block). Reads no blob and selects nothing.
fn lookup(
    source: &dyn PublicationSource,
    m: &Materialized,
    name: &str,
    l: &Limits,
) -> Result<(ResolvedProfile, Option<Vec<BlockId>>), RdyError> {
    check_name(name, l)?;
    match request(name)? {
        Request::Implicit(audience) => Ok((
            ResolvedProfile {
                id: None,
                version: None,
                key: None,
                title: source.title().to_string(),
                description: source.description().map(str::to_string),
                audience,
                trail: audience == Audience::Org,
                planned: audience.default_planned(),
                since: None,
            },
            None,
        )),
        Request::Named => {
            // the profile, in this snapshot only
            let (pid, fields) = find_profile(source.pack(), m, name)?;
            Ok((
                ResolvedProfile {
                    version: m.version_of(&pid),
                    id: Some(pid),
                    key: Some(fields.key),
                    title: fields.title,
                    description: fields.description,
                    audience: fields.audience,
                    trail: fields.trail,
                    planned: fields.planned,
                    since: fields.since,
                },
                Some(fields.select),
            ))
        }
    }
}

/// The section type: like a doc, a planned section that still holds a shown block stays as a
/// shell (D-69YCN). The as-built resolver reads the same two container types.
const SECTION: &str = "section";

/// The doc type in which an omitted `since` setting shows the pill (D-69YCN).
const REFERENCE_DOC: &str = "reference";

/// The fields a shell keeps: its title, and the name and key its route and references read.
const SHELL_FIELDS: [&str; 3] = ["key", "name", "title"];

fn is_container(b: &Block) -> bool {
    b.block_type == tree::DOC || b.block_type == SECTION
}

/// The selection after the profile's `planned` setting (D-WJ0SJ, D-69YCN): the blocks it hides,
/// the containers it keeps as shells, and the status of every other kept content block.
struct Filtered {
    hidden: BTreeSet<BlockId>,
    shells: BTreeSet<BlockId>,
    shown: BTreeMap<BlockId, ShownStatus>,
}

/// Step 4: the as-built filter over `keep`, the ordinary selection with its outside-doc closure.
/// Each status is worked out in `m`, the full source state, so a decision outside the selection
/// still sets it. A hiding profile hides each planned content block, and with a block that is no
/// doc or section, everything under it; a planned doc (its own `planned: true`) or section that
/// still holds a shown block is a shell, and one that holds none is hidden. Supporting blocks are
/// never filtered by status. A marking profile hides nothing. Iterative, and each parent chain is
/// walked once.
fn filter(
    pack: &Pack,
    m: &Materialized,
    keep: &BTreeSet<BlockId>,
    profile: &ResolvedProfile,
) -> Filtered {
    let r = Resolver::new(pack, m);
    let mut statuses = BTreeMap::new();
    let mut planned = BTreeSet::new();
    for id in keep {
        let Some(b) = m.get(id) else { continue };
        match r.status(id) {
            Some(s) => {
                if s.status == Status::Planned {
                    planned.insert(id.clone());
                }
                statuses.insert(id.clone(), s);
            }
            None if b.block_type == tree::DOC
                && !b.is_redacted()
                && b.fields.get(PLANNED_FIELD) == Some(&FieldValue::Bool(true)) =>
            {
                planned.insert(id.clone());
            }
            None => {}
        }
    }
    let mut hidden = BTreeSet::new();
    let mut shells = BTreeSet::new();
    if profile.planned == PlannedSetting::Hide {
        // a hidden block that is no container takes everything under it
        for id in &planned {
            if m.get(id).is_some_and(|b| !is_container(b)) {
                let mut stack = vec![id.clone()];
                while let Some(cur) = stack.pop() {
                    if keep.contains(&cur) && hidden.insert(cur.clone()) {
                        stack.extend(m.children(Some(&cur)).iter().map(|c| c.id.clone()));
                    }
                }
            }
        }
        // the kept ancestors of every shown content block, and of every section whose own text
        // shows, hold content (D-JXBMC); a supporting block is no content, a removal notice is
        let mut content: BTreeSet<&BlockId> = BTreeSet::new();
        for id in keep {
            if hidden.contains(id) {
                continue;
            }
            let Some(b) = m.get(id) else { continue };
            let seed = if b.is_redacted() {
                pack.class_of(&b.block_type) != TypeClass::Supporting
            } else if b.block_type == SECTION {
                !planned.contains(id) && !b.body.trim().is_empty()
            } else {
                !tree::is_tree_type(&b.block_type)
                    && !planned.contains(id)
                    && pack.class_of(&b.block_type) != TypeClass::Supporting
            };
            if !seed {
                continue;
            }
            // a section's own text makes it hold content; any other seed holds only above it
            let mut cur = if b.block_type == SECTION && !b.is_redacted() {
                keep.get(id)
            } else {
                b.parent.as_ref().and_then(|p| keep.get(p))
            };
            while let Some(p) = cur {
                if !content.insert(p) {
                    break;
                }
                cur = m
                    .get(p)
                    .and_then(|b| b.parent.as_ref())
                    .and_then(|p| keep.get(p));
            }
        }
        // an unplanned section with children before the filter and no content after it is
        // hidden with everything under it; one that never had a child keeps its treatment
        let mut emptied: Vec<BlockId> = vec![];
        for id in keep {
            let Some(b) = m.get(id) else { continue };
            if b.block_type != SECTION || b.is_redacted() || hidden.contains(id) {
                continue;
            }
            // a planned section keeps its shell rule below
            if planned.contains(id) || content.contains(id) {
                continue;
            }
            if m.children(Some(id)).iter().any(|c| keep.contains(&c.id)) {
                emptied.push(id.clone());
            }
        }
        for id in emptied {
            let mut stack = vec![id];
            while let Some(cur) = stack.pop() {
                if keep.contains(&cur) && hidden.insert(cur.clone()) {
                    stack.extend(m.children(Some(&cur)).iter().map(|c| c.id.clone()));
                }
            }
        }
        // the kept ancestors of every other shown block hold a shown block: a planned doc or
        // section that holds one is a shell, and one that holds none is hidden
        // a planned section counts only content (D-JXBMC, O13): a supporting block alone is none
        let mut holds: BTreeSet<&BlockId> = BTreeSet::new();
        let mut holds_content: BTreeSet<&BlockId> = BTreeSet::new();
        for id in keep {
            if planned.contains(id) || hidden.contains(id) {
                continue;
            }
            let Some(b) = m.get(id) else { continue };
            let is_content = if b.block_type == SECTION && !b.is_redacted() {
                content.contains(id)
            } else {
                pack.class_of(&b.block_type) != TypeClass::Supporting
            };
            let mut cur = b.parent.as_ref();
            while let Some(p) = cur {
                let Some(p) = keep.get(p) else { break };
                let new_all = holds.insert(p);
                let new_content = is_content && holds_content.insert(p);
                if !new_all && !new_content {
                    break;
                }
                cur = m.get(p).and_then(|b| b.parent.as_ref());
            }
        }
        for id in &planned {
            if hidden.contains(id) {
                continue;
            }
            let is_section = m.get(id).is_some_and(|b| b.block_type == SECTION);
            let held = if is_section {
                holds_content.contains(id)
            } else {
                holds.contains(id)
            };
            if held {
                shells.insert(id.clone());
            } else {
                // hidden with what it held: a supporting block under it goes too
                let mut stack = vec![id.clone()];
                while let Some(cur) = stack.pop() {
                    if keep.contains(&cur) && hidden.insert(cur.clone()) {
                        stack.extend(m.children(Some(&cur)).iter().map(|c| c.id.clone()));
                    }
                }
            }
        }
    }
    let shown = statuses
        .into_iter()
        .filter(|(id, _)| !hidden.contains(id) && !shells.contains(id))
        .map(|(id, s)| {
            let pill = s.status == Status::Since
                && match profile.since {
                    Some(SinceSetting::Show) => true,
                    Some(SinceSetting::Off) => false,
                    None => m
                        .doc_of(&id)
                        .and_then(|d| d.field_str("doc_type"))
                        .is_some_and(|t| t == REFERENCE_DOC),
                };
            let shown = ShownStatus {
                status: s.status,
                since: s.since,
                pill,
            };
            (id, shown)
        })
        .collect();
    Filtered {
        hidden,
        shells,
        shown,
    }
}

/// The shell of the planned container `b` (D-69YCN): its id, type, parent and place, and only its
/// title, name and key. A presentation projection in the selected state; its entry keeps the
/// source version. A removed version's stub already holds no content and stays as it is, so it
/// keeps its removal.
fn shell_of(b: &Block) -> Block {
    if b.is_redacted() {
        return b.clone();
    }
    Block {
        id: b.id.clone(),
        block_type: b.block_type.clone(),
        parent: b.parent.clone(),
        order: b.order.clone(),
        fields: b
            .fields
            .iter()
            .filter(|(k, _)| SHELL_FIELDS.contains(&k.as_str()))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        body: String::new(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

/// What the filter shows of `id` beyond its entry, for a digest: a shell mark, or a status other
/// than unversioned. Nothing for a block with neither, so a selection with no shell and no
/// status hashes as before.
fn put_view(
    out: &mut Vec<u8>,
    id: &BlockId,
    shells: &BTreeSet<BlockId>,
    shown: &BTreeMap<BlockId, ShownStatus>,
) {
    if shells.contains(id) {
        put(out, "shell");
        put(out, id.as_str());
    } else if let Some(s) = shown.get(id)
        && s.status != Status::Unversioned
    {
        put(out, "as-built");
        put(out, id.as_str());
        put(
            out,
            &crate::as_built::Derived {
                status: s.status,
                since: s.since.clone(),
            }
            .label(),
        );
    }
}

fn resolve_in(
    source: &dyn PublicationSource,
    m: &Materialized,
    name: &str,
    l: &Limits,
) -> Result<Resolved, RdyError> {
    SELECTION_RESOLUTIONS.with(|c| c.set(c.get() + 1));
    let pack = source.pack();
    // 1. the profile, in this snapshot only
    let (profile, selectors) = lookup(source, m, name, l)?;
    let keep = match selectors {
        // the implicit profile reads no profile block and selects every block of the snapshot,
        // profile blocks included (O12); every ancestor is already selected, so the selector
        // and ancestor steps do not apply. The selection bound (O14) and the named profile's
        // tree check still do, before any text is scanned.
        None => {
            let mut keep = BTreeSet::new();
            for b in m.iter() {
                retain(&mut keep, &b.id, l)?;
            }
            check_tree(&|id| m.get(id), &keep)?;
            keep
        }
        // 2, 3. whole docs and folders, then their ancestor folders' own records
        Some(mut selectors) => {
            selectors.sort();
            selectors.dedup();
            select(m, &selectors, pack, l)?
        }
    };

    // 4. the as-built filter: status from the full source, then hide or mark, once
    let Filtered {
        hidden,
        shells,
        shown,
    } = filter(pack, m, &keep, &profile);
    let hidden_planned = HiddenPlanned::capture(m, &hidden, l)?;
    let keep: BTreeSet<BlockId> = keep.difference(&hidden).cloned().collect();

    // the removed versions outside a doc that the selection leaves out, for the comparison
    let removed_outside_docs: Vec<SelectionEntry> = m
        .iter()
        .filter(|b| {
            b.is_redacted()
                && !keep.contains(&b.id)
                && !tree::is_tree_type(&b.block_type)
                && m.doc_of(&b.id).is_none()
        })
        .map(|b| SelectionEntry {
            id: b.id.clone(),
            version: m.version_of(&b.id).unwrap_or_else(|| b.version_hash()),
            redaction: b.redaction(),
        })
        .collect();

    // 5. the selected state: cloned records, their source versions
    let versions = keep
        .iter()
        .filter_map(|id| Some((id.clone(), m.version_of(id)?)))
        .collect();
    let blocks = keep
        .iter()
        .filter_map(|id| {
            let b = m.get(id)?;
            let kept = if shells.contains(id) {
                shell_of(b)
            } else {
                b.clone()
            };
            Some((id.clone(), kept))
        })
        .collect();
    let sel = Materialized::build(StateSnapshot { blocks: versions }, blocks);
    let chosen = profile.id.as_ref().and_then(|id| m.get(id));
    let references = references::scan(sel.iter(), chosen, m, &keep, profile.audience, l)?;
    check_graph(sel.iter(), l)?;
    let graph = Graph::build_with(sel.iter(), Arc::new(pack.tracking())).induced(&keep);

    // 6. attachments, then the removal requests of the selected blocks and of the selected
    // attachments' manifests and chunks, each bounded before it is kept; no payload is read
    let attachments = attachments(source, &sel, l)?;
    let mut requests = RequestSet::default();
    for b in sel.iter() {
        if let Some(request) = b.redaction() {
            requests.insert(request)?;
        }
    }
    let blobs: BTreeSet<Hash> = attachments.iter().map(|a| a.blob).collect();
    for blob in &blobs {
        source.visit_blob_redactions(blob, &mut |request| requests.insert(request))?;
    }

    // 7. entries, paths and digests; an entry is the source block's, a shell's too
    let entries: Vec<SelectionEntry> = sel
        .iter()
        .map(|b| SelectionEntry {
            id: b.id.clone(),
            version: m
                .version_of(&b.id)
                .unwrap_or_else(|| m.get(&b.id).unwrap_or(b).version_hash()),
            redaction: b.redaction(),
        })
        .collect();
    let mut paths = BTreeMap::new();
    for b in sel.iter().filter(|b| tree::is_tree_type(&b.block_type)) {
        let path = sel.path_of(&b.id).ok_or_else(invalid_tree)?;
        check_path(&path, l)?;
        paths.insert(b.id.clone(), path);
    }
    let by_id: BTreeMap<&BlockId, &SelectionEntry> = entries.iter().map(|e| (&e.id, e)).collect();
    let mut docs = vec![];
    for b in sel.iter().filter(|b| b.block_type == tree::DOC) {
        let path = paths.remove(&b.id).ok_or_else(invalid_tree)?;
        let mut bytes = b"rdy-publication-doc-1\0".to_vec();
        put(&mut bytes, &path);
        let below = subtree(&sel, &b.id);
        for id in &below {
            put_entry(&mut bytes, by_id[id]);
        }
        for a in attachments.iter().filter(|a| a.home_doc == b.id) {
            put_attachment(&mut bytes, a);
        }
        for id in &below {
            put_view(&mut bytes, id, &shells, &shown);
        }
        docs.push(DocEntry {
            id: b.id.clone(),
            path,
            digest: Hash::of(&bytes),
            redacted: name_replaced(&sel, &b.id),
        });
    }
    let mut bytes = b"rdy-publication-selection-1\0".to_vec();
    put(
        &mut bytes,
        &profile
            .id
            .as_ref()
            .map_or_else(|| "-".to_string(), BlockId::to_string),
    );
    put(
        &mut bytes,
        &profile
            .version
            .map_or_else(|| "-".to_string(), |h| h.to_string()),
    );
    for e in &entries {
        put_entry(&mut bytes, e);
    }
    for a in &attachments {
        put_attachment(&mut bytes, a);
    }
    for e in &entries {
        put_view(&mut bytes, &e.id, &shells, &shown);
    }
    let selection_identity = selection_identity(&entries, l)?;
    Ok(Resolved {
        profile,
        m: sel,
        graph,
        entries,
        docs,
        attachments,
        references,
        selection_hash: Hash::of(&bytes),
        selection_identity,
        redactions: requests.into_sorted(),
        removed_outside_docs,
        shells,
        as_built: shown,
        hidden_planned,
    })
}

/// The bytes of every distinct available attachment blob of `resolved`, by hash, read through
/// the store's own blob reader: [`load_source_assets`] over `read`'s store.
pub fn load_assets(
    read: &ReadState,
    resolved: &Resolved,
) -> Result<BTreeMap<Hash, Vec<u8>>, RdyError> {
    with_read_source(read, |source| load_source_assets(source, resolved))
}

/// The bytes of every distinct available attachment blob of `resolved`, by hash, read through
/// `source`: the gated loader every durable output uses. A public profile whose reference check
/// is blocked is refused first ([`Resolved::require_output`]), before any manifest or byte is
/// read; then [`load_inspection_assets`].
pub fn load_source_assets(
    source: &dyn PublicationSource,
    resolved: &Resolved,
) -> Result<BTreeMap<Hash, Vec<u8>>, RdyError> {
    resolved.require_output()?;
    load_inspection_assets(source, resolved)
}

/// The bytes of every distinct available attachment blob of `resolved`, by hash, read through
/// `source`, with no output gate: the live inspection reads a blocked public selection's figures
/// and shows its warning (D-CWC91). Every manifest length is checked against the per-blob and
/// total bounds before any blob byte is read, and each blob's bytes against the same bounds
/// once read; an unavailable blob (one the store lacks or a removal masks) is skipped. A figure
/// with an unavailable row is read as a whole or not at all (D-TBDA1 rule 6): neither of its
/// images is read for it, so the other image never stands in.
pub fn load_inspection_assets(
    source: &dyn PublicationSource,
    resolved: &Resolved,
) -> Result<BTreeMap<Hash, Vec<u8>>, RdyError> {
    let l = limits();
    let partial: BTreeSet<&BlockId> = resolved
        .attachments
        .iter()
        .filter(|a| !a.available)
        .map(|a| &a.block)
        .collect();
    let hashes: BTreeSet<Hash> = resolved
        .attachments
        .iter()
        .filter(|a| a.available && !partial.contains(&a.block))
        .map(|a| a.blob)
        .collect();
    check_assets(&hashes, &mut |h| source.manifest(h), &l)?;
    let mut out = BTreeMap::new();
    let mut total = 0u64;
    for h in hashes {
        BLOB_READS.with(|c| c.set(c.get().wrapping_add(1)));
        let bytes = source.blob(&h)?;
        // a source's bytes keep the bounds its manifest was checked against
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if len > l.blob {
            return Err(limit("blob", l.blob, "bytes"));
        }
        total = total.saturating_add(len);
        if total > l.assets {
            return Err(limit("assets", l.assets, "bytes"));
        }
        out.insert(h, bytes);
    }
    Ok(out)
}

/// The resource limits of one complete snapshot, `blocks`, by the rules a publication of the
/// whole snapshot keeps, in the same order and with the same errors: the selection bound, the
/// document tree, the text and reference bounds, the graph, the attachment rows, the doc and
/// folder paths, then each distinct attachment blob's length and their total. `manifest` reads a
/// blob's manifest; None means the manifest is missing, and the caller owns completeness.
///
/// The references are checked as the implicit profile checks them, with the snapshot as both
/// source and selection: every occurrence counts, and only one whose target lies outside the
/// snapshot is a row, with its location and token bounded. So a snapshot Publications
/// publishes whole passes, and one it refuses is refused with its error. It reads no store,
/// pack or project path.
#[allow(
    dead_code,
    reason = "the holder take calls it for every landing snapshot it takes"
)]
pub(crate) fn check_snapshot_limits<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
    mut manifest: impl FnMut(&Hash) -> Result<Option<BlobManifest>, RdyError>,
) -> Result<(), RdyError> {
    let l = limits();
    let mut keep = BTreeSet::new();
    let mut by_id: BTreeMap<&BlockId, &Block> = BTreeMap::new();
    for b in blocks {
        // two records of one block in one snapshot are no tree
        if !retain(&mut keep, &b.id, &l)? {
            return Err(invalid_tree());
        }
        by_id.insert(&b.id, b);
    }
    check_tree(&|id| by_id.get(id).copied(), &keep)?;
    // the reference check of the implicit profile: the snapshot is the source and the selection
    references::scan(
        by_id.values().copied(),
        None,
        &by_id,
        &keep,
        Audience::Org,
        &l,
    )?;
    check_graph(by_id.values().copied(), &l)?;
    let mut rows = 0usize;
    let mut blobs = BTreeSet::new();
    for b in by_id.values() {
        for (_, blob) in attachment_blobs(b) {
            check_attachment_row(rows, &l)?;
            rows += 1;
            blobs.insert(blob);
        }
    }
    check_paths(&by_id, &l)?;
    check_assets(&blobs, &mut manifest, &l)
}

/// The path bound of every doc and folder of `by_id`, a snapshot whose tree is checked: paths
/// name docs and folders only, and with the tree checked a doc's or folder's ancestors are
/// folders, so the docs and folders alone give every path.
fn check_paths(by_id: &BTreeMap<&BlockId, &Block>, l: &Limits) -> Result<(), RdyError> {
    let tree_blocks: BTreeMap<BlockId, Block> = by_id
        .values()
        .filter(|b| tree::is_tree_type(&b.block_type))
        .map(|b| (b.id.clone(), (*b).clone()))
        .collect();
    let sel = Materialized::build(StateSnapshot::default(), tree_blocks);
    for b in sel.iter() {
        check_path(&sel.path_of(&b.id).ok_or_else(invalid_tree)?, l)?;
    }
    Ok(())
}

/// The blocks of one snapshot by id, and their ids: two records of one block are no tree.
fn snapshot_ids<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
) -> Result<(BTreeMap<&'a BlockId, &'a Block>, BTreeSet<BlockId>), RdyError> {
    let mut by_id: BTreeMap<&BlockId, &Block> = BTreeMap::new();
    for b in blocks {
        if by_id.insert(&b.id, b).is_some() {
            return Err(invalid_tree());
        }
    }
    let keep = by_id.keys().map(|id| (*id).clone()).collect();
    Ok((by_id, keep))
}

/// The relational steps of [`check_snapshot_limits`] that read the snapshot's structure: the
/// document tree, then the doc and folder paths, with their errors. They read each block's id,
/// type and parent, and the docs and folders whole, so a snapshot that holds the same ids with
/// the same types, parents and doc and folder versions as one that kept them keeps them too.
pub(crate) fn check_snapshot_shape<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
) -> Result<(), RdyError> {
    let l = limits();
    let (by_id, keep) = snapshot_ids(blocks)?;
    check_tree(&|id| by_id.get(id).copied(), &keep)?;
    check_paths(&by_id, &l)
}

/// The reference rows of [`check_snapshot_limits`]: the occurrences of `scanned`, blocks of the
/// snapshot `blocks`, whose targets the snapshot lacks, each within the row's location and
/// token bounds. A block with no occurrence over those bounds has no row to refuse, so a caller
/// passes the blocks that have one (see [`BlockCharge`]); the text and occurrence counts of a
/// part of a snapshot within the limits are within them too.
pub(crate) fn check_snapshot_rows<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
    scanned: impl IntoIterator<Item = &'a Block>,
) -> Result<(), RdyError> {
    let l = limits();
    let (by_id, keep) = snapshot_ids(blocks)?;
    references::scan(scanned, None, &by_id, &keep, Audience::Org, &l).map(|_| ())
}

/// The structure of one block that [`check_snapshot_shape`] reads: a doc's or folder's whole
/// version, another block's type and parent.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Shape {
    Tree(Hash),
    Placed(Option<BlockId>, String),
}

/// What one block version adds to a snapshot's counted limits, read once (by
/// [`BlockCharge::of`]) and kept while a snapshot holds the version: one block, its text and
/// occurrences, its graph edges, its attachment rows' blobs, whether it has a reference
/// occurrence over a row bound, and its [`Shape`].
pub(crate) struct BlockCharge {
    id: BlockId,
    shape: Shape,
    text: usize,
    occurrences: usize,
    edges: usize,
    blobs: Vec<Hash>,
    long_rows: bool,
}

impl BlockCharge {
    /// The charge of block `b`, version `version`. Refused when `b` is over a bound of one
    /// value (text value, field depth): every snapshot that holds it is.
    pub(crate) fn of(b: &Block, version: Hash) -> Result<BlockCharge, RdyError> {
        let l = limits();
        let load = references::block_load(b, &l)?;
        let shape = if tree::is_tree_type(&b.block_type) {
            Shape::Tree(version)
        } else {
            Shape::Placed(b.parent.clone(), b.block_type.clone())
        };
        Ok(BlockCharge {
            id: b.id.clone(),
            shape,
            text: load.text,
            occurrences: load.occurrences,
            edges: rdy_graph::edges_of(b).len() + usize::from(b.parent.is_some()),
            blobs: attachment_blobs(b).into_iter().map(|(_, h)| h).collect(),
            long_rows: load.long_rows,
        })
    }

    /// Whether this block has a reference occurrence over a row bound.
    pub(crate) fn long_rows(&self) -> bool {
        self.long_rows
    }

    // the relational steps of a snapshot moved by a few blocks: what a delta check reads of the
    // structure the blocks' shapes describe

    /// [`check_tree`] of the blocks `ids` of a snapshot that keeps every block it holds (`get`
    /// reads them): each one's chain of parents reaches the top through blocks the snapshot holds,
    /// with no loop, and each one is placed as its type allows. A snapshot whose other blocks kept
    /// the tree, and whose changed blocks and the blocks they parent are among `ids`, keeps the tree
    /// exactly when these do: a block's placement reads its type, its parent's presence and its
    /// parent's type, and a new loop goes through a block whose parent changed. Each block of a
    /// chain read is counted in `nodes`.
    pub(crate) fn check_tree_at<'m, 'i>(
        get: &dyn Fn(&BlockId) -> Option<&'m Block>,
        ids: impl IntoIterator<Item = &'i BlockId>,
        nodes: &mut u64,
    ) -> Result<(), RdyError> {
        for id in ids {
            let Some(b) = get(id) else {
                continue;
            };
            let mut chain: HashSet<&BlockId> = HashSet::new();
            let mut cur = b;
            loop {
                *nodes += 1;
                if !chain.insert(&cur.id) {
                    return Err(invalid_tree());
                }
                match &cur.parent {
                    // a parent the snapshot does not hold roots nothing (see `check_tree`)
                    Some(p) => cur = get(p).ok_or_else(invalid_tree)?,
                    None => break,
                }
            }
            let parent = match &b.parent {
                Some(p) => Some(get(p).ok_or_else(invalid_tree)?),
                None => None,
            };
            let placed = if tree::is_tree_type(&b.block_type) {
                parent.is_none_or(|p| p.block_type == tree::FOLDER)
            } else if tree::may_sit_outside_a_doc(&b.block_type) {
                true
            } else {
                parent.is_some_and(|p| p.block_type != tree::FOLDER)
            };
            if !placed {
                return Err(invalid_tree());
            }
        }
        Ok(())
    }

    /// The path bound of the docs and folders `ids`, read from `context`: their docs and folders,
    /// each one's chain to the top, and every doc and folder under a parent of the chain whose
    /// names are derived against each other (a parent with a doc or folder with no stored name).
    /// A path reads only these, so it is the path [`check_paths`] gives over the whole snapshot.
    /// Each block of `context` is counted in `nodes`.
    pub(crate) fn check_paths_at(
        context: BTreeMap<BlockId, Block>,
        ids: &BTreeSet<BlockId>,
        nodes: &mut u64,
    ) -> Result<(), RdyError> {
        let l = limits();
        *nodes += context.len() as u64;
        let sel = Materialized::build(StateSnapshot::default(), context);
        for id in ids {
            check_path(&sel.path_of(id).ok_or_else(invalid_tree)?, &l)?;
        }
        Ok(())
    }

    /// Whether `b`, a doc or a folder, has no stored name: its name is derived against its
    /// siblings' (as `Materialized` derives it).
    pub(crate) fn nameless(b: &Block) -> bool {
        tree::is_tree_type(&b.block_type) && !b.is_redacted() && b.field_str("name").is_none()
    }

    /// Whether the blocks `added` give a snapshot the structure the blocks `removed` gave it:
    /// the same ids, each with the same [`Shape`]. Then [`check_snapshot_shape`] gives the same
    /// result for both.
    pub(crate) fn same_shape(removed: &[&BlockCharge], added: &[&BlockCharge]) -> bool {
        let shapes = |cs: &[&BlockCharge]| -> BTreeMap<BlockId, Shape> {
            cs.iter().map(|c| (c.id.clone(), c.shape.clone())).collect()
        };
        removed.len() == added.len() && shapes(removed) == shapes(added)
    }
}

/// The counted limits of one snapshot, moved block by block: the blocks, text, occurrences,
/// graph edges and attachment rows of [`check_snapshot_limits`], summed over its blocks'
/// [`BlockCharge`]s, and its distinct attachment blobs, each counted by reference with its
/// manifest's length. A snapshot is within these limits ([`SnapshotTally::within`]) exactly
/// when [`check_snapshot_limits`] passes its selection, text, reference count, graph,
/// attachment row and asset bounds: each of them is a bound on a sum that only grows as it is
/// checked, so the order of the blocks does not change whether it holds.
#[derive(Default)]
pub(crate) struct SnapshotTally {
    blocks: usize,
    text: usize,
    occurrences: usize,
    edges: usize,
    rows: usize,
    /// The blocks with a reference occurrence over a row bound.
    long_rows: usize,
    /// Each distinct blob: the rows that name it and its manifest's length (None: missing).
    blobs: HashMap<Hash, (usize, Option<u64>)>,
    /// The lengths of the distinct blobs' manifests together.
    assets: u128,
    /// The distinct blobs whose manifests are over the one-blob bound.
    over_blob: usize,
}

impl SnapshotTally {
    /// Counts `c`, one more block of the snapshot; a blob the snapshot did not name yet has its
    /// manifest read through `manifest`.
    pub(crate) fn add(
        &mut self,
        c: &BlockCharge,
        manifest: &mut dyn FnMut(&Hash) -> Result<Option<BlobManifest>, RdyError>,
    ) -> Result<(), RdyError> {
        let l = limits();
        self.blocks += 1;
        self.text += c.text;
        self.occurrences += c.occurrences;
        self.edges += c.edges;
        self.rows += c.blobs.len();
        self.long_rows += usize::from(c.long_rows);
        for h in &c.blobs {
            if let Some((refs, _)) = self.blobs.get_mut(h) {
                *refs += 1;
                continue;
            }
            let len = manifest(h)?.map(|m| m.len);
            if let Some(len) = len {
                self.assets += u128::from(len);
                self.over_blob += usize::from(len > l.blob);
            }
            self.blobs.insert(*h, (1, len));
        }
        Ok(())
    }

    /// Uncounts `c`, a block [`SnapshotTally::add`] counted.
    pub(crate) fn remove(&mut self, c: &BlockCharge) {
        let l = limits();
        self.blocks -= 1;
        self.text -= c.text;
        self.occurrences -= c.occurrences;
        self.edges -= c.edges;
        self.rows -= c.blobs.len();
        self.long_rows -= usize::from(c.long_rows);
        for h in &c.blobs {
            let Some((refs, len)) = self.blobs.get_mut(h) else {
                continue;
            };
            *refs -= 1;
            if *refs > 0 {
                continue;
            }
            if let Some(len) = *len {
                self.assets -= u128::from(len);
                self.over_blob -= usize::from(len > l.blob);
            }
            self.blobs.remove(h);
        }
    }

    /// Whether the snapshot is within its counted limits.
    pub(crate) fn within(&self) -> bool {
        let l = limits();
        // the asset total saturates as `check_assets` adds it
        let assets = u64::try_from(self.assets).unwrap_or(u64::MAX);
        self.blocks <= l.selection
            && self.text <= l.text
            && self.occurrences <= l.references
            && self.edges <= l.graph
            && self.rows <= l.attachments
            && self.over_blob == 0
            && assets <= l.assets
    }

    /// Whether a block of the snapshot has a reference occurrence over a row bound, so its
    /// reference rows need [`check_snapshot_rows`].
    pub(crate) fn has_long_rows(&self) -> bool {
        self.long_rows > 0
    }
}

/// The resources of one snapshot counted block by block while its blocks are read, before each
/// one is kept: the selection bound (one block per entry), the text and reference bounds, and
/// the graph, each refused with the error [`check_snapshot_limits`] gives for it. A reader that
/// charges every block before it keeps it never holds a snapshot past these bounds, whatever
/// the snapshot's size. A snapshot over two bounds may be refused for another one first than
/// the whole check would name; either way it is refused.
pub(crate) struct SnapshotBudget {
    l: Limits,
    blocks: usize,
    meter: references::ResourceMeter,
    edges: usize,
}

impl SnapshotBudget {
    pub(crate) fn new() -> SnapshotBudget {
        let l = limits();
        SnapshotBudget {
            l,
            blocks: 0,
            meter: references::ResourceMeter::new(&l),
            edges: 0,
        }
    }

    /// Counts block `b`, one more entry of the snapshot.
    pub(crate) fn charge(&mut self, b: &Block) -> Result<(), RdyError> {
        if self.blocks >= self.l.selection {
            return Err(limit("selection", self.l.selection, "blocks"));
        }
        self.blocks += 1;
        self.meter.charge(b)?;
        self.edges = self
            .edges
            .saturating_add(rdy_graph::edges_of(b).len() + usize::from(b.parent.is_some()));
        if self.edges > self.l.graph {
            return Err(limit("graph", self.l.graph, "edges"));
        }
        Ok(())
    }
}

/// The limits block `b` keeps on its own, whatever snapshot holds it: its text bounds, its
/// reference occurrences, its field depth and its graph edges. A block over one of them puts
/// every snapshot that holds it over the same limit, so a receiver can refuse it at once. A
/// reference row's location and token bounds depend on whether the snapshot holds the target,
/// so [`check_snapshot_limits`] checks them.
pub(crate) fn check_block_limits(b: &Block) -> Result<(), RdyError> {
    let l = limits();
    references::check_resources(std::iter::once(b), &l)?;
    check_graph(std::iter::once(b), &l)
}

/// Tests only: [`check_snapshot_limits`].
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn check_snapshot_limits_for_tests<'a>(
    blocks: impl IntoIterator<Item = &'a Block>,
    manifest: impl FnMut(&Hash) -> Result<Option<BlobManifest>, RdyError>,
) -> Result<(), RdyError> {
    check_snapshot_limits(blocks, manifest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, seed: &[u8], redaction: Option<Hash>) -> SelectionEntry {
        SelectionEntry {
            id: BlockId::parse(id).unwrap(),
            version: Hash::of(seed),
            redaction,
        }
    }

    /// D-C94DV: `Delivery.selection` is the publication selection identity. The one encoding
    /// lives in rdy-model; the engine's identity equals it for every entry list, and a fixed
    /// vector pins its bytes.
    #[test]
    fn rpl2_delivery_selection_is_the_publication_selection_identity() {
        let lists = [
            vec![],
            vec![entry("D-00001", b"1", None)],
            vec![
                entry("D-00001", b"1", None),
                entry("d-00002", b"2", Some(Hash::of(b"request"))),
                entry("s-1DENT", b"3", None),
            ],
            vec![entry("t-MEDGR", b"only", Some(Hash::of(b"r")))],
        ];
        let l = Limits::default();
        for entries in &lists {
            let model =
                rdy_model::foreign::selection_identity(entries.iter().map(|e| (&e.id, &e.version)))
                    .unwrap();
            assert_eq!(selection_identity(entries, &l).unwrap(), model);
        }
        let fixed = &lists[2];
        assert_eq!(
            selection_identity(fixed, &l).unwrap().to_string(),
            "90cb277b71b183434bcdee864c9cad5aca5be38b562ff9d94365251c55cb0660"
        );
    }
}
