//! Source preparation (D-0VCQ5): everything an output reads of the store, read before the output
//! boundary. The site and print builders receive a [`Prepared`] and never a source reader: no
//! page, trail, home, search, agent-file or print module reads the store, its history or its
//! tensions on its own.
//! A preparation may hold the store's diagram cache, which gets and puts drawings by key and
//! reads nothing else.
use crate::site::Site;
use crate::{changes, disagree, review, version};
use rdy_engine::reader::review::figure_blobs;
use rdy_engine::{
    BlobState, DiagramCache, Diff, E_REDACTED, Materialized, RdyError, ReadState, Scope,
    VersionInfo, VersionPosition,
};
use rdy_graph::Graph;
use rdy_model::{BlockId, Hash};
use rdy_schema::Pack;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

/// Which output a preparation is for: the site reads the review and the change summaries; the
/// print reads only its label and warnings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
    Site,
    Print,
}

/// What an output reads of one scope, read before it builds anything. It holds no store reader,
/// no closure that reads the store and no `ReadState`. Never kept across operations.
/// A preparation may hold the store's diagram cache, which gets and puts drawings by key and
/// reads nothing else.
pub(crate) struct Prepared {
    /// The scope's blocks, each figure whose blob lost content read as removed
    /// ([`FigureBlobs::project`]).
    pub m: Arc<Materialized>,
    pub g: Arc<Graph>,
    pub pack: Pack,
    /// The figure blobs the store holds, with their bytes, and those a redaction removed content
    /// of.
    pub blobs: FigureBlobs,
    pub site_name: String,
    pub description: Option<String>,
    pub position: VersionPosition,
    pub versions: Vec<VersionInfo>,
    /// When each version's landing was approved, by landing hash (hex).
    pub landed_ms: BTreeMap<String, i64>,
    /// The disagreements the consumer's site applies (`Site::set_disagreements`).
    pub disagreements: Vec<disagree::Disagreement>,
    /// The scope's text: `canon`, `view:<name>`, `tag:<version>`, `landing:<hash>` or
    /// `proposal:<hash>`.
    pub scope_text: String,
    /// The project's `.rdy` directory: for output safety only, never written into an output.
    /// Empty for an in-memory publication (`publication::prepare_resolved`), which is never
    /// placed by it; a durable local output keeps the project's directory and its guard.
    pub rdy_dir: PathBuf,
    pub history: History,
    /// How a named profile's output presents itself (`publication::prepare`); none for a source
    /// output, which keeps its existing rules.
    pub profile: Option<ProfilePresentation>,
    /// Where a live page's pill opens the menu (`SiteTarget::menu_url`); none for the source's
    /// default `/~versions/`. A static page never reads it.
    pub menu_url: Option<String>,
    /// The store's diagram cache (D-XM8MP): get and put of drawings by key, nothing else; none
    /// for a build with no store.
    pub diagram_cache: Option<DiagramCache>,
    /// What each shown content block's page marks of its as-built status (D-WJ0SJ, D-69YCN): the
    /// planned marker and, where the output shows it, the since label. A block that carries
    /// neither has no entry. It holds no derivation, override or excluded decision.
    pub status: BTreeMap<BlockId, BlockStatus>,
}

/// The render inputs of one prepared state, apart from what a single build or request owns
/// (D-F44G6, the F3 ruling): the selected blocks and graph, the pack, each shown figure's
/// descriptor (its length, or the request that removed it), the version facts, the review and
/// its summaries, the profile's presentation and the status words. It holds no store reader, no
/// `ReadState`, no diagram cache and no figure byte, so a review target can keep it between
/// requests and count it ([`crate::retained`]). A whole build lends it to its pages once
/// ([`Prepared::split`]); a review target lends it to each requested file.
pub(crate) struct Detached {
    pub m: Arc<Materialized>,
    pub g: Arc<Graph>,
    pub pack: Pack,
    /// The figure descriptors: `bytes` is always empty here (the bytes are the build's or the
    /// request's own).
    pub blobs: FigureBlobs,
    pub site_name: String,
    pub description: Option<String>,
    pub position: VersionPosition,
    pub versions: Vec<VersionInfo>,
    pub landed_ms: BTreeMap<String, i64>,
    pub disagreements: Vec<disagree::Disagreement>,
    pub history: History,
    pub profile: Option<ProfilePresentation>,
    pub status: BTreeMap<BlockId, BlockStatus>,
}

