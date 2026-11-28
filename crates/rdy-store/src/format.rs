//! The store's format (D-WWAK7): a feature manifest, not a format number. The manifest lists the
//! features a store uses, each with its class and the first rdy that knows it. The authoritative
//! copy is the log's ref `meta/store_features` (the manifest's canonical JSON); the `FEATURES`
//! file mirrors it, so an open can refuse a store before it opens the index or the log.
//!
//! `FORMAT` holds exactly two lines, `rdy store format` and `store_format 19`, so every released
//! rdy reads a feature store as one a newer rdy wrote. The manifest is in `FEATURES` beside it:
//! the line `rdy store features 1`, then the compact JSON. rdy writes `FEATURES` before `FORMAT`,
//! each by rename; a `FORMAT` at 19 with no `FEATURES` is the invalid-manifest refusal. "The
//! store's `FORMAT`" below means the two files together.
//!
//! An rdy that knows every feature of a manifest reads and writes the store. For a feature it
//! does not know, the class decides: `compatible` permits writes, `read_only_compatible` permits
//! reads only, and `incompatible` refuses the open with the feature's required version.
//!
//! The scalar formats of earlier rdy builds (`rdy store format`, `store_format <n>`) are refused
//! here: 10 to 18 moved with dump and load, a later number is no build's, and an earlier one is
//! re-created. Only `Store::create`, `Store::create_holder`, a load and a feature's first use
//! write a `FORMAT`; an open writes one only to put back a `FORMAT` that lists more than its
//! sealed log (the leftover of a first use whose batch never sealed), because the log's ref is
//! the authority.
use crate::error::StoreError;
use crate::fsutil;
use crate::segment::Location;
use rdy_model::Hash;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::path::Path;

/// The last scalar store format (store format 18, the pair (3, 18)). No rdy writes a scalar
/// format after it: this is a historical number, never the current store.
pub const LAST_SCALAR_STORE_FORMAT: u32 = 18;
/// The first store format that a dump carries (dl2, D-69AY3): dump format 1 carries 10 to 12,
/// dump format 2 carries 13 to 15, dump format 3 carries 16 to 18. A store of this format or a
/// later scalar one moves to a feature store with dump and load; an earlier one cannot.
pub const FIRST_DUMP_STORE_FORMAT: u32 = 10;
/// The store format file in the store directory: two scalar lines.
pub const FORMAT_FILE: &str = "FORMAT";
/// The manifest's mirror file, beside `FORMAT`.
pub const FEATURES_FILE: &str = "FEATURES";
/// The scalar store format a feature store's `FORMAT` holds: one past the last scalar format, so
/// an rdy of a scalar format reads the store as one a newer rdy wrote.
pub const FEATURE_STORE_FORMAT: u32 = 19;
/// The historical log ref of a scalar store format, in ASCII decimal. A load keeps the ones its
/// dump holds as they are; no rdy writes one now.
pub const REF_STORE_FORMAT: &str = "meta/store_format";
/// The authoritative log ref of the store's features: the manifest's canonical JSON.
pub const REF_STORE_FEATURES: &str = "meta/store_features";
/// The log ref of the last store upgrade's receipt ([`UpgradeReceipt`]). Only the internal
/// upgrade transaction writes it.
pub const REF_UPGRADE: &str = "meta/upgrade";
/// The grammar of the `FEATURES` file and of the manifest.
pub const MANIFEST_VERSION: u32 = 1;
/// The most bytes of one manifest's JSON.
pub const MAX_MANIFEST_BYTES: usize = 65_536;
/// The most features of one manifest.
pub const MAX_FEATURES: usize = 256;
/// The most bytes of one upgrade receipt's JSON.
pub const MAX_RECEIPT_BYTES: usize = 65_536;
/// The most steps of one upgrade receipt.
pub const MAX_RECEIPT_STEPS: usize = 256;
/// The first rdy that knows the seven features of O11 (D-1HDVA): the release that carries them.
/// The workspace version of that release equals it. Each later feature has its own minimum
/// ([`required_rdy`]); this one never moves.
pub const FEATURE_REQUIRED_RDY: &str = "0.26.0";
/// The first rdy that knows [`FEATURE_FOREIGN_COPY`] (R, repo links): the release that registers
/// the shared foreign shapes. The release that carries them sets it to its own version.
pub const FOREIGN_COPY_REQUIRED_RDY: &str = "0.48.0";
/// The first rdy that knows [`FEATURE_FIGURE_DARK`] (D-MKSFF): the release that first ships a
/// figure's dark image. It never moves.
pub const FIGURE_DARK_REQUIRED_RDY: &str = "0.51.0";
/// The first rdy that knows [`FEATURE_SNAPSHOT_DELTA`] (D-RP6SM, D-918YB): the release that
/// ships snapshot deltas. It never moves.
pub const SNAPSHOT_DELTA_REQUIRED_RDY: &str = "0.52.0";
/// The first rdy that knows [`FEATURE_HUB_CANON`] (D-DZDB7): the release that first ships the
/// holder's canon, views, held chains and replaced marks. It never moves.
pub const HUB_CANON_REQUIRED_RDY: &str = "0.53.0";
/// The first rdy that knows [`FEATURE_SYNC_STATE`] (D-3RSCW): the release that first ships a
/// project's sync state. It never moves.
pub const SYNC_STATE_REQUIRED_RDY: &str = "0.53.0";
/// The first rdy that knows [`FEATURE_PORTED_CHANGE`]: the release that first stores a port.
/// It never moves.
pub const PORTED_CHANGE_REQUIRED_RDY: &str = "0.58.0";
/// The first rdy that knows [`FEATURE_DEDUP_SPANS`] (D-1ER84): the release that first maps a
/// repeated byte run.
pub const DEDUP_SPANS_REQUIRED_RDY: &str = "0.59.0";
/// The first rdy that knows `plan_delta` (D-3PNRK).
pub const PLAN_DELTA_REQUIRED_RDY: &str = "0.59.0";
/// The first rdy that knows [`FEATURE_PARTIAL_HISTORY`].
pub const PARTIAL_HISTORY_REQUIRED_RDY: &str = "0.59.0";
/// The first rdy that knows [`FEATURE_NEIGHBOR_PLAN`] (D-TQ304, D-XDWH6): the release that
/// first writes PLAN encoding 2. It never moves.
pub const NEIGHBOR_PLAN_REQUIRED_RDY: &str = "0.61.0";
/// A version's stored readiness assessment (ASSESSMENT, a landing's `assessment`).
pub const FEATURE_ASSESSMENT: &str = "assessment";
/// A check request (CHECK_REQUEST, a Check review or verdict, an AcceptVerdict answer).
pub const FEATURE_CHECK_REQUEST: &str = "check_request";
/// Content identity without sibling order (content-2, D-TX3KH): no first-use record.
pub const FEATURE_CONTENT_HASH_V2: &str = "content_hash_v2";
/// A dispute and its resolution (DISPUTE, DISPUTE_RESOLUTION, a Dispute or ResolveDispute
/// answer).
pub const FEATURE_DISPUTE: &str = "dispute";
/// Versioned object encodings (D-WWAK7): any frame of encoding 1 or more.
pub const FEATURE_OBJECT_ENCODING: &str = "object_encoding";
/// A tension plan item (PlanKind::Tension, PlanAct::Dismiss, PlanOutcome::Dismissed).
pub const FEATURE_PLAN_TENSION: &str = "plan_tension";
/// A replayed change (`ChangeLinks::replayed_from`).
pub const FEATURE_VIEW_REPLAY: &str = "view_replay";
/// A ported change (D-RHYNQ) and a removed port's residue (D-PKC71): any frame in a port
/// encoding (`crate::codec::PORT_ENCODINGS`), CHANGE 3 or 4 or REDACTION_RESIDUE 2. The first
/// committed batch that stores one activates it, a batch that stores only a port's residue too.
pub const FEATURE_PORTED_CHANGE: &str = "ported_change";
/// The foreign copy of repo links (D-FK58A, D-2WY7Y): a FOREIGN entry, a block with a foreign
/// part or a `repo_link` block, and every record in a kind's optional repo-links encoding
/// (`crate::codec::OPTIONAL`). A local instruction alone never uses it.
pub const FEATURE_FOREIGN_COPY: &str = "foreign_copy";
/// A figure's dark image (D-MKSFF, D-3DAX4): a `figure` block that sets `dark_blob`, alone or in
/// a change's create or update. It stays on once a record uses it, whatever is removed later.
pub const FEATURE_FIGURE_DARK: &str = "figure_dark";
/// Snapshot deltas (D-RP6SM, D-918YB, D-7K4Z0): a SNAPSHOT_DELTA record, the snapshot of one
/// landing as the difference from the previous landing's map. A new store and a new holder list
/// it from their first batch ([`baseline_features`]); in a legacy store, its first use or the
/// registered upgrade step (`crate::upgrade::snapshot_delta_step`) activates it.
pub const FEATURE_SNAPSHOT_DELTA: &str = "snapshot_delta";
/// A holder's canon (D-DZDB7, D-R80JP): the first holder batch that writes `canon`, a `view/`,
/// a `held/` or a `replaced/` ref activates it, in that batch (`crate::hub_canon`). No object
/// turns it on, and no upgrade step writes it.
pub const FEATURE_HUB_CANON: &str = "hub_canon";
/// A project's sync state (D-3RSCW): the first batch that writes a `meta/sync/` ref activates
/// it, in that batch (`crate::sync_state`). No object turns it on, and no upgrade step writes it.
pub const FEATURE_SYNC_STATE: &str = "sync_state";
/// Deduplicated spans (D-1ER84): the store's span map (`crate::dedup`) may give the disk space
/// of an exact repeated byte run back, so a raw segment read can hold a hole that only the map
/// fills. A new store and a new holder list it from their first batch ([`baseline_features`]);
/// in an older store, the optional upgrade step `dedup-spans-1` activates it
/// (`crate::upgrade::dedup_spans_step`). No object turns it on.
pub const FEATURE_DEDUP_SPANS: &str = "dedup_spans";
/// Plan deltas (D-3PNRK): any PLAN frame of encoding 1 or 2 (`crate::codec::PLAN_DELTA_ENCODINGS`), a
/// whole version or the difference from the version before it. The first committed batch that
/// stores one activates it, a whole version-1 record too. A PLAN of encoding 0 never uses it.
pub const FEATURE_PLAN_DELTA: &str = "plan_delta";
/// Grouped neighbor evidence (D-TQ304, D-XDWH6): any PLAN frame of encoding 2
/// (`rdy_model::encoding::PLAN_NEIGHBOR_ENCODING`), a whole version or a delta, whose answers to
/// a neighbor confirm bind the digest of the item's whole cause set and whose seal may hold a
/// confirmed neighbor update. The body layout is encoding 1's, so such a frame also uses
/// `plan_delta`. The first committed batch that stores one activates it; no new store lists it
/// from its first batch.
pub const FEATURE_NEIGHBOR_PLAN: &str = "neighbor_plan";
/// A partial history (D-GGTYA, D-4PV25): a canon state (sync stream format 5) holds a tip's
/// state and attachments, and names as prerequisites the frontier edges that a later history
/// fetch brings. A canon state's header lists it, so its receiver reads those prerequisites by
/// the state's link table. No record uses it and no new store writes it: a store lists it only
/// when it takes a canon state, with the history ref that marks it incomplete.
pub const FEATURE_PARTIAL_HISTORY: &str = "partial_history";

