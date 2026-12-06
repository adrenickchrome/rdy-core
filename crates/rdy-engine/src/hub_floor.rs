//! The hub's floor (D-NS20R): the store features that a hub repo's core can read, taken from the
//! state reply of the same step. A push or publish upload that needs a feature outside it stops
//! before its first put: nothing is sent and no sync ref changes.
//!
//! Each state step of a push, pull or publish also records the floor for its remote in a private
//! file, `.rdy/run/hub-floor/<remote>.json`, replaced whole (D-EJ93S). The file is a cache outside
//! the store: absent, unreadable or of another URL than the remote's, the floor is not known yet
//! and the next state step writes it again. `rdy status` and the write warning read it; the check
//! before the first put never does.
//!
//! At write time (D-NS20R), a write whose new records need a capability feature ([`feature_kind`])
//! that a recorded floor does not know warns `W_HUB_FLOOR` and runs. No feature has an older
//! encoding yet, so no floor changes what rdy writes.

use crate::config_levels::{ConfigSnapshot, ProjectFile, user_file_from_env};
use crate::error::{E_STORE_FORMAT, HUB_FLOOR_FIX, HUB_FLOOR_MESSAGE, RdyError, hub_floor_warning};
use crate::hub_config::{HubConfig, RemoteMode, is_remote_name};
use crate::hub_publish_wire::PublishState;
use crate::{ReadState, rfc3339_now};
use rdy_schema::Issue;
use rdy_store::format::{self, FeatureClass, StoreFeatures, required_rdy};
use rdy_store::redaction::StoredFrame;
use rdy_store::segment::Location;
use rdy_store::{StoreError, fsutil, kinds, pio};
use semver::Version;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

/// The floor records' directory, under a project's `.rdy`.
const FLOOR_DIR: [&str; 2] = ["run", "hub-floor"];
/// The most bytes of a floor record that is read: a state reply is far smaller.
const MAX_FLOOR_BYTES: u64 = 1 << 20;

/// How a write treats a hub floor that lacks a feature (D-NS20R "Feature kinds").
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureKind {
    /// An older encoding holds the same content: under a floor, rdy writes that encoding.
    Encoding,
    /// No older form: the write runs, and its reply warns `W_HUB_FLOOR`.
    Capability,
}

/// Each registered incompatible feature's kind, in name order. A new feature adds its row, with
/// the kind its decision states.
const FEATURE_KINDS: [(&str, FeatureKind); 17] = {
    use FeatureKind::Capability;
    [
        (format::FEATURE_ASSESSMENT, Capability),
        (format::FEATURE_CHECK_REQUEST, Capability),
        (format::FEATURE_CONTENT_HASH_V2, Capability),
        (format::FEATURE_DEDUP_SPANS, Capability),
        (format::FEATURE_DISPUTE, Capability),
        (format::FEATURE_FIGURE_DARK, Capability),
        (format::FEATURE_FOREIGN_COPY, Capability),
        (format::FEATURE_HUB_CANON, Capability),
        (format::FEATURE_NEIGHBOR_PLAN, Capability),
        (format::FEATURE_OBJECT_ENCODING, Capability),
        (format::FEATURE_PARTIAL_HISTORY, Capability),
        (format::FEATURE_PLAN_DELTA, Capability),
        (format::FEATURE_PLAN_TENSION, Capability),
        (format::FEATURE_PORTED_CHANGE, Capability),
        (format::FEATURE_SNAPSHOT_DELTA, Capability),
        (format::FEATURE_SYNC_STATE, Capability),
        (format::FEATURE_VIEW_REPLAY, Capability),
    ]
};

/// The kind of feature `name`. A name with no row has no older form that this rdy can write, so
/// it is a capability.
pub fn feature_kind(name: &str) -> FeatureKind {
    FEATURE_KINDS
        .iter()
        .find(|(row, _)| *row == name)
        .map_or(FeatureKind::Capability, |(_, kind)| *kind)
}

/// What the hub's core knows: its `rdy`, and the features it lists or, without a list, every
/// feature whose `required_rdy` is at or below that `rdy`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Floor {
    rdy: Version,
    known: FloorKnown,
}

/// Where a [`Floor`]'s known features come from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FloorKnown {
    /// The state reply's `core_features`.
    Listed(BTreeSet<String>),
    /// No list: each feature's `required_rdy` against the hub's `rdy`.
    FromRdy,
}

