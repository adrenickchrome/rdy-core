//! The hub's floor (D-NS20R): the store features that a hub repo's core can read, taken from the
//! state reply of the same step. A push or publish upload that needs a feature outside it stops
//! before its first put: nothing is sent and no sync ref changes.
//!
//! Each state step of a push, pull or publish also records the floor for its remote in a private
//! file, `.rdy/run/hub-floor/<remote>.json`, replaced whole (D-EJ93S). The file is a cache outside
//! the store: absent or unreadable, the floor is not known yet and the next state step writes it
//! again. `rdy status` reads it; the check before the first put never does.

use crate::error::{E_STORE_FORMAT, HUB_FLOOR_FIX, HUB_FLOOR_MESSAGE, RdyError};
use crate::hub_config::{HubConfig, RemoteMode, is_remote_name};
use crate::hub_publish_wire::PublishState;
use crate::{ReadState, rfc3339_now};
use rdy_store::format::{self, FeatureClass, StoreFeatures, required_rdy};
use rdy_store::{fsutil, pio};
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

/// Records `floor` as remote `remote`'s, as of now, in a private file under the project's
/// `rdy_dir`, replaced whole. Nothing is written into the store.
pub fn record(rdy_dir: &Path, remote: &str, floor: &Floor) -> io::Result<()> {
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
    };
    fsutil::write_private_durable(&path, &serde_json::to_vec(&file)?)
}

/// The floor recorded for remote `remote` under `rdy_dir`; None when the record is absent or
/// unreadable.
pub fn read(rdy_dir: &Path, remote: &str) -> Option<Floor> {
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
    let known = match file.core_features {
        Some(list) => FloorKnown::Listed(list.into_iter().collect()),
        None => FloorKnown::FromRdy,
    };
    Some(Floor::new(Version::parse(&file.rdy).ok()?, known))
}

/// Records the floor of the state reply `state` for remote `remote` of the project at `project`.
/// The record is a cache, so a failed write changes nothing about the exchange.
pub(crate) fn record_state(project: &Path, remote: &str, state: &PublishState) {
    if let Some(floor) = Floor::of(state) {
        let _ = record(&project.join(".rdy"), remote, &floor);
    }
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
/// `user_file`) that has a floor record, against the store features of `state`. A status never
/// fails here: settings that do not load, or features that cannot be read, give no row.
pub fn status_rows(state: &ReadState, project: &Path, user_file: Option<&Path>) -> Vec<FloorRow> {
    let Ok(settings) = HubConfig::load(Some(project), user_file) else {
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
        let Some(floor) = read(&rdy_dir, &remote.name) else {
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
    use rdy_store::format::{FEATURE_NEIGHBOR_PLAN, StoreFeature};

    fn feature(name: &str, class: FeatureClass, required_rdy: &str) -> StoreFeature {
        StoreFeature {
            name: name.into(),
            class,
            required_rdy: required_rdy.into(),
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