/// The features this rdy registers (O11, D-1HDVA; repo links; D-MKSFF; D-RP6SM; D-DZDB7;
/// D-3RSCW; hub ports, D-RHYNQ; D-GGTYA; D-TQ304), sorted by name. Each is `incompatible` and
/// needs its own minimum ([`required_rdy`]).
pub const REGISTERED_FEATURES: [&str; 17] = [
    FEATURE_ASSESSMENT,
    FEATURE_CHECK_REQUEST,
    FEATURE_CONTENT_HASH_V2,
    FEATURE_DEDUP_SPANS,
    FEATURE_DISPUTE,
    FEATURE_FIGURE_DARK,
    FEATURE_FOREIGN_COPY,
    FEATURE_HUB_CANON,
    FEATURE_NEIGHBOR_PLAN,
    FEATURE_OBJECT_ENCODING,
    FEATURE_PARTIAL_HISTORY,
    FEATURE_PLAN_DELTA,
    FEATURE_PLAN_TENSION,
    FEATURE_PORTED_CHANGE,
    FEATURE_SNAPSHOT_DELTA,
    FEATURE_SYNC_STATE,
    FEATURE_VIEW_REPLAY,
];

/// The first rdy that knows registered feature `name`: [`FOREIGN_COPY_REQUIRED_RDY`] for
/// `foreign_copy`, [`FIGURE_DARK_REQUIRED_RDY`] for `figure_dark`,
/// [`SNAPSHOT_DELTA_REQUIRED_RDY`] for `snapshot_delta`, [`HUB_CANON_REQUIRED_RDY`] for
/// `hub_canon`, [`SYNC_STATE_REQUIRED_RDY`] for `sync_state`, [`PORTED_CHANGE_REQUIRED_RDY`] for
/// `ported_change`, [`DEDUP_SPANS_REQUIRED_RDY`] for `dedup_spans`, [`PLAN_DELTA_REQUIRED_RDY`]
/// for `plan_delta`, [`PARTIAL_HISTORY_REQUIRED_RDY`] for `partial_history`,
/// [`NEIGHBOR_PLAN_REQUIRED_RDY`] for `neighbor_plan`, [`FEATURE_REQUIRED_RDY`] for the seven of
/// O11.
pub fn required_rdy(name: &str) -> &'static str {
    match name {
        FEATURE_FOREIGN_COPY => FOREIGN_COPY_REQUIRED_RDY,
        FEATURE_FIGURE_DARK => FIGURE_DARK_REQUIRED_RDY,
        FEATURE_SNAPSHOT_DELTA => SNAPSHOT_DELTA_REQUIRED_RDY,
        FEATURE_HUB_CANON => HUB_CANON_REQUIRED_RDY,
        FEATURE_SYNC_STATE => SYNC_STATE_REQUIRED_RDY,
        FEATURE_PORTED_CHANGE => PORTED_CHANGE_REQUIRED_RDY,
        FEATURE_DEDUP_SPANS => DEDUP_SPANS_REQUIRED_RDY,
        FEATURE_PLAN_DELTA => PLAN_DELTA_REQUIRED_RDY,
        FEATURE_PARTIAL_HISTORY => PARTIAL_HISTORY_REQUIRED_RDY,
        FEATURE_NEIGHBOR_PLAN => NEIGHBOR_PLAN_REQUIRED_RDY,
        _ => FEATURE_REQUIRED_RDY,
    }
}

/// The registered feature `name`, with its class and required version.
pub(crate) fn registered(name: &str) -> StoreFeature {
    StoreFeature {
        name: name.into(),
        class: FeatureClass::Incompatible,
        required_rdy: required_rdy(name).into(),
    }
}

/// The block type of a repo link (repo links): its first write turns `foreign_copy` on.
pub const REPO_LINK_TYPE: &str = "repo_link";

/// The block type of a figure, and the field of its dark image (D-3DAX4): a figure that sets it
/// turns `figure_dark` on.
pub const FIGURE_TYPE: &str = "figure";
pub const DARK_BLOB_FIELD: &str = "dark_blob";

/// Whether `b` is a figure with a dark image: its first write turns `figure_dark` on.
pub fn is_dark_figure(b: &rdy_model::Block) -> bool {
    b.block_type == FIGURE_TYPE && b.fields.contains_key(DARK_BLOB_FIELD)
}

/// The name of the feature tests inject ([`inject_test_feature`]); production never registers
/// it.
pub const TEST_FEATURE: &str = "test_feature";
/// The required version of the injected test feature.
pub const TEST_FEATURE_RDY: &str = "99.0.0";

/// The first line of the `FEATURES` file.
const FEATURES_LINE: &str = "rdy store features 1";
/// The first line of the `FEATURES` file, before its grammar number.
const FEATURES_WORDS: &str = "rdy store features ";
/// The first line of the `FORMAT` file, of every store format.
const SCALAR_LINE: &str = "rdy store format";

/// The text of a feature store's `FORMAT` file: `rdy store format`, then `store_format 19`.
pub fn format_file_text() -> String {
    format!("{SCALAR_LINE}\nstore_format {FEATURE_STORE_FORMAT}\n")
}

/// How an rdy that does not know a feature treats a store that uses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureClass {
    /// Read and write it.
    Compatible,
    /// Read it only.
    ReadOnlyCompatible,
    /// Do not open it.
    Incompatible,
}

impl FeatureClass {
    /// The class's JSON text.
    pub fn as_str(self) -> &'static str {
        match self {
            FeatureClass::Compatible => "compatible",
            FeatureClass::ReadOnlyCompatible => "read_only_compatible",
            FeatureClass::Incompatible => "incompatible",
        }
    }
}

/// One feature of a manifest: its name, its class and the first rdy that knows it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct StoreFeature {
    pub name: String,
    pub class: FeatureClass,
    pub required_rdy: String,
}

/// A store's features: the manifest grammar and the features, sorted by name. Its canonical JSON
/// is compact, with the fields in this order.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StoreFeatures {
    pub manifest_version: u32,
    pub features: Vec<StoreFeature>,
}

/// Why a manifest is invalid: one of the closed reasons (`unsupported manifest version`,
/// `manifest exceeds 65536 bytes`, `more than 256 features`, `duplicate feature`, `features are
/// not sorted`, `invalid feature name`, `invalid required_rdy`, `wrong feature class`, `unknown
/// field {key}` and `invalid JSON`).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ManifestError(pub String);

impl ManifestError {
    fn of(reason: &str) -> ManifestError {
        ManifestError(reason.to_string())
    }