impl Floor {
    /// The floor that a hub core at `rdy` gives with `known`.
    pub fn new(rdy: Version, known: FloorKnown) -> Floor {
        Floor { rdy, known }
    }

    /// The floor of a checked state reply; None when its `rdy` is not a version (the state
    /// check refuses such a reply first).
    pub fn of(state: &PublishState) -> Option<Floor> {
        let rdy = Version::parse(&state.rdy).ok()?;
        let known = match &state.core_features {
            Some(list) => FloorKnown::Listed(list.iter().cloned().collect()),
            None => FloorKnown::FromRdy,
        };
        Some(Floor { rdy, known })
    }

    /// The hub core's `rdy`.
    pub fn rdy(&self) -> &Version {
        &self.rdy
    }

    /// Whether the hub's core knows `feature`.
    pub fn knows(&self, feature: &str) -> bool {
        match &self.known {
            FloorKnown::Listed(names) => names.contains(feature),
            FloorKnown::FromRdy => {
                Version::parse(required_rdy(feature)).is_ok_and(|need| need <= self.rdy)
            }
        }
    }
}

/// The features of `features` that a reader must know (D-4XHPH, as `min_rdy` counts them): the
/// `incompatible` and `read_only_compatible` ones, by name.
pub fn push_needs(features: &StoreFeatures) -> BTreeSet<String> {
    features
        .features
        .iter()
        .filter(|f| f.class != FeatureClass::Compatible)
        .map(|f| f.name.clone())
        .collect()
}

/// E_STORE_FORMAT for the first of `needs`, in name order, that `floor` does not know; `repo`
/// is the hub repo's name.
pub fn check_push(floor: &Floor, needs: &BTreeSet<String>, repo: &str) -> Result<(), RdyError> {
    let Some(feature) = needs.iter().find(|n| !floor.knows(n)) else {
        return Ok(());
    };
    Err(RdyError::new(
        E_STORE_FORMAT,
        HUB_FLOOR_MESSAGE
            .replace("<name>", repo)
            .replace("<hub rdy>", &floor.rdy.to_string())
            .replace("<feature>", feature)
            .replace("<required_rdy>", required_rdy(feature)),
        HUB_FLOOR_FIX,
    ))
}

/// A floor record's file.
#[derive(Serialize, Deserialize)]
struct FloorFile {
    rdy: String,
    core_features: Option<Vec<String>>,
    at: String,
    /// The remote's URL at the state step; a record of an earlier rdy has none.
    #[serde(default)]
    url: Option<String>,
}

/// The record of remote `remote` under `rdy_dir`; None for a name that is not a remote name,
/// which could name another path.
fn floor_path(rdy_dir: &Path, remote: &str) -> Option<PathBuf> {
    is_remote_name(remote).then(|| {
        rdy_dir
            .join(FLOOR_DIR[0])
            .join(FLOOR_DIR[1])
            .join(format!("{remote}.json"))
    })
}

/// Records `floor` as that of remote `remote` at `url`, as of now, in a private file under the
/// project's `rdy_dir`, replaced whole. Nothing is written into the store.
pub fn record(rdy_dir: &Path, remote: &str, url: &str, floor: &Floor) -> io::Result<()> {
    let Some(path) = floor_path(rdy_dir, remote) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a remote name",
        ));
    };
    let mut dir = rdy_dir.to_path_buf();
    for name in FLOOR_DIR {
        dir.push(name);
        match pio::create_private_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let file = FloorFile {
        rdy: floor.rdy.to_string(),
        core_features: match &floor.known {
            FloorKnown::Listed(names) => Some(names.iter().cloned().collect()),
            FloorKnown::FromRdy => None,
        },
        at: rfc3339_now(),
        url: Some(url.to_string()),
    };
    fsutil::write_private_durable(&path, &serde_json::to_vec(&file)?)
}