/// What [`Prepared::split`] leaves beside the [`Detached`] inputs: what one build or one request
/// owns, and is never kept with a review target.
pub(crate) struct Scoped {
    /// The bytes of the figures a whole build copies (empty for a review preparation).
    pub bytes: BTreeMap<Hash, Vec<u8>>,
    /// Where a live page's pill opens the menu.
    pub menu_url: Option<String>,
    /// The store's diagram cache, a handle on the store the preparation read.
    pub diagram_cache: Option<DiagramCache>,
}

impl Prepared {
    /// The detached render inputs, and the parts one build or request owns: the figure bytes,
    /// the menu link and the store's diagram cache. The blob states the preparation read to
    /// reach its sides are dropped here: no page reads them.
    pub(crate) fn split(self) -> (Detached, Scoped) {
        let Prepared {
            m,
            g,
            pack,
            mut blobs,
            site_name,
            description,
            position,
            versions,
            landed_ms,
            disagreements,
            scope_text: _,
            rdy_dir: _,
            history,
            profile,
            menu_url,
            diagram_cache,
            status,
        } = self;
        let bytes = std::mem::take(&mut blobs.bytes);
        blobs.states = BTreeMap::new();
        (
            Detached {
                m,
                g,
                pack,
                blobs,
                site_name,
                description,
                position,
                versions,
                landed_ms,
                disagreements,
                history,
                profile,
                status,
            },
            Scoped {
                bytes,
                menu_url,
                diagram_cache,
            },
        )
    }
}

/// The status words a block's page shows: `Planned`, or `since <version>` when the output shows
/// the since label. At most one is set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BlockStatus {
    pub planned: bool,
    /// The normalized version of a since label the output shows.
    pub since: Option<String>,
}

impl BlockStatus {
    /// The status a shown block carries: none for an unversioned block, and for a since block
    /// whose profile does not show the label.
    pub(crate) fn of(
        status: rdy_engine::as_built::Status,
        since: Option<&str>,
        pill: bool,
    ) -> Option<BlockStatus> {
        use rdy_engine::as_built::Status;
        match status {
            Status::Planned => Some(BlockStatus {
                planned: true,
                since: None,
            }),
            Status::Since if pill => Some(BlockStatus {
                planned: false,
                since: since.map(str::to_string),
            }),
            _ => None,
        }
    }
}

/// What a named profile's output reads beyond its selected state (RULING F3, D-0VCQ5): whether
/// it shows the decision trail, and the explicitly chosen tag's name with its `redacted` mark.
/// Only this mode chooses the neutral wording of a reference outside the selection and filters
/// authored local links.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProfilePresentation {
    pub trail: bool,
    /// The chosen tag's stored name; none for canon and a bare landing.
    pub tag_name: Option<String>,
    /// The chosen tag's history holds content a redaction removed (`VersionInfo::redacted`).
    pub tag_redacted: bool,
    /// Which output the profile is shown in.
    pub presentation: Presentation,
    /// The decisions outside the selection whose references the output drops (D-7M0YF), from
    /// the reference check; a live review adds its base's.
    pub dropped_decisions: BTreeSet<BlockId>,
}

/// Where a named profile is shown (D-CWC91, D-DK03K).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Presentation {
    /// A durable output (a static site, a print, a publication): the chosen tag's name alone.
    Output,
    /// A live route under a scope: the existing version header with the profile's title, its
    /// selected counts, the menu and the review controls.
    LiveRoute {
        /// The header's words (`version::profile_header`).
        header: version::Header,
        /// The whole colophon sentence (`version::profile_colophon`).
        colophon: String,
    },
    /// The profile-only site of canon: no pill, chip, menu, review or history.
    LiveOnly {
        /// The colophon sentence: the profile's title and a period.
        colophon: String,
    },
}