    /// The error of `reason`, in fallibly grown storage: a refused allocation is `Allocation`,
    /// so a fallible reader's refusal never aborts.
    fn try_of(reason: &str) -> Result<ManifestError, ParseFailure> {
        let mut text = String::new();
        text.try_reserve_exact(reason.len())
            .map_err(|_| ParseFailure::Allocation)?;
        text.push_str(reason);
        Ok(ManifestError(text))
    }

    /// The store's refusal of a manifest with this reason (E_STORE_FORMAT).
    pub fn store_error(&self) -> StoreError {
        StoreError::Format {
            message: format!("store feature manifest is invalid: {}", self.0),
            fix: "restore the store from a backup".into(),
        }
    }
}

const INVALID_JSON: &str = "invalid JSON";

/// `text` as an error message echoes a key: its first 80 characters, with an ellipsis when there
/// are more.
fn clip(text: &str) -> String {
    match text.char_indices().nth(80) {
        Some((at, _)) => format!("{}\u{2026}", &text[..at]),
        None => text.to_string(),
    }
}

/// Whether `name` is a feature name: `[a-z][a-z0-9_]{0,63}`.
pub fn valid_feature_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty()
        && b.len() <= 64
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_')
}

/// Whether `id` is a valid upgrade step id: a feature name, or a versioned id — lowercase
/// words joined by `-` that ends in `-` and a decimal version (`dedup-spans-1`). At most 64
/// bytes.
pub fn valid_step_id(id: &str) -> bool {
    if valid_feature_name(id) {
        return true;
    }
    if id.len() > 64 {
        return false;
    }
    let Some((words, version)) = id.rsplit_once('-') else {
        return false;
    };
    !version.is_empty()
        && version.bytes().all(|c| c.is_ascii_digit())
        && words.split('-').all(valid_feature_name)
}

/// The most bytes of a feature name.
const MAX_NAME_BYTES: usize = 64;
/// The most bytes of a valid required version: three `u32` components and two dots.
const MAX_REQUIRED_RDY_BYTES: usize = 32;

/// Whether `v` is a required version: three decimal `u32` components joined by dots, with no
/// leading zero except zero itself. It allocates nothing: the components are counted as they
/// are read.
pub fn valid_required_rdy(v: &str) -> bool {
    let mut count = 0;
    for p in v.split('.') {
        count += 1;
        let valid = !p.is_empty()
            && p.bytes().all(|c| c.is_ascii_digit())
            && (p.len() == 1 || !p.starts_with('0'))
            && p.parse::<u32>().is_ok();
        if count > 3 || !valid {
            return false;
        }
    }
    count == 3
}

impl StoreFeatures {
    /// A manifest of `features`, sorted by name (the caller's are distinct).
    pub fn of(mut features: Vec<StoreFeature>) -> StoreFeatures {
        features.sort_by(|a, b| a.name.cmp(&b.name));
        StoreFeatures {
            manifest_version: MANIFEST_VERSION,
            features,
        }
    }

    /// The manifest's canonical JSON: compact, fields in declaration order.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a manifest always serializes")
    }

    /// `Hash::of` the canonical JSON.
    pub fn hash(&self) -> Hash {
        Hash::of(&self.to_json())
    }

    /// The `FEATURES` text of this manifest: `rdy store features 1`, then the canonical JSON,
    /// each on its own line.
    pub fn to_text(&self) -> String {
        format!(
            "{FEATURES_LINE}\n{}\n",
            String::from_utf8(self.to_json()).expect("JSON is UTF-8")
        )
    }

    /// Whether this manifest names feature `name`.
    pub fn has(&self, name: &str) -> bool {
        self.features.iter().any(|f| f.name == name)
    }

    /// This manifest with `add`'s features that it does not name, sorted by name. It never
    /// removes a feature, and keeps every entry it has as it is.
    pub fn merged(&self, add: &[StoreFeature]) -> StoreFeatures {
        let mut features = self.features.clone();
        for f in add {
            if !features.iter().any(|g| g.name == f.name) {
                features.push(f.clone());
            }
        }
        StoreFeatures {
            manifest_version: self.manifest_version,
            ..StoreFeatures::of(features)
        }
    }

    /// The manifest's minimum rdy (D-4XHPH): the highest `required_rdy` of its `incompatible`
    /// and `read_only_compatible` features, compared as three numbers. A `compatible` feature
    /// never raises it, and a manifest with no such feature has none. It reads each entry's own
    /// version, so a feature this rdy does not know counts too, and it never asks whether this
    /// rdy can open the manifest ([`check_features`] does). An entry whose version is not three
    /// numbers is no valid manifest's: it is skipped.
    pub fn min_rdy(&self) -> Option<RdyVersion> {
        self.features
            .iter()
            .filter(|f| f.class != FeatureClass::Compatible)
            .filter_map(|f| RdyVersion::parse(&f.required_rdy))
            .max()
    }

    /// The minimum rdy that this manifest would have once `add` is merged into it
    /// ([`StoreFeatures::merged`], [`StoreFeatures::min_rdy`]): a take's prospective minimum.
    pub fn merged_min_rdy(&self, add: &StoreFeatures) -> Option<RdyVersion> {
        self.merged(&add.features).min_rdy()
    }

    /// Whether every feature of `self` is in `other`, with the same class and version.
    pub fn is_subset_of(&self, other: &StoreFeatures) -> bool {
        self.manifest_version == other.manifest_version
            && self.features.iter().all(|f| other.features.contains(f))
    }

    /// The manifest's own rules: grammar 1, at most 256 features with valid names and versions,
    /// no repeat, sorted by name, and a known feature in its registered class. It allocates
    /// nothing but the refusal's text.
    pub fn validate(&self) -> Result<(), ManifestError> {
        self.rule().map_err(ManifestError::of)
    }

    /// The first manifest rule this manifest breaks, as its reason ([`StoreFeatures::validate`]).
    /// It allocates nothing.
    fn rule(&self) -> Result<(), &'static str> {
        if self.manifest_version != MANIFEST_VERSION {
            return Err("unsupported manifest version");
        }
        if self.features.len() > MAX_FEATURES {
            return Err("more than 256 features");
        }
        for f in &self.features {
            if !valid_feature_name(&f.name) {
                return Err("invalid feature name");
            }
            if !valid_required_rdy(&f.required_rdy) {
                return Err("invalid required_rdy");
            }
        }
        let fs = &self.features;
        if (0..fs.len()).any(|i| fs[i + 1..].iter().any(|g| g.name == fs[i].name)) {
            return Err("duplicate feature");
        }
        if fs.windows(2).any(|w| w[0].name >= w[1].name) {
            return Err("features are not sorted");
        }
        if fs
            .iter()
            .any(|f| known_class(&f.name).is_some_and(|c| c != f.class))
        {
            return Err("wrong feature class");
        }
        Ok(())
    }

    /// [`StoreFeatures::validate`] for a manifest a batch is to write (a first use's or a take's
    /// merged manifest): its rules, and its canonical JSON within 65,536 bytes, so every reader
    /// of the ref and of `FORMAT` accepts what is written.
    pub fn validate_written(&self) -> Result<(), ManifestError> {
        self.validate()?;
        if self.to_json().len() > MAX_MANIFEST_BYTES {
            return Err(ManifestError::of("manifest exceeds 65536 bytes"));
        }
        Ok(())
    }

    /// [`StoreFeatures::parse`] for a reader whose every allocation is fallible (a dump's or a
    /// sync batch's header). Any JSON text is read by the bounded reader ([`json`]): the whole
    /// text is checked with no allocation, the feature count before any storage grows for it,
    /// and each name and version is taken by fallible growth (`Allocation` when it is refused),
    /// then the manifest's rules. A name or version longer than any valid one is kept as the
    /// empty text, which the rules refuse in its place, so no request grows with the input. The
    /// refusal reasons are the closed manifest reasons, and their texts grow fallibly too.
    pub fn parse_fallible(bytes: &[u8]) -> Result<StoreFeatures, ParseFailure> {
        let refuse = |reason: &str| match ManifestError::try_of(reason) {
            Ok(e) => ParseFailure::Manifest(e),
            Err(a) => a,
        };
        if bytes.len() > MAX_MANIFEST_BYTES {
            return Err(refuse("manifest exceeds 65536 bytes"));
        }
        let invalid = || refuse(INVALID_JSON);
        let b = bytes;
        let top = json::document(b).ok_or_else(invalid)?;
        if b[top] != b'{' {
            return Err(invalid());
        }
        // the last of a repeated key wins; the first unknown key in name order is refused
        let (mut version, mut list) = (None, None);
        let mut unknown: Option<json::Span> = None;
        for (key, value) in json::members(b, top) {
            if json::is(b, key, "manifest_version") {
                version = Some(value);
            } else if json::is(b, key, "features") {
                list = Some(value);
            } else if unknown.is_none_or(|u| json::key_order(b, key, u).is_lt()) {
                unknown = Some(key);
            }
        }
        if let Some(k) = unknown {
            return Err(ParseFailure::Manifest(unknown_field(b, k)?));
        }
        let version = version
            .and_then(|v| json::as_u64(&b[v.0..v.1]))
            .ok_or_else(invalid)?;
        if version != u64::from(MANIFEST_VERSION) {
            return Err(refuse("unsupported manifest version"));
        }
        let list = list.filter(|v| b[v.0] == b'[').ok_or_else(invalid)?;
        let count = json::elements(b, list.0).count();
        if count > MAX_FEATURES {
            return Err(refuse("more than 256 features"));
        }
        let mut features: Vec<StoreFeature> = Vec::new();
        features
            .try_reserve_exact(count)
            .map_err(|_| ParseFailure::Allocation)?;
        for item in json::elements(b, list.0) {
            if b[item.0] != b'{' {
                return Err(invalid());
            }
            let (mut name, mut class, mut required) = (None, None, None);
            let mut unknown: Option<json::Span> = None;
            for (key, value) in json::members(b, item.0) {
                if json::is(b, key, "name") {
                    name = Some(value);
                } else if json::is(b, key, "class") {
                    class = Some(value);
                } else if json::is(b, key, "required_rdy") {
                    required = Some(value);
                } else if unknown.is_none_or(|u| json::key_order(b, key, u).is_lt()) {
                    unknown = Some(key);
                }
            }
            if let Some(k) = unknown {
                return Err(ParseFailure::Manifest(unknown_field(b, k)?));
            }
            // a string value's text, without its quotes
            let text = |v: Option<json::Span>| {
                v.filter(|v| b[v.0] == b'"')
                    .map(|v| (v.0 + 1, v.1 - 1))
                    .ok_or_else(invalid)
            };
            let name = text(name)?;
            let class = text(class)?;
            let class = [
                FeatureClass::Compatible,
                FeatureClass::ReadOnlyCompatible,
                FeatureClass::Incompatible,
            ]
            .into_iter()
            .find(|c| json::is(b, class, c.as_str()))
            .ok_or_else(invalid)?;
            let required = text(required)?;
            features.push(StoreFeature {
                name: json::decode(b, name, MAX_NAME_BYTES).ok_or(ParseFailure::Allocation)?,
                class,
                required_rdy: json::decode(b, required, MAX_REQUIRED_RDY_BYTES)
                    .ok_or(ParseFailure::Allocation)?,
            });
        }
        let m = StoreFeatures {
            manifest_version: MANIFEST_VERSION,
            features,
        };
        m.rule().map_err(refuse)?;
        Ok(m)
    }

    /// Parses and validates a manifest's JSON, as [`StoreFeatures::parse_fallible`] does: the
    /// length is checked before anything is parsed; unknown keys, missing or mistyped fields and
    /// an unknown class are refused. A refused allocation is the allocator's failure, as for any
    /// infallible collection.
    pub fn parse(bytes: &[u8]) -> Result<StoreFeatures, ManifestError> {
        match StoreFeatures::parse_fallible(bytes) {
            Ok(m) => Ok(m),
            Err(ParseFailure::Manifest(e)) => Err(e),
            Err(ParseFailure::Allocation) => {
                std::alloc::handle_alloc_error(std::alloc::Layout::new::<StoreFeature>())
            }
        }
    }
}