/// The floor recorded for remote `remote` at `url` under `rdy_dir`; None when the record is
/// absent or unreadable, or names no URL or another one.
pub fn read(rdy_dir: &Path, remote: &str, url: &str) -> Option<Floor> {
    let path = floor_path(rdy_dir, remote)?;
    let file = pio::open_no_follow(OpenOptions::new().read(true), &path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FLOOR_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_FLOOR_BYTES {
        return None;
    }
    let file: FloorFile = serde_json::from_slice(&bytes).ok()?;
    if file.url.as_deref() != Some(url) {
        return None;
    }
    let known = match file.core_features {
        Some(list) => FloorKnown::Listed(list.into_iter().collect()),
        None => FloorKnown::FromRdy,
    };
    Some(Floor::new(Version::parse(&file.rdy).ok()?, known))
}

/// Records the floor of the state reply `state` for remote `remote` at `url` of the project at
/// `project`. The record is a cache, so a failed write changes nothing about the exchange.
pub(crate) fn record_state(project: &Path, remote: &str, url: &str, state: &PublishState) {
    if let Some(floor) = Floor::of(state) {
        let _ = record(&project.join(".rdy"), remote, url, &floor);
    }
}

/// `W_HUB_FLOOR` for the write whose records the log of `state` gained from `from`: of the hub
/// remotes of the project at `project` whose recorded floor does not know a capability feature
/// those records need, the one with the lowest hub `rdy` (then name), with the first such feature
/// by name. The write has run, so nothing here fails: settings that do not load, or records that
/// cannot be read, give no warning.
pub(crate) fn write_warning(state: &ReadState, from: Location, project: &Path) -> Option<Issue> {
    let rdy_dir = project.join(".rdy");
    // a project that never recorded a floor pays no read of its settings or its log
    if !rdy_dir.join(FLOOR_DIR[0]).join(FLOOR_DIR[1]).is_dir() {
        return None;
    }
    let settings = HubConfig::load(Some(project), user_file_from_env().as_deref()).ok()?;
    let floors: Vec<(&str, Floor)> = settings
        .remotes()
        .iter()
        .filter_map(|r| Some((r.name.as_str(), read(&rdy_dir, &r.name, r.url.as_str())?)))
        .collect();
    if floors.is_empty() {
        return None;
    }
    let needs = capability_needs(state, from).ok()?;
    floors
        .iter()
        .filter_map(|(remote, floor)| {
            let feature = needs.iter().find(|n| !floor.knows(n))?;
            Some((&floor.rdy, *remote, feature))
        })
        .min_by_key(|&(rdy, remote, _)| (rdy, remote))
        .map(|(rdy, remote, feature)| hub_floor_warning(remote, &rdy.to_string(), feature))
}

/// The capability features that the records of the log of `state` from `from` need, by name. A
/// ref update or a batch marker is no record that a push carries.
fn capability_needs(state: &ReadState, from: Location) -> Result<BTreeSet<String>, StoreError> {
    let mut needs = BTreeSet::new();
    state
        .reader()
        .for_each_record_from(from, state.seq(), |_, frame, _| {
            if let StoredFrame::Present { kind, payload, .. } = frame
                && !matches!(
                    rdy_store::codec::logical_kind(kind),
                    kinds::REF_UPDATE | kinds::BATCH_COMMIT
                )
            {
                let used = StoreFeatures::of(format::required_features(kind, payload));
                needs.extend(
                    push_needs(&used)
                        .into_iter()
                        .filter(|n| feature_kind(n) == FeatureKind::Capability),
                );
            }
            Ok(())
        })?;
    Ok(needs)
}

/// One remote's row of `rdy status`'s `hub_floors`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FloorRow {
    pub remote: String,
    pub rdy: String,
    /// `listed` or `from_rdy`: where the floor's known features come from.
    pub known: &'static str,
    /// The project's activated store features that the floor does not know, by name.
    pub above: Vec<String>,
}

/// A row for each share remote of the project at `project` (settings with the user config
/// `user_file`) that has a floor record of its current URL, against the store features of `state`. A status never
/// fails here: settings that do not load, or features that cannot be read, give no row.
pub fn status_rows(state: &ReadState, project: &Path, user_file: Option<&Path>) -> Vec<FloorRow> {
    status_rows_from(state, project, user_file, &ProjectFile::read(project))
}

/// [`status_rows`] over `config`, the read of the project's `.rdy.yaml` the caller made.
pub fn status_rows_from(
    state: &ReadState,
    project: &Path,
    user_file: Option<&Path>,
    config: &ProjectFile,
) -> Vec<FloorRow> {
    status_rows_snapshot(
        state,
        &ConfigSnapshot::with_project_file(project, user_file, config),
    )
}