/// What an output reads of the scope's history: its review, the view or proposal version it
/// shows, the change summaries and the build's warnings.
pub(crate) struct History {
    /// What a review render changes, as its change rows read it ([`review::listed`]).
    pub listed: Option<review::Review>,
    /// The scope names the base `listed` is read against: the pages carry review marks.
    pub review_marks: bool,
    /// The view or proposal version the scope shows, with the blocks it changes.
    pub reviewed: Option<version::Reviewed>,
    /// The word diff of each changed block a page with review marks shows.
    pub inline_diffs: BTreeMap<BlockId, String>,
    /// The change summary of a review render (`changes.html`), when no doc owns the page.
    pub changes: Option<changes::Summary>,
    /// The summary of the landings since the tag (`changes-since.html`), when no doc owns the
    /// page.
    pub since: Option<changes::Summary>,
    /// The build's warnings for the scope, in order.
    pub warnings: Vec<String>,
    /// A named profile's review base, its selected state (D-CWC91): the words only it holds (a
    /// removed line, a removed page's row) read their references through it. None for the
    /// source, whose removed text reads against the scope's site.
    pub old: Option<Arc<Materialized>>,
    /// The change summaries a whole build still owes: it words them on its one site, and until
    /// then `changes`, `since` and `inline_diffs` are empty. None in a review preparation, which
    /// keeps its summaries worded and not the states they were read from.
    pub owed: Option<Box<Owed>>,
}

impl History {
    /// No review, no summary, no warning.
    pub fn empty() -> History {
        History {
            listed: None,
            review_marks: false,
            reviewed: None,
            inline_diffs: BTreeMap::new(),
            changes: None,
            since: None,
            warnings: vec![],
            old: None,
            owed: None,
        }
    }

    /// Words the summaries this history owes on a site of `m` built here and dropped.
    fn summarize(&mut self, m: &Materialized, pack: &Pack, site_name: &str) {
        let Some(owed) = self.owed.take() else {
            return;
        };
        let site = Site::new(m, pack, site_name);
        let made = owed.summaries(&site, pack, site_name, self.listed.as_ref());
        self.changes = made.changes;
        self.since = made.since;
        self.inline_diffs = made.inline_diffs;
    }
}

/// What [`history`] read of the store for the change summaries of a scope: all their words need
/// but the site of the paged state ([`Owed::summaries`]).
pub(crate) struct Owed {
    review: Option<OwedReview>,
    since: Option<OwedSince>,
}

/// The reads of the review's change summary, against the base [`History::listed`] reads.
struct OwedReview {
    /// The engine's diff from the base; none for the empty project.
    diff: Option<Diff>,
    /// The base's blocks; empty for the empty project.
    from: Arc<Materialized>,
    kind: version::ReviewedKind,
}

/// The reads of the summary of the landings since a tag.
struct OwedSince {
    tag: String,
    landings: u32,
    listed: review::Review,
    diff: Diff,
    from: Arc<Materialized>,
    /// The state the position counts to; none when it is the paged state.
    to: Option<Arc<Materialized>>,
}

/// The change summaries [`Owed::summaries`] words (see the [`History`] fields of these names).
pub(crate) struct Summaries {
    pub changes: Option<changes::Summary>,
    pub since: Option<changes::Summary>,
    pub inline_diffs: BTreeMap<BlockId, String>,
}

impl Owed {
    /// The summaries, worded on `site`, the site of the paged state; `listed` is what its
    /// review changes.
    pub(crate) fn summaries(
        self,
        site: &Site,
        pack: &Pack,
        site_name: &str,
        listed: Option<&review::Review>,
    ) -> Summaries {
        use rdy_engine::site_scope::{CHANGES_PAGE, SINCE_PAGE, summary_page_taken};
        // the change summary of a review render (sr6): against its base, or, for a proposal
        // version made on the empty project that no scope names, against that empty project. A
        // top-level doc that owns the path leaves out only the page (and its chip's link): the
        // review pages keep each edited block's inline diff.
        let mut changes_summary = None;
        let mut inline_diffs = BTreeMap::new();
        if let (Some(r), Some(rv)) = (self.review, listed) {
            let sides = changes::Sides {
                from: &r.from,
                to: site.m,
                text: site,
                from_text: None,
            };
            let (s, inline) = changes::summary(
                site,
                CHANGES_PAGE,
                rv,
                r.diff.as_ref(),
                &sides,
                &changes::Of::Review(r.kind),
            );
            // a top-level doc that owns the page keeps it (`scope_warnings` says so)
            if !summary_page_taken(site.m, CHANGES_PAGE) {
                changes_summary = Some(s);
            }
            // only a page with review marks shows an edited block's diff: those a base names
            if r.diff.is_some() {
                inline_diffs = inline;
            }
        }
        let since = self.since.map(|o| {
            // both sides read against the `to` side's site (O4)
            let to_site = o.to.as_ref().map(|tm| Site::new(tm, pack, site_name));
            let sides = changes::Sides {
                from: &o.from,
                to: o.to.as_deref().unwrap_or(site.m),
                text: to_site.as_ref().unwrap_or(site),
                from_text: None,
            };
            let (s, _) = changes::summary(
                site,
                SINCE_PAGE,
                &o.listed,
                Some(&o.diff),
                &sides,
                &changes::Of::Since {
                    tag: o.tag,
                    landings: o.landings,
                },
            );
            s
        });
        Summaries {
            changes: changes_summary,
            since,
            inline_diffs,
        }
    }
}