/// The refusal of the unknown key `key` (a string's text span in `b`), clipped as [`clip`]
/// clips it: only the clipped text is read, into fallibly grown storage.
fn unknown_field(b: &[u8], key: json::Span) -> Result<ManifestError, ParseFailure> {
    const PREFIX: &str = "unknown field ";
    const ELLIPSIS: char = '\u{2026}';
    let raw = &b[key.0..key.1];
    let kept = || json::chars(raw).take(80);
    let more = json::chars(raw).nth(80).is_some();
    let len = PREFIX.len()
        + kept().map(char::len_utf8).sum::<usize>()
        + if more { ELLIPSIS.len_utf8() } else { 0 };
    let mut text = String::new();
    text.try_reserve_exact(len)
        .map_err(|_| ParseFailure::Allocation)?;
    text.push_str(PREFIX);
    text.extend(kept());
    if more {
        text.push(ELLIPSIS);
    }
    Ok(ManifestError(text))
}

/// A bounded JSON reader. [`document`] checks a whole text with no allocation and the accept set
/// of `serde_json::from_slice`: RFC 8259's grammar, UTF-8, string escapes with no lone
/// surrogate, numbers that fit an `f64`, and at most 127 nested arrays and objects. The walkers
/// then read values by their byte spans; none allocates but [`decode`], which grows fallibly.
mod json {
    use std::cmp::Ordering;

    /// A value's bytes in the text: `[start, end)`; for a string's text, without its quotes.
    pub(super) type Span = (usize, usize);

    /// The most nested arrays and objects, plus one (serde_json's recursion limit).
    const DEPTH: usize = 128;