/// [`status_rows`] over `snapshot`, one read of each settings file.
pub fn status_rows_snapshot(state: &ReadState, snapshot: &ConfigSnapshot) -> Vec<FloorRow> {
    let project = snapshot.project();
    let Ok(settings) = HubConfig::load_snapshot(snapshot) else {
        return Vec::new();
    };
    let Some(features) = state
        .reader()
        .get_ref(format::REF_STORE_FEATURES)
        .ok()
        .flatten()
        .and_then(|v| format::decode_features(&v).ok())
    else {
        return Vec::new();
    };
    let rdy_dir = project.join(".rdy");
    let mut rows = Vec::new();
    for remote in settings.remotes() {
        if remote.mode != RemoteMode::Share {
            continue;
        }
        let Some(floor) = read(&rdy_dir, &remote.name, remote.url.as_str()) else {
            continue;
        };
        let above: BTreeSet<&str> = features
            .features
            .iter()
            .map(|f| f.name.as_str())
            .filter(|n| !floor.knows(n))
            .collect();
        rows.push(FloorRow {
            remote: remote.name.clone(),
            rdy: floor.rdy.to_string(),
            known: match floor.known {
                FloorKnown::Listed(_) => "listed",
                FloorKnown::FromRdy => "from_rdy",
            },
            above: above.into_iter().map(String::from).collect(),
        });
    }
    rows
}

/// [`check_push`] with the floor of `state` and the needs of `features`. A state whose `rdy` is
/// not a version gives no floor and stops here as a protocol error.
pub(crate) fn check_state_push(
    state: &PublishState,
    features: &StoreFeatures,
    repo: &str,
) -> Result<(), RdyError> {
    let Some(floor) = Floor::of(state) else {
        return Err(crate::error::upstream_protocol());
    };
    check_push(&floor, &push_needs(features), repo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rdy_store::format::{FEATURE_NEIGHBOR_PLAN, REGISTERED_FEATURES, StoreFeature};

    fn feature(name: &str, class: FeatureClass, required_rdy: &str) -> StoreFeature {
        StoreFeature {
            name: name.into(),
            class,
            required_rdy: required_rdy.into(),
        }
    }

    /// D-NS20R "Feature kinds": every registered feature has its row, so a new one cannot ship
    /// without stating its kind. None has an older encoding that holds its content.
    #[test]
    fn r66011_every_registered_feature_has_a_kind() {
        let rows: Vec<&str> = FEATURE_KINDS.iter().map(|(name, _)| *name).collect();
        assert_eq!(
            rows, REGISTERED_FEATURES,
            "one row per feature, in name order"
        );
        for name in REGISTERED_FEATURES {
            assert_eq!(feature_kind(name), FeatureKind::Capability, "{name}");
        }
    }

    /// Only the classes `min_rdy` counts are needs; the first unknown need in name order stops.
    #[test]
    fn r6508_the_floor_checks_needs_in_name_order() {
        let features = StoreFeatures::of(vec![
            feature("blob_chunks", FeatureClass::Compatible, "9.0.0"),
            feature("dedup_spans", FeatureClass::Incompatible, "0.59.0"),
            feature(FEATURE_NEIGHBOR_PLAN, FeatureClass::Incompatible, "0.61.0"),
        ]);
        let needs = push_needs(&features);
        assert_eq!(
            needs.iter().map(String::as_str).collect::<Vec<_>>(),
            ["dedup_spans", "neighbor_plan"]
        );
        let at = |v: &str| Version::parse(v).unwrap();
        let none = Floor::new(at("0.64.0"), FloorKnown::Listed(BTreeSet::new()));
        let x = check_push(&none, &needs, "acme/docs").unwrap_err();
        assert_eq!(
            (x.code, x.message.as_str(), x.fix.as_str()),
            (
                E_STORE_FORMAT,
                "hub repo acme/docs runs rdy 0.64.0, which does not know store feature \
                 dedup_spans (rdy 0.59.0)",
                HUB_FLOOR_FIX
            )
        );
        let old = Floor::new(at("0.60.0"), FloorKnown::FromRdy);
        assert!(old.knows("dedup_spans") && !old.knows(FEATURE_NEIGHBOR_PLAN));
        let x = check_push(&old, &needs, "acme/docs").unwrap_err();
        assert!(x.message.ends_with("neighbor_plan (rdy 0.61.0)"), "{x:?}");
        assert!(check_push(&Floor::new(at("0.61.0"), FloorKnown::FromRdy), &needs, "r").is_ok());
        let listed = FloorKnown::Listed(needs.clone());
        assert!(check_push(&Floor::new(at("0.1.0"), listed), &needs, "r").is_ok());
    }
}