/// Reads everything an output of `scope` shows, for `purpose`.
pub(crate) fn source(
    rdy: &ReadState,
    scope: &Scope,
    purpose: Purpose,
) -> Result<Prepared, RdyError> {
    crate::probe::prepared();
    source_reading(rdy, scope, purpose, rdy, Keep::Bytes)
}

/// The site preparation of `scope` for a review target that renders its files on request
/// (D-F44G6): [`source`], with each shown figure's blob measured by its manifest and never read.
/// A requested figure file reads its bytes from the request's own captured state.
pub(crate) fn source_review(rdy: &ReadState, scope: &Scope) -> Result<Prepared, RdyError> {
    crate::probe::prepared();
    source_reading(rdy, scope, Purpose::Site, rdy, Keep::Lengths)
}

/// [`source`], reading the figure blobs through `reads` and keeping them as `keep` says.
fn source_reading(
    rdy: &ReadState,
    scope: &Scope,
    purpose: Purpose,
    reads: &dyn BlobReads,
    keep: Keep,
) -> Result<Prepared, RdyError> {
    let position = rdy.version_position(scope)?;
    let versions = rdy.versions()?;
    // when each version's landing was approved (only the versions' landings are read)
    let landed_ms: BTreeMap<String, i64> = versions
        .iter()
        .filter_map(|v| {
            let h: Hash = v.landing.parse().ok()?;
            let rec = rdy.reader().landing(&h).ok()?;
            Some((v.landing.clone(), rec.approved_by.at_ms))
        })
        .collect();
    // the figure blobs the store holds; a figure whose blob lost content reads as removed from
    // here on, so no page, summary or print reads its file or words
    let mut blobs = FigureBlobs::default();
    let m = blobs.side(rdy, reads, scope, keep)?;
    let site_name = rdy.project_name();
    let description = rdy.project_description();
    let pack = rdy.pack().clone();
    let g = rdy.graph(scope)?;
    let disagreements = disagree::list(rdy, scope)?;
    let mut history = history(rdy, reads, scope, purpose, &m, &position, &mut blobs)?;
    // a whole build words its summaries on the one site it pages; a review preparation keeps
    // its summaries between requests, so it words them now
    if keep != Keep::Bytes {
        history.summarize(&m, &pack, &site_name);
    }
    let scope_text = scope_text(&versions, scope);
    // a source output marks planned content and shows no since label (D-69YCN: no profile, off)
    let ids: Vec<BlockId> = m.ids().cloned().collect();
    let status: BTreeMap<BlockId, BlockStatus> = rdy
        .as_built(scope, ids.iter())?
        .into_iter()
        .filter_map(|(id, s)| BlockStatus::of(s.status, s.since.as_deref(), false).map(|b| (id, b)))
        .collect();
    Ok(Prepared {
        m,
        g,
        pack,
        blobs,
        site_name,
        description,
        position,
        versions,
        landed_ms,
        disagreements,
        scope_text,
        rdy_dir: rdy.root().join(".rdy"),
        history,
        profile: None,
        menu_url: None,
        diagram_cache: Some(rdy.reader().diagram_cache()),
        status,
    })
}

/// The scope as rdy reads it back: a version by its tag.
fn scope_text(versions: &[VersionInfo], scope: &Scope) -> String {
    match scope {
        Scope::Canon => "canon".to_string(),
        Scope::View(v) => format!("view:{v}"),
        Scope::At(h) => {
            let hex = h.to_string();
            match versions.iter().find(|v| v.landing == hex) {
                Some(v) => format!("tag:{}", v.name),
                None => format!("landing:{hex}"),
            }
        }
        Scope::Proposal(v) => format!("proposal:{v}"),
        Scope::Inflight => rdy_engine::INFLIGHT_SCOPE.to_string(),
    }
}