    fn ws(b: &[u8], mut i: usize) -> usize {
        while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\n' | b'\r') {
            i += 1;
        }
        i
    }

    /// Where the one value of text `b` starts, if `b` is valid JSON: UTF-8, one value and
    /// whitespace around it.
    pub(super) fn document(b: &[u8]) -> Option<usize> {
        std::str::from_utf8(b).ok()?;
        let start = ws(b, 0);
        let end = value(b, start, DEPTH)?;
        (ws(b, end) == b.len()).then_some(start)
    }

    /// The end of the valid value at `i`, with `depth` containers still allowed.
    fn value(b: &[u8], i: usize, depth: usize) -> Option<usize> {
        match *b.get(i)? {
            b'{' => {
                let depth = depth - 1;
                if depth == 0 {
                    return None;
                }
                let mut j = ws(b, i + 1);
                if *b.get(j)? == b'}' {
                    return Some(j + 1);
                }
                loop {
                    j = string(b, j)?;
                    j = ws(b, j);
                    if *b.get(j)? != b':' {
                        return None;
                    }
                    j = value(b, ws(b, j + 1), depth)?;
                    j = ws(b, j);
                    match *b.get(j)? {
                        b',' => j = ws(b, j + 1),
                        b'}' => return Some(j + 1),
                        _ => return None,
                    }
                }
            }
            b'[' => {
                let depth = depth - 1;
                if depth == 0 {
                    return None;
                }
                let mut j = ws(b, i + 1);
                if *b.get(j)? == b']' {
                    return Some(j + 1);
                }
                loop {
                    j = value(b, j, depth)?;
                    j = ws(b, j);
                    match *b.get(j)? {
                        b',' => j = ws(b, j + 1),
                        b']' => return Some(j + 1),
                        _ => return None,
                    }
                }
            }
            b'"' => string(b, i),
            b't' => literal(b, i, b"true"),
            b'f' => literal(b, i, b"false"),
            b'n' => literal(b, i, b"null"),
            b'-' | b'0'..=b'9' => number(b, i),
            _ => None,
        }
    }

    fn literal(b: &[u8], i: usize, word: &[u8]) -> Option<usize> {
        b[i..].starts_with(word).then_some(i + word.len())
    }

    fn digits(b: &[u8], mut i: usize) -> usize {
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        i
    }

    /// The end of the number at `i`: `-? (0 | [1-9][0-9]*) (. [0-9]+)? ([eE] [+-]? [0-9]+)?`,
    /// whose value is a finite `f64`.
    fn number(b: &[u8], i: usize) -> Option<usize> {
        let mut j = i + usize::from(b[i] == b'-');
        match *b.get(j)? {
            b'0' => j += 1,
            b'1'..=b'9' => j = digits(b, j),
            _ => return None,
        }
        if b.get(j) == Some(&b'.') {
            let k = digits(b, j + 1);
            if k == j + 1 {
                return None;
            }
            j = k;
        }
        if matches!(b.get(j), Some(b'e' | b'E')) {
            j += 1;
            if matches!(b.get(j), Some(b'+' | b'-')) {
                j += 1;
            }
            let k = digits(b, j);
            if k == j {
                return None;
            }
            j = k;
        }
        let text = std::str::from_utf8(&b[i..j]).ok()?;
        text.parse::<f64>().ok().filter(|v| v.is_finite())?;
        Some(j)
    }

    fn hex4(b: &[u8], i: usize) -> Option<u16> {
        let h = b.get(i..i + 4)?;
        let text = std::str::from_utf8(h).ok()?;
        if !h.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        u16::from_str_radix(text, 16).ok()
    }

    /// The end of the valid string at `i` (just past its closing quote).
    fn string(b: &[u8], i: usize) -> Option<usize> {
        if *b.get(i)? != b'"' {
            return None;
        }
        let mut j = i + 1;
        loop {
            match *b.get(j)? {
                b'"' => return Some(j + 1),
                b'\\' => match *b.get(j + 1)? {
                    b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => j += 2,
                    b'u' => {
                        let n = hex4(b, j + 2)?;
                        j += 6;
                        match n {
                            0xDC00..=0xDFFF => return None,
                            0xD800..=0xDBFF => {
                                if b.get(j..j + 2)? != b"\\u" {
                                    return None;
                                }
                                if !(0xDC00..=0xDFFF).contains(&hex4(b, j + 2)?) {
                                    return None;
                                }
                                j += 6;
                            }
                            _ => {}
                        }
                    }
                    _ => return None,
                },
                0..=0x1f => return None,
                _ => j += 1,
            }
        }
    }

    /// The members of the valid object at `open` (its `{`): each key's text span and value span.
    pub(super) fn members(b: &[u8], open: usize) -> impl Iterator<Item = (Span, Span)> + '_ {
        let mut i = open + 1;
        std::iter::from_fn(move || {
            let mut j = ws(b, i);
            match *b.get(j)? {
                b'}' => return None,
                b',' => j = ws(b, j + 1),
                _ => {}
            }
            let key_end = string(b, j)?;
            let start = ws(b, ws(b, key_end) + 1);
            let end = value(b, start, usize::MAX)?;
            i = end;
            Some(((j + 1, key_end - 1), (start, end)))
        })
    }

    /// The element spans of the valid array at `open` (its `[`).
    pub(super) fn elements(b: &[u8], open: usize) -> impl Iterator<Item = Span> + '_ {
        let mut i = open + 1;
        std::iter::from_fn(move || {
            let mut j = ws(b, i);
            match *b.get(j)? {
                b']' => return None,
                b',' => j = ws(b, j + 1),
                _ => {}
            }
            let end = value(b, j, usize::MAX)?;
            i = end;
            Some((j, end))
        })
    }

    /// The characters of a valid string's text `raw` (between its quotes), escapes decoded.
    pub(super) fn chars(raw: &[u8]) -> impl Iterator<Item = char> + '_ {
        let mut i = 0;
        std::iter::from_fn(move || {
            let c = *raw.get(i)?;
            if c != b'\\' {
                // the one character at `i` (the text is valid UTF-8): its lead byte's width
                let width = match c {
                    0..=0x7f => 1,
                    0xc0..=0xdf => 2,
                    0xe0..=0xef => 3,
                    _ => 4,
                };
                let one = std::str::from_utf8(raw.get(i..i + width)?).ok()?;
                let ch = one.chars().next()?;
                i += ch.len_utf8();
                return Some(ch);
            }
            let e = *raw.get(i + 1)?;
            i += 2;
            Some(match e {
                b'b' => '\u{8}',
                b'f' => '\u{c}',
                b'n' => '\n',
                b'r' => '\r',
                b't' => '\t',
                b'u' => {
                    let n = u32::from(hex4(raw, i)?);
                    i += 4;
                    if (0xD800..=0xDBFF).contains(&n) {
                        let low = u32::from(hex4(raw, i + 2)?);
                        i += 6;
                        char::from_u32(0x10000 + ((n - 0xD800) << 10) + (low - 0xDC00))?
                    } else {
                        char::from_u32(n)?
                    }
                }
                other => char::from(other),
            })
        })
    }

    /// Whether the string text at `key` is `lit`.
    pub(super) fn is(b: &[u8], key: Span, lit: &str) -> bool {
        chars(&b[key.0..key.1]).eq(lit.chars())
    }

    /// The order of two string texts by their characters (a `String`'s order).
    pub(super) fn key_order(b: &[u8], x: Span, y: Span) -> Ordering {
        chars(&b[x.0..x.1]).cmp(chars(&b[y.0..y.1]))
    }

    /// The decoded string text at `text`, in fallibly grown storage; None when it is refused.
    /// A text of more than `most` bytes is the empty text, with nothing allocated.
    pub(super) fn decode(b: &[u8], text: Span, most: usize) -> Option<String> {
        let raw = &b[text.0..text.1];
        let len: usize = chars(raw).map(char::len_utf8).sum();
        if len > most {
            return Some(String::new());
        }
        let mut s = String::new();
        s.try_reserve_exact(len).ok()?;
        s.extend(chars(raw));
        Some(s)
    }

    /// A number token's value when it is a `u64` (no sign, fraction or exponent, and in range).
    pub(super) fn as_u64(token: &[u8]) -> Option<u64> {
        if token.is_empty() || !token.iter().all(u8::is_ascii_digit) {
            return None;
        }
        token.iter().try_fold(0u64, |n, d| {
            n.checked_mul(10)?.checked_add(u64::from(d - b'0'))
        })
    }
}

/// An rdy version of three numbers, as a manifest entry's `required_rdy` writes it. It orders
/// as three numbers, so `0.10.0` is after `0.9.0`. Its JSON and display form is the dotted text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RdyVersion(pub u32, pub u32, pub u32);

impl RdyVersion {
    /// The version `v` names ([`valid_required_rdy`]); None for any other text.
    pub fn parse(v: &str) -> Option<RdyVersion> {
        if !valid_required_rdy(v) {
            return None;
        }
        let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
        Some(RdyVersion(parts.next()??, parts.next()??, parts.next()??))
    }
}

impl std::fmt::Display for RdyVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)
    }
}

impl Serialize for RdyVersion {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

/// What a manifest lets this rdy do with its store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreAccess {
    ReadWrite,
    ReadOnly,
}

/// The refusal of a store that uses feature `f`, which this rdy does not know.
fn needs(f: &StoreFeature) -> StoreError {
    StoreError::Format {
        message: format!("store feature {} needs rdy {}", f.name, f.required_rdy),
        fix: format!("open the project with rdy {} or later", f.required_rdy),
    }
}

/// What this rdy may do with a store of `features`: an invalid manifest is refused; every known
/// feature permits writes; an unknown compatible one permits writes, an unknown read-only one
/// reads only, and an unknown incompatible one refuses the open. The first unknown incompatible
/// feature by name is the refusal (a valid manifest is sorted by name). It allocates nothing
/// but the refusal's text.
pub fn check_features(features: &StoreFeatures) -> Result<StoreAccess, StoreError> {
    features.validate().map_err(|e| e.store_error())?;
    let mut unknown = features
        .features
        .iter()
        .filter(|f| known_class(&f.name).is_none());
    if let Some(f) = unknown
        .clone()
        .find(|f| f.class == FeatureClass::Incompatible)
    {
        return Err(needs(f));
    }
    if unknown.any(|f| f.class == FeatureClass::ReadOnlyCompatible) {
        return Ok(StoreAccess::ReadOnly);
    }
    Ok(StoreAccess::ReadWrite)
}

/// [`check_features`] for a store this rdy writes: until a read-only open exists, a read-only
/// result is refused with the first unknown read-only feature's required build.
pub fn check_writable(features: &StoreFeatures) -> Result<(), StoreError> {
    match check_features(features)? {
        StoreAccess::ReadWrite => Ok(()),
        StoreAccess::ReadOnly => {
            let f = features
                .features
                .iter()
                .find(|f| {
                    known_class(&f.name).is_none() && f.class == FeatureClass::ReadOnlyCompatible
                })
                .expect("a read-only result has an unknown read-only feature");
            Err(needs(f))
        }
    }
}

/// Why a fallible manifest parse stopped: the manifest's refusal, or a refused allocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParseFailure {
    Manifest(ManifestError),
    Allocation,
}

/// The registered class of feature `name`, if this rdy registers it. Allocates nothing.
fn known_class(name: &str) -> Option<FeatureClass> {
    if REGISTERED_FEATURES.contains(&name)
        && !FORGOTTEN.with(|f| f.borrow().iter().any(|n| n == name))
    {
        return Some(FeatureClass::Incompatible);
    }
    TEST_FEATURES.with(|t| {
        t.borrow()
            .iter()
            .find(|(f, _)| f.name == name)
            .map(|(f, _)| f.class)
    })
}

/// The features a new store and a new holder start with, in their first batch (D-8T7PA,
/// D-1ER84): content-2 identity, deduplicated spans, versioned encodings and snapshot deltas,
/// which every store this rdy creates uses. A legacy load starts with
/// [`legacy_baseline_features`] instead.
pub fn baseline_features() -> StoreFeatures {
    StoreFeatures {
        manifest_version: 1,
        features: vec![
            registered(FEATURE_CONTENT_HASH_V2),
            registered(FEATURE_DEDUP_SPANS),
            registered(FEATURE_OBJECT_ENCODING),
            registered(FEATURE_SNAPSHOT_DELTA),
        ],
    }
}

/// The features a store that predates snapshot deltas is taken to have when nothing records
/// its own: a legacy dump's load, and a store whose log or `FORMAT` names no manifest. They
/// are content-2 identity and versioned encodings; `snapshot_delta` waits for the one upgrade
/// tail or batch (`crate::upgrade::snapshot_delta_step`).
pub fn legacy_baseline_features() -> StoreFeatures {
    StoreFeatures {
        manifest_version: 1,
        features: vec![
            registered(FEATURE_CONTENT_HASH_V2),
            registered(FEATURE_OBJECT_ENCODING),
        ],
    }
}

/// The features [`crate::Store::create`] and [`crate::Store::create_holder`] start with:
/// [`baseline_features`], or [`legacy_baseline_features`] on a thread that writes as the last
/// rdy before snapshot deltas did ([`legacy_writer_for_tests`]).
pub(crate) fn creation_baseline() -> StoreFeatures {
    if legacy_writer() {
        legacy_baseline_features()
    } else if crate::upgrade::registry_lacks_dedup_spans() {
        // a test's own registry without the span step writes as the rdy before it did, so a
        // frozen writer recipe keeps its bytes
        let mut f = baseline_features();
        f.features.retain(|f| f.name != FEATURE_DEDUP_SPANS);
        f
    } else {
        baseline_features()
    }
}

thread_local! {
    /// How many [`LegacyWriter`] guards this thread holds.
    static LEGACY_WRITER: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether this thread holds a [`legacy_writer_for_tests`] guard.
pub(crate) fn legacy_writer() -> bool {
    LEGACY_WRITER.with(|n| n.get() > 0)
}

/// While held, this thread writes as the last rdy before snapshot deltas did
/// ([`legacy_writer_for_tests`]). Guards nest. It stays on the thread that took it.
#[doc(hidden)]
#[must_use]
pub struct LegacyWriter(std::marker::PhantomData<*const ()>);

impl Drop for LegacyWriter {
    fn drop(&mut self) {
        LEGACY_WRITER.with(|n| n.set(n.get().saturating_sub(1)));
    }
}

/// Test hook: until the guard drops, this thread writes histories as the last rdy before
/// snapshot deltas did, so a test can make a legacy source: a new store or holder starts with
/// [`legacy_baseline_features`], a landing writes its full SNAPSHOT and no delta, and this rdy
/// plans no upgrade step (a test's own registry, `crate::upgrade::with_registry_for_tests`,
/// still wins). Every reader, check, load and take is this rdy's own. Another thread sees none
/// of it. No environment, CLI or MCP path reaches it.
#[doc(hidden)]
pub fn legacy_writer_for_tests() -> LegacyWriter {
    LEGACY_WRITER.with(|n| n.set(n.get() + 1));
    LegacyWriter(std::marker::PhantomData)
}

/// The features this rdy registers ([`REGISTERED_FEATURES`]), and the injected test feature
/// while a test holds it.
pub fn registered_features() -> Vec<StoreFeature> {
    let mut out: Vec<StoreFeature> = REGISTERED_FEATURES.iter().map(|n| registered(n)).collect();
    TEST_FEATURES.with(|t| out.extend(t.borrow().iter().map(|(f, _)| f.clone())));
    out
}

/// The features a new object uses: what its first write activates in the batch that writes it.
/// `raw` is the frame's raw kind and `payload` its stored payload (`crate::codec`). A frame of
/// encoding 1 or more uses `object_encoding`; a record that uses a carried shape uses that
/// shape's feature (D-1HDVA):
///
/// - `view_replay`: a CHANGE whose `links.replayed_from` is set;
/// - `assessment`: an ASSESSMENT, or a LANDING whose `assessment` is set;
/// - `plan_tension`: a PLAN with a sealed item of kind Tension or outcome Dismissed, or an answer
///   with act Dismiss, in the frame itself (a whole version's answers, a delta's set answers; no
///   predecessor is folded to find one);
/// - `plan_delta`: any PLAN of encoding 1 or 2 (`crate::codec::PLAN_DELTA_ENCODINGS`), whole or
///   delta;
/// - `neighbor_plan`: any PLAN of encoding 2 (`rdy_model::encoding::PLAN_NEIGHBOR_ENCODING`),
///   whole or delta;
/// - `dispute`: a DISPUTE, a DISPUTE_RESOLUTION, or an ANSWER with act Dispute or
///   ResolveDispute;
/// - `check_request`: a CHECK_REQUEST, a REVIEW with subject Check or verdict Pass, Concern or
///   Fail, or an ANSWER with act AcceptVerdict;
/// - `foreign_copy`: a FOREIGN, any frame in its kind's optional encoding
///   (`crate::codec::OPTIONAL`: a block with a foreign part, a change that embeds one, a
///   delivered or foreign transition, a foreign pair side, an Adopt or KeepPin answer, a foreign
///   assessment part or a `foreign_version` target), or a `repo_link` block, alone or in a
///   change;
/// - `figure_dark`: a `figure` block that sets `dark_blob`, alone or in a change's create or
///   update ([`is_dark_figure`]);
/// - `snapshot_delta`: a SNAPSHOT_DELTA;
/// - `ported_change`: any frame in a port encoding (`crate::codec::PORT_ENCODINGS`): a ported
///   CHANGE (3, or 4 with a foreign part, which also uses `foreign_copy`), or the residue of a
///   removed port (REDACTION_RESIDUE 2, which uses no `foreign_copy` whatever its source).
///
/// A frame that does not split or decode uses nothing here: its own checks refuse it.
pub fn required_features(raw: u8, payload: &[u8]) -> Vec<StoreFeature> {
    let Ok(o) = crate::codec::split(raw, payload) else {
        return vec![];
    };
    // only the kinds whose features follow their value are decoded; a frame that does not
    // decode uses what its encoding and kind alone use
    let typed = matches!(
        o.kind,
        crate::kinds::BLOCK
            | crate::kinds::CHANGE
            | crate::kinds::PLAN
            | crate::kinds::ANSWER
            | crate::kinds::REVIEW
    ) || (o.kind == crate::kinds::LANDING && o.version >= 1);
    let value = typed
        .then(|| crate::decoded_record::DecodedRecord::decode_split(&o).ok())
        .flatten();
    features_of(&o, value.as_ref())
}

/// [`required_features`] of split frame `o` whose typed value is `value` (None when it does not
/// decode, or is not read): the value's rules read it, never the bytes again.
pub(crate) fn features_of(
    o: &crate::codec::ObjectBytes<'_>,
    value: Option<&crate::decoded_record::DecodedRecord>,
) -> Vec<StoreFeature> {
    use crate::decoded_record::DecodedRecord;
    use crate::kinds;
    let mut out: Vec<StoreFeature> = vec![];
    let mut add = |name: &str| {
        if !out.iter().any(|f| f.name == name) {
            out.push(registered(name));
        }
    };
    if o.version >= 1 {
        add(FEATURE_OBJECT_ENCODING);
    }
    // a kind's optional encoding is the foreign copy's alone, by its version
    if o.kind == kinds::FOREIGN || crate::codec::optional(o.kind) == Some(o.version) {
        add(FEATURE_FOREIGN_COPY);
    }
    // a plan delta encoding is the plan delta's, by its version, a whole version-1 plan too
    if crate::codec::is_plan_delta_encoding(o.kind, o.version) {
        add(FEATURE_PLAN_DELTA);
        // grouped neighbor evidence is encoding 2's, with encoding 1's body layout
        if o.version == rdy_model::encoding::PLAN_NEIGHBOR_ENCODING {
            add(FEATURE_NEIGHBOR_PLAN);
        }
    }
    // a port encoding is the port's, by its version; a port with a foreign part needs both
    if crate::codec::is_port_encoding(o.kind, o.version) {
        add(FEATURE_PORTED_CHANGE);
        if o.kind == kinds::CHANGE && o.version == rdy_model::encoding::CHANGE_PORT_FOREIGN_ENCODING
        {
            add(FEATURE_FOREIGN_COPY);
        }
    }
    // a repo_link block, alone or in a change, turns the foreign copy on (D-2WY7Y); a change
    // is read once, and an encoding-0 one has no carried field
    let repo_link = |b: &rdy_model::Block| b.block_type == REPO_LINK_TYPE;
    match value {
        Some(DecodedRecord::Block(b)) if o.kind == kinds::BLOCK => {
            if repo_link(b) {
                add(FEATURE_FOREIGN_COPY);
            }
            if is_dark_figure(b) {
                add(FEATURE_FIGURE_DARK);
            }
        }
        Some(DecodedRecord::Change(c)) if o.kind == kinds::CHANGE => {
            let written = || {
                c.ops.iter().filter_map(|op| match op {
                    rdy_model::Op::Create { block } | rdy_model::Op::Update { block, .. } => {
                        Some(block)
                    }
                    rdy_model::Op::Delete { .. } => None,
                })
            };
            if written().any(repo_link) {
                add(FEATURE_FOREIGN_COPY);
            }
            if written().any(is_dark_figure) {
                add(FEATURE_FIGURE_DARK);
            }
            if o.version >= 1 && c.links.replayed_from.is_some() {
                add(FEATURE_VIEW_REPLAY);
            }
        }
        _ => {}
    }
    match o.kind {
        kinds::LANDING if o.version >= 1 => {
            if matches!(value, Some(DecodedRecord::Landing(l)) if l.assessment.is_some()) {
                add(FEATURE_ASSESSMENT);
            }
        }
        kinds::ASSESSMENT => add(FEATURE_ASSESSMENT),
        kinds::PLAN => {
            use rdy_model::plan::{PlanAct, PlanKind, PlanOutcome};
            // encoding 0 through its frozen reader, encoding 1 through its wire record: this
            // frame only
            if let Some(DecodedRecord::Plan(p)) = value {
                let sealed =
                    p.seal().iter().flat_map(|s| &s.items).any(|i| {
                        i.kind == PlanKind::Tension || i.outcome == PlanOutcome::Dismissed
                    });
                if sealed
                    || p.explicit_answers()
                        .iter()
                        .any(|a| a.act == PlanAct::Dismiss)
                {
                    add(FEATURE_PLAN_TENSION);
                }
            }
        }
        kinds::DISPUTE | kinds::DISPUTE_RESOLUTION => add(FEATURE_DISPUTE),
        kinds::ANSWER => {
            use rdy_model::AnswerAct;
            if let Some(DecodedRecord::Answer(a)) = value {
                match a.act {
                    AnswerAct::Dispute | AnswerAct::ResolveDispute => add(FEATURE_DISPUTE),
                    AnswerAct::AcceptVerdict => add(FEATURE_CHECK_REQUEST),
                    _ => {}
                }
            }
        }
        kinds::CHECK_REQUEST => add(FEATURE_CHECK_REQUEST),
        kinds::SNAPSHOT_DELTA => add(FEATURE_SNAPSHOT_DELTA),
        kinds::REVIEW => {
            use rdy_model::Verdict;
            use rdy_model::review::ReviewSubjectV1;
            // the wire type reads every encoding of the kind (`crate::codec`)
            if matches!(value, Some(DecodedRecord::Review(r)) if
                matches!(r.subject, ReviewSubjectV1::Check { .. })
                    || matches!(r.verdict, Verdict::Pass | Verdict::Concern | Verdict::Fail))
            {
                add(FEATURE_CHECK_REQUEST);
            }
        }
        _ => {}
    }
    TEST_FEATURES.with(|t| {
        out.extend(
            t.borrow()
                .iter()
                .filter(|(_, trigger)| *trigger == o.kind)
                .map(|(f, _)| f.clone()),
        )
    });
    out
}

thread_local! {
    /// The injected test feature of this thread, with the logical kind whose objects use it.
    static TEST_FEATURES: RefCell<Vec<(StoreFeature, u8)>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    static FORGOTTEN: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// While held, this thread reads manifests as an older rdy that does not know some registered
/// features ([`older_reader_for_tests`]).
#[doc(hidden)]
#[must_use]
pub struct OlderReader(());

impl Drop for OlderReader {
    fn drop(&mut self) {
        FORGOTTEN.with(|f| f.borrow_mut().clear());
    }
}

/// Test hook: on this thread, until the guard drops, the open and every manifest check treat
/// the registered features `names` as unknown, as an older rdy does. No environment, CLI or MCP
/// path reaches it.
#[doc(hidden)]
pub fn older_reader_for_tests(names: &[&str]) -> OlderReader {
    FORGOTTEN.with(|f| *f.borrow_mut() = names.iter().map(|n| n.to_string()).collect());
    OlderReader(())
}

/// While held, this thread registers [`TEST_FEATURE`] (required version [`TEST_FEATURE_RDY`]).
#[doc(hidden)]
#[must_use]
pub struct TestFeature(());

impl Drop for TestFeature {
    fn drop(&mut self) {
        TEST_FEATURES.with(|t| t.borrow_mut().clear());
    }
}

/// Test hook: registers [`TEST_FEATURE`] of `class` on this thread, used by every new object of
/// logical kind `trigger`, until the guard drops. No environment, CLI or MCP path reaches it.
#[doc(hidden)]
pub fn inject_test_feature(class: FeatureClass, trigger: u8) -> TestFeature {
    TEST_FEATURES.with(|t| {
        *t.borrow_mut() = vec![(
            StoreFeature {
                name: TEST_FEATURE.into(),
                class,
                required_rdy: TEST_FEATURE_RDY.into(),
            },
            trigger,
        )]
    });
    TestFeature(())
}

/// The store a dump's frames are of: a scalar store format (dump formats 1 to 3) or a feature
/// manifest (dump format 4). JSON writes `{"legacy": 18}` or `{"features": {...}}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum DumpStore {
    Legacy(u32),
    Features(StoreFeatures),
}

impl DumpStore {
    /// Whether a dump file of this store may follow a file of `prev` in one dump chain: the same
    /// scalar store format, or a manifest of the same grammar that holds every feature of
    /// `prev`'s with its class and required version. A chain's manifest only grows, each feature
    /// by its first use (which the file's own log proves); a shrink or a changed feature never
    /// follows.
    pub fn follows(&self, prev: &DumpStore) -> bool {
        match (prev, self) {
            (DumpStore::Legacy(a), DumpStore::Legacy(b)) => a == b,
            (DumpStore::Features(a), DumpStore::Features(b)) => a.is_subset_of(b),
            _ => false,
        }
    }
}

impl std::fmt::Display for DumpStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DumpStore::Legacy(n) => write!(f, "store format {n}"),
            DumpStore::Features(m) => write!(
                f,
                "store features {}",
                String::from_utf8_lossy(&m.to_json())
            ),
        }
    }
}