/// The history an output of `scope` shows. The site reads its review and what its change
/// summary and the summary since its tag are worded from ([`History::owed`]); the print only its
/// label's view or proposal version and the warnings. No site is built here.
fn history(
    rdy: &ReadState,
    reads: &dyn BlobReads,
    scope: &Scope,
    purpose: Purpose,
    m: &Materialized,
    position: &VersionPosition,
    blobs: &mut FigureBlobs,
) -> Result<History, RdyError> {
    use rdy_engine::site_scope::{SINCE_PAGE, summary_page_taken};
    // what the scope changes: its chip, its change summary, the home page's list and the menu's
    // count all read it (O12). A proposal version with no base here (made on the empty project,
    // read once canon has landed) still names itself and counts against that empty base
    let listed = review::listed(rdy, scope)?;
    // the review marks on the pages read only a base a scope names: that proposal version's
    // pages show none (the task-8 ruling)
    let base = match purpose {
        Purpose::Site => review::base_of(rdy, scope),
        Purpose::Print => None,
    };
    let reviewed = match listed.as_ref().map(|rv| rv.changed_blocks()) {
        Some(blocks) => reviewed_of(rdy, scope, blocks)?,
        None => None,
    };
    let since_of = since_of(rdy, scope, position);
    let warnings = crate::shape_warnings(
        m,
        reviewed.is_some() && listed.is_some(),
        since_of.as_ref().map(|(name, ..)| name.as_str()),
    );
    if purpose == Purpose::Print {
        // the print shows no review mark, no change summary and no diff: only the label
        return Ok(History {
            reviewed,
            warnings,
            ..History::empty()
        });
    }
    let review_marks = base.is_some();

    let owed_review = match (&reviewed, &listed) {
        (Some(r), Some(_)) => {
            let (diff, from) = match &base {
                Some(b) => (
                    Some(rdy.diff(b, scope)?),
                    blobs.side(rdy, reads, b, Keep::States)?,
                ),
                None => (None, Default::default()),
            };
            Some(OwedReview {
                diff,
                from,
                kind: r.kind,
            })
        }
        _ => None,
    };
    // the summary of the landings since the tag (sr6): from the tag to the state the position
    // counts to; a top-level doc that owns the page keeps it (`scope_warnings` says so)
    let mut owed_since = None;
    if let Some((name, landings, tag, to)) = since_of
        && !summary_page_taken(m, SINCE_PAGE)
    {
        let listed = review::between(rdy, &tag, &to)?;
        let diff = rdy.diff(&tag, &to)?;
        let from = blobs.side(rdy, reads, &tag, Keep::States)?;
        let to = (to != *scope)
            .then(|| blobs.side(rdy, reads, &to, Keep::States))
            .transpose()?;
        owed_since = Some(OwedSince {
            tag: name,
            landings,
            listed,
            diff,
            from,
            to,
        });
    }
    let owed = (owed_review.is_some() || owed_since.is_some()).then(|| {
        Box::new(Owed {
            review: owed_review,
            since: owed_since,
        })
    });
    Ok(History {
        listed,
        review_marks,
        reviewed,
        warnings,
        owed,
        ..History::empty()
    })
}

/// The figure blobs a build reads (D-3M81W): the bytes of each readable blob of the scope, and
/// the blobs a redaction removed a chunk of, by the first request that removed one. A removed
/// blob's bytes are never read, so they never reach an asset file or the print's image decoder.
/// Each blob's state is read once per build from its metadata, and its bytes once, only when the
/// scope a build pages shows it (D-FY4VF).
#[derive(Default)]
pub(crate) struct FigureBlobs {
    /// The bytes of each readable blob the paged scope shows; empty for a review preparation,
    /// whose requested figure files read their own bytes ([`Keep::Lengths`]).
    pub bytes: BTreeMap<Hash, Vec<u8>>,
    /// The length of each readable blob the paged scope shows: what a page reads of a blob (that
    /// it is there, and its size). It has an entry for every blob of `bytes`.
    pub lens: BTreeMap<Hash, u64>,
    pub removed: BTreeMap<Hash, Hash>,
    /// The state each blob this build reached read as, kept for the build's other sides.
    states: BTreeMap<Hash, BlobState>,
}

/// What [`FigureBlobs::side`] keeps of the readable blobs of a side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Keep {
    /// The bytes and the length of each (the scope a whole build pages).
    Bytes,
    /// The length of each, from its manifest; no byte is read (a review preparation).
    Lengths,
    /// Only which blobs lost content (a change summary's other side).
    States,
}

impl FigureBlobs {
    /// The blobs of a named profile's selection: the bytes its bounded asset reader read, and the
    /// blobs a redaction removed content of, by the request that did.
    pub(crate) fn selected(bytes: BTreeMap<Hash, Vec<u8>>, removed: BTreeMap<Hash, Hash>) -> Self {
        let lens = lens_of(&bytes);
        FigureBlobs {
            bytes,
            lens,
            removed,
            states: BTreeMap::new(),
        }
    }

    /// [`FigureBlobs::selected`] with the lengths of the readable blobs alone: a review
    /// preparation keeps no figure byte.
    pub(crate) fn measured(lens: BTreeMap<Hash, u64>, removed: BTreeMap<Hash, Hash>) -> Self {
        FigureBlobs {
            bytes: BTreeMap::new(),
            lens,
            removed,
            states: BTreeMap::new(),
        }
    }

    /// The blocks of `scope`, each figure whose blob lost content read as removed. `keep` reads
    /// and keeps the bytes of each readable blob (the scope a build pages); a change summary's
    /// other side only reads which blobs lost content, never a byte. A figure's dark image
    /// (D-3DAX4) is read as its light one is; when either lost content the figure reads as
    /// removed and neither image is read for it (D-TBDA1 rule 6): every state is read from the
    /// metadata first, before any byte.
    fn side(
        &mut self,
        rdy: &ReadState,
        reads: &dyn BlobReads,
        scope: &Scope,
        keep: Keep,
    ) -> Result<Arc<Materialized>, RdyError> {
        let m = rdy.materialized(scope)?;
        let mut figures: Vec<Vec<Hash>> = vec![];
        for b in m.iter() {
            let blobs = figure_blobs(b);
            if blobs.is_empty() {
                continue;
            }
            for h in &blobs {
                if self.lens.contains_key(h) || self.states.contains_key(h) {
                    continue;
                }
                let state = reads.state(h)?;
                self.states.insert(*h, state);
                if let BlobState::Removed(request) = state {
                    self.removed.insert(*h, request);
                }
            }
            figures.push(blobs);
        }
        if keep != Keep::States {
            for blobs in figures {
                // a figure that lost content shows the notice: none of its bytes is read
                if blobs.iter().any(|h| self.removed.contains_key(h)) {
                    continue;
                }
                for h in blobs {
                    if self.lens.contains_key(&h)
                        || self.states.get(&h) != Some(&BlobState::Readable)
                    {
                        continue;
                    }
                    // a readable blob the paged scope shows: its bytes, once, or its length
                    let removed = match keep {
                        Keep::Bytes => match reads.bytes(&h) {
                            Ok(bytes) => {
                                self.lens.insert(h, bytes.len() as u64);
                                self.bytes.insert(h, bytes);
                                None
                            }
                            Err(e) => Some(removed_by(&e).ok_or(e)?),
                        },
                        Keep::Lengths | Keep::States => match reads.len(&h)? {
                            BlobLen::Len(n) => {
                                self.lens.insert(h, n);
                                None
                            }
                            BlobLen::Removed(request) => Some(request),
                        },
                    };
                    if let Some(request) = removed {
                        self.states.insert(h, BlobState::Removed(request));
                        self.removed.insert(h, request);
                    }
                }
            }
        }
        Ok(self.project(m))
    }

    /// `m` with each figure whose blob, or dark image, lost content read as a removed block: its
    /// id, type, parent and order, the notice, no fields, and its own recorded version (Task 3's
    /// projection). Its alt text, caption and file names are never read again, and the other
    /// image never stands in (D-TBDA1 rule 6).
    pub(crate) fn project(&self, m: Arc<Materialized>) -> Arc<Materialized> {
        match rdy_engine::reader::review::mask_removed(&m, &BTreeMap::new(), &self.removed) {
            Some(masked) => Arc::new(masked),
            None => m,
        }
    }
}