/// The receipt of a store upgrade (`meta/upgrade`): the manifest hashes before and after, its
/// steps in execution order, the sealed end it started from and the name of its backup.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpgradeReceipt {
    #[serde(with = "crate::transition::hex::one")]
    pub from: Hash,
    #[serde(with = "crate::transition::hex::one")]
    pub to: Hash,
    #[serde(deserialize_with = "bounded_steps")]
    pub steps: Vec<String>,
    pub source_end: Location,
    pub backup: String,
}

impl UpgradeReceipt {
    /// The receipt's canonical JSON.
    pub fn to_json(&self) -> Vec<u8> {
        serde_json::to_vec(self).expect("a receipt always serializes")
    }

    /// Parses and validates a receipt: at most 65,536 bytes, no unknown key, at most 256
    /// distinct steps with feature names, and a backup named
    /// `.store-upgrade-<64 hex>-<64 hex>` in lower case. Err is the refusal's text.
    pub fn parse(bytes: &[u8]) -> Result<UpgradeReceipt, String> {
        if bytes.len() > MAX_RECEIPT_BYTES {
            return Err("upgrade receipt exceeds 65536 bytes".into());
        }
        let r: UpgradeReceipt = serde_json::from_slice(bytes)
            .map_err(|_| "upgrade receipt does not decode".to_string())?;
        r.validate()?;
        Ok(r)
    }

    /// The receipt's own rules (see [`UpgradeReceipt::parse`]).
    pub fn validate(&self) -> Result<(), String> {
        if self.steps.len() > MAX_RECEIPT_STEPS {
            return Err("upgrade receipt has more than 256 steps".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for s in &self.steps {
            if !valid_step_id(s) || !seen.insert(s.as_str()) {
                return Err(format!("upgrade receipt step {} is not valid", clip(s)));
            }
        }
        let hex64 =
            |s: &str| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        let ok = self
            .backup
            .strip_prefix(".store-upgrade-")
            .and_then(|rest| rest.split_once('-'))
            .is_some_and(|(a, b)| hex64(a) && hex64(b));
        if !ok {
            return Err("upgrade receipt names an invalid backup".into());
        }
        Ok(())
    }
}

/// A receipt's steps, counted before storage grows for them: the first
/// `MAX_RECEIPT_STEPS + 1` are kept (so [`UpgradeReceipt::validate`] refuses the count), each
/// later one is read as a string and dropped, so every decode fault is still the decoder's.
fn bounded_steps<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    struct Steps;
    impl<'de> serde::de::Visitor<'de> for Steps {
        type Value = Vec<String>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a list of step names")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(
            self,
            mut seq: A,
        ) -> Result<Vec<String>, A::Error> {
            let mut steps = Vec::new();
            while steps.len() <= MAX_RECEIPT_STEPS {
                match seq.next_element::<String>()? {
                    Some(s) => steps.push(s),
                    None => return Ok(steps),
                }
            }
            while seq.next_element::<Text>()?.is_some() {}
            Ok(steps)
        }
    }
    /// A string, read and dropped.
    struct Text;
    impl<'de> Deserialize<'de> for Text {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Text, D::Error> {
            struct V;
            impl serde::de::Visitor<'_> for V {
                type Value = Text;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a step name")
                }
                fn visit_str<E: serde::de::Error>(self, _: &str) -> Result<Text, E> {
                    Ok(Text)
                }
            }
            d.deserialize_str(V)
        }
    }
    d.deserialize_seq(Steps)
}

/// The fix for a refusal with no store format to go by.
const RE_CREATE: &str = "re-create it with this rdy";

/// The in-place move of a project across a store format change (final ruling 1, worded by
/// final-round1 ruling 2), in order. `found` is the store format the project has now: the rdy
/// that wrote the store may have no `rdy dump` (0.2.0 and earlier), so the fix names a release
/// that has one and reads that format.
pub fn move_with_dump(found: &str) -> String {
    format!(
        "close every session on this project; with rdy 0.3.0 or a later rdy that reads store \
         format {found}, run rdy dump --out <file>, then rdy serve --stop; move .rdy/store aside; \
         then run rdy load <file> . with this rdy"
    )
}