/// The length of a readable blob from its manifest, or the request that removed a chunk of it
/// (the read of its bytes would be refused by that request).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BlobLen {
    Len(u64),
    Removed(Hash),
}

/// What collecting a build's figure blobs reads of the store: a blob's state from its metadata,
/// its bytes, and its length. A source build reads through the store; a test counts the reads.
pub(crate) trait BlobReads {
    fn state(&self, h: &Hash) -> Result<BlobState, RdyError>;
    fn bytes(&self, h: &Hash) -> Result<Vec<u8>, RdyError>;
    /// The blob's length by its manifest, with the removal walk of its chunks: no chunk is read.
    fn len(&self, h: &Hash) -> Result<BlobLen, RdyError>;
}

impl BlobReads for ReadState {
    fn state(&self, h: &Hash) -> Result<BlobState, RdyError> {
        self.reader().blob_state(h).map_err(RdyError::from)
    }

    fn bytes(&self, h: &Hash) -> Result<Vec<u8>, RdyError> {
        self.reader().get_blob(h).map_err(RdyError::from)
    }

    fn len(&self, h: &Hash) -> Result<BlobLen, RdyError> {
        use rdy_engine::publication::{PublicationSource, ReadPublicationSource};
        // the source reads only the store's blob manifests and removal marks here: its pack and
        // words are never read
        let source = ReadPublicationSource::with_settings(self, self.pack(), "", None);
        if let Some(request) = source.removed_blob(h)? {
            return Ok(BlobLen::Removed(request));
        }
        Ok(BlobLen::Len(source.manifest(h)?.map_or(0, |m| m.len)))
    }
}

/// The length of each blob of `bytes`.
pub(crate) fn lens_of(bytes: &BTreeMap<Hash, Vec<u8>>) -> BTreeMap<Hash, u64> {
    bytes.iter().map(|(h, b)| (*h, b.len() as u64)).collect()
}

/// The request an `E_REDACTED` refusal names (`Content removed by redaction {hash}.`); none for
/// any other error.
pub(crate) fn removed_by(e: &RdyError) -> Option<Hash> {
    if e.code != E_REDACTED {
        return None;
    }
    e.message
        .strip_prefix("Content removed by redaction ")?
        .strip_suffix('.')?
        .parse()
        .ok()
}

/// The summary of the landings since the tag a scope counts from (sr6): the tag's name, how many
/// landings, the tag's scope, and the state the position counts to (canon, a view's or
/// proposal's base, or the as-of landing). None when the scope counts no landing since a tag.
fn since_of(
    rdy: &ReadState,
    scope: &Scope,
    position: &VersionPosition,
) -> Option<(String, u32, Scope, Scope)> {
    match (&position.version, position.landings_since) {
        (Some(v), n) if n > 0 => {
            let to = match scope {
                Scope::Canon => Some(Scope::Canon),
                Scope::View(_) | Scope::Proposal(_) => review::base_of(rdy, scope),
                Scope::At(h) => Some(Scope::At(*h)),
                Scope::Inflight => None,
            };
            let tag = v.landing.parse::<Hash>().ok().map(Scope::At);
            tag.zip(to).map(|(tag, to)| (v.name.clone(), n, tag, to))
        }
        _ => None,
    }
}

/// What a review render shows (D-BMX8P): a view's name and owner, or a proposal version's title
/// and author, with the `blocks` it changes (`Review::changed_blocks`). None for any other scope.
pub(crate) fn reviewed_of(
    rdy: &ReadState,
    scope: &Scope,
    blocks: u32,
) -> Result<Option<version::Reviewed>, RdyError> {
    Ok(match scope {
        Scope::View(name) => Some(version::Reviewed {
            kind: version::ReviewedKind::View,
            name: name.clone(),
            author: rdy
                .view_head(name)
                .and_then(|h| h.owner.as_ref())
                .map(|o| o.actor.clone()),
            blocks,
        }),
        Scope::Proposal(v) => {
            let p = rdy.proposal_version(v)?;
            Some(version::Reviewed {
                kind: version::ReviewedKind::Proposal,
                name: p.title,
                author: Some(p.provenance.actor),
                blocks,
            })
        }
        Scope::Canon | Scope::At(_) | Scope::Inflight => None,
    })
}

#[cfg(test)]
mod dgm2 {
    use super::*;
    use rdy_engine::{Rdy, Session, WriteRequest};
    use rdy_model::Role;
    use serde_json::{Value, json};
    use std::cell::RefCell;

    fn session(role: Role) -> Session {
        Session::human("human:qa".into(), role).unwrap()
    }

    fn write(r: &mut Rdy, view: &str, ops: Value) -> BTreeMap<String, String> {
        r.write(
            &session(Role::Writer),
            WriteRequest {
                view: view.into(),
                ops: serde_json::from_value(ops).expect("ops"),
                justification: None,
                message: String::new(),
            },
        )
        .expect("write")
        .created
        .into_iter()
        .collect()
    }

    fn land(r: &mut Rdy, view: &str) {
        let p = r
            .propose(&session(Role::Writer), view, view, Some("test summary"))
            .expect("propose");
        r.land(&session(Role::Approver), &p.id).expect("land");
    }

    /// The store, with each blob state and byte read counted by hash.
    struct Counting<'a> {
        rdy: &'a ReadState,
        states: RefCell<BTreeMap<Hash, u32>>,
        bytes: RefCell<BTreeMap<Hash, u32>>,
    }

    impl BlobReads for Counting<'_> {
        fn state(&self, h: &Hash) -> Result<BlobState, RdyError> {
            *self.states.borrow_mut().entry(*h).or_default() += 1;
            self.rdy.state(h)
        }

        fn bytes(&self, h: &Hash) -> Result<Vec<u8>, RdyError> {
            *self.bytes.borrow_mut().entry(*h).or_default() += 1;
            self.rdy.bytes(h)
        }

        fn len(&self, h: &Hash) -> Result<BlobLen, RdyError> {
            self.rdy.len(h)
        }
    }

    #[test]
    fn dgm2_one_blob_read_per_build() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut r = Rdy::init(dir.path(), "rdy-standard").expect("init");
        let shared = r.store_mut().put_blob(b"shared figure bytes").unwrap();
        let old = r.store_mut().put_blob(b"history figure bytes").unwrap();
        let fig = |id: &str, parent: &str, blob: &Hash| {
            json!({"op": "create", "type": "figure", "id": id, "parent": parent,
                "fields": {"blob": blob.to_string(), "media_type": "image/png", "alt": "A figure"}})
        };
        // the shared blob in two docs, and a blob only the tag's history shows
        let ids = write(
            &mut r,
            "w1",
            json!([
                {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "a", "title": "Doc A", "doc_type": "page"}},
                {"op": "create", "type": "prose", "id": "$ap", "parent": "$a", "body": "A words."},
                {"op": "create", "type": "doc", "id": "$b", "fields": {"name": "b", "title": "Doc B", "doc_type": "page"}},
                fig("$fa", "$a", &shared),
                fig("$fb", "$b", &shared),
                fig("$fo", "$a", &old),
            ]),
        );
        land(&mut r, "w1");
        r.tag(&session(Role::Approver), "v1.0.0", None, None)
            .expect("tag");
        write(&mut r, "w2", json!([{"op": "delete", "id": ids["$fo"]}]));
        land(&mut r, "w2");
        // a view under review: its base (canon), the tag and canon are the history sides
        write(
            &mut r,
            "work",
            json!([{"op": "update", "id": ids["$ap"], "body": "A words, edited."}]),
        );
        let st = r.read();
        let reads = Counting {
            rdy: &st,
            states: RefCell::default(),
            bytes: RefCell::default(),
        };
        let scope = Scope::View("work".into());
        for build in 1..=2u32 {
            let p =
                source_reading(&st, &scope, Purpose::Site, &reads, Keep::Bytes).expect("prepare");
            assert!(
                p.history.owed.as_ref().is_some_and(|o| o.since.is_some()),
                "the tag's history is read"
            );
            assert_eq!(p.blobs.bytes.keys().collect::<Vec<_>>(), vec![&shared]);
            // one byte read and one metadata read of the shared blob per build; the history-only
            // blob's state is read once and its bytes never
            assert_eq!(
                *reads.bytes.borrow(),
                BTreeMap::from([(shared, build)]),
                "build {build}"
            );
            assert_eq!(
                *reads.states.borrow(),
                BTreeMap::from([(shared, build), (old, build)]),
                "build {build}"
            );
        }
    }
}