/// The fix text for a store of scalar format `found` (dl2, a closed rule): a scalar format from
/// `FIRST_DUMP_STORE_FORMAT` to `LAST_SCALAR_STORE_FORMAT` moves with dump and load, a later one
/// opens only with the build that wrote it, and an earlier one is re-created.
pub fn fix_for(found: u32) -> String {
    if found > LAST_SCALAR_STORE_FORMAT {
        "open the project with the rdy build that wrote it".into()
    } else if found >= FIRST_DUMP_STORE_FORMAT {
        "dump with the rdy that wrote this store, then load into a directory with no store".into()
    } else {
        RE_CREATE.into()
    }
}

/// The refusal of a store of scalar format `n` at `store_dir` (dl2): `store format {n} predates
/// feature-based stores` for 10 to 18, `store format {n} is not supported` past 18, and the
/// other-build refusal before 10.
pub fn scalar_refusal(store_dir: &Path, n: u32) -> StoreError {
    let message = if n > LAST_SCALAR_STORE_FORMAT {
        format!("store format {n} is not supported")
    } else if n >= FIRST_DUMP_STORE_FORMAT {
        format!("store format {n} predates feature-based stores")
    } else {
        return other_format(store_dir, &format!("has store format {n}"), RE_CREATE);
    };
    StoreError::Format {
        message,
        fix: fix_for(n),
    }
}

/// The one refusal for a store this binary does not open, with the fix the caller chooses:
/// `what` says how the store at `store_dir` tells it was written by another build.
pub(crate) fn other_format(store_dir: &Path, what: &str, fix: &str) -> StoreError {
    StoreError::Format {
        message: format!(
            "this store was written by a different rdy build: {} {what}, and this rdy uses \
             feature-based stores",
            store_dir.display()
        ),
        fix: fix.into(),
    }
}

/// The refusal for a store with no format to go by (the fix is to re-create it).
pub(crate) fn other_build(store_dir: &Path, what: &str) -> StoreError {
    other_format(store_dir, what, RE_CREATE)
}

/// The refusal for a store path where there is nothing: `rdy init` creates a store, and opening
/// never does.
pub(crate) fn no_store(store_dir: &Path) -> StoreError {
    StoreError::Format {
        message: format!(
            "there is no store at {}: rdy init creates one and opening never does, and this rdy \
             uses feature-based stores",
            store_dir.display()
        ),
        fix: RE_CREATE.into(),
    }
}

/// The refusal of a log whose features its `FORMAT` file does not list.
pub(crate) fn unmirrored(store_dir: &Path) -> StoreError {
    other_format(
        store_dir,
        "has store features its FORMAT file does not list",
        "restore FORMAT from backup, or re-create it with this rdy",
    )
}

/// The most bytes of a `FEATURES` file: its first line and a manifest of the largest size. A
/// `FORMAT` file has the same bound.
const MAX_FORMAT_FILE_BYTES: u64 = (FEATURES_LINE.len() + 1 + MAX_MANIFEST_BYTES + 1) as u64;

/// Parses `FORMAT` text: Ok for a feature store (`store_format 19`). Err is the refusal (a
/// scalar store, or text that is no `FORMAT` file); `path` and `store_dir` name the file and its
/// store in the texts.
fn parse_format(text: &str, path: &Path, store_dir: &Path) -> Result<(), StoreError> {
    let unreadable = |reason: &str| StoreError::Format {
        message: format!(
            "the store's FORMAT file at {} is unreadable: {reason}",
            path.display()
        ),
        fix: "restore FORMAT from backup, or re-create it with this rdy".into(),
    };
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    if first != SCALAR_LINE {
        return Err(unreadable(&format!(
            "the first line is not {SCALAR_LINE:?}"
        )));
    }
    let mut store_format = None;
    for line in rest.lines() {
        let number = line
            .split_once(' ')
            .and_then(|(key, n)| decode_u32(n.as_bytes()).map(|n| (key, n)));
        match number {
            Some(("store_format", n)) => store_format = Some(n),
            Some(_) => {}
            None => {
                return Err(unreadable(&format!(
                    "bad line {line:?}: expected `<key> <number>`"
                )));
            }
        }
    }
    match store_format {
        Some(FEATURE_STORE_FORMAT) => Ok(()),
        Some(n) => Err(scalar_refusal(store_dir, n)),
        None => Err(other_build(
            store_dir,
            "has a FORMAT file with no store_format line",
        )),
    }
}

/// Parses `FEATURES` text (None: the file is missing). Every fault is the invalid-manifest
/// refusal: a missing file, a first line that is not `rdy store features 1` (`unsupported
/// manifest version` for another grammar number), or JSON that is not one valid manifest line.
fn parse_features(text: Option<&str>) -> Result<StoreFeatures, StoreError> {
    let invalid = |reason: &str| ManifestError::of(reason).store_error();
    let Some(text) = text else {
        return Err(invalid(INVALID_JSON));
    };
    let (first, rest) = text.split_once('\n').unwrap_or((text, ""));
    if first != FEATURES_LINE {
        return Err(
            match first.strip_prefix(FEATURES_WORDS).map(str::as_bytes) {
                Some(n) if decode_u32(n).is_some() => invalid("unsupported manifest version"),
                _ => invalid(INVALID_JSON),
            },
        );
    }
    let Some(json) = rest.strip_suffix('\n').filter(|j| !j.contains('\n')) else {
        return Err(invalid(INVALID_JSON));
    };
    StoreFeatures::parse(json.as_bytes()).map_err(|e| e.store_error())
}

/// The text of `<store_dir>/<name>`: None if the file does not exist. A file longer than a
/// manifest can make is refused before it is read; `utf8` is the refusal of bytes that are not
/// UTF-8.
fn read_bounded(
    store_dir: &Path,
    name: &str,
    utf8: impl FnOnce(&Path) -> StoreError,
) -> Result<Option<String>, StoreError> {
    let path = store_dir.join(name);
    let too_long = || ManifestError::of("manifest exceeds 65536 bytes").store_error();
    let len = match std::fs::metadata(&path) {
        Ok(m) => m.len(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if len > MAX_FORMAT_FILE_BYTES {
        return Err(too_long());
    }
    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if bytes.len() as u64 > MAX_FORMAT_FILE_BYTES {
        return Err(too_long());
    }
    String::from_utf8(bytes).map(Some).map_err(|_| utf8(&path))
}

/// Reads the store's features from `<store_dir>/FORMAT` and `<store_dir>/FEATURES`: None if
/// `FORMAT` does not exist. A scalar store's `FORMAT`, a `FORMAT` that is no `FORMAT` file, and a
/// `FEATURES` that is missing or not a valid manifest are refused; a file longer than a manifest
/// can make is refused before it is read.
pub fn read_format_file(store_dir: &Path) -> Result<Option<StoreFeatures>, StoreError> {
    let Some(text) = read_bounded(store_dir, FORMAT_FILE, |path| StoreError::Format {
        message: format!(
            "the store's FORMAT file at {} is unreadable: it is not UTF-8 text",
            path.display()
        ),
        fix: "restore FORMAT from backup, or re-create it with this rdy".into(),
    })?
    else {
        return Ok(None);
    };
    parse_format(&text, &store_dir.join(FORMAT_FILE), store_dir)?;
    let features = read_bounded(store_dir, FEATURES_FILE, |_| {
        ManifestError::of(INVALID_JSON).store_error()
    })?;
    parse_features(features.as_deref()).map(Some)
}

/// Writes the store's features durably: `<store_dir>/FEATURES` as the mirror of `features`,
/// then `<store_dir>/FORMAT`, each by rename. So a crash between the two leaves the new manifest
/// beside a `FORMAT` of the same bytes (a feature store's `FORMAT` never changes), or, for a new
/// store, no `FORMAT` (no open accepts it).
pub fn write_format_file(store_dir: &Path, features: &StoreFeatures) -> Result<(), StoreError> {
    fsutil::write_durable(
        &store_dir.join(FEATURES_FILE),
        features.to_text().as_bytes(),
    )?;
    fsutil::write_durable(&store_dir.join(FORMAT_FILE), format_file_text().as_bytes())?;
    Ok(())
}

/// The manifest a `meta/store_features` value holds; an invalid one is the manifest refusal.
pub fn decode_features(value: &[u8]) -> Result<StoreFeatures, StoreError> {
    StoreFeatures::parse(value).map_err(|e| e.store_error())
}

pub fn encode_u32(n: u32) -> Vec<u8> {
    n.to_string().into_bytes()
}

/// Strict ASCII decimal: digits only, no sign, no whitespace.
pub fn decode_u32(b: &[u8]) -> Option<u32> {
    if b.is_empty() || !b.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(b).ok()?.parse().ok()
}
