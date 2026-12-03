//! The hub's floor (D-NS20R): the store features that a hub repo's core can read, taken from the
//! state reply of the same step. A push or publish upload that needs a feature outside it stops
//! before its first put: nothing is sent and no sync ref changes.

use crate::error::{E_STORE_FORMAT, HUB_FLOOR_FIX, HUB_FLOOR_MESSAGE, RdyError};
use crate::hub_publish_wire::PublishState;
use rdy_store::format::{FeatureClass, StoreFeatures, required_rdy};
use semver::Version;
use std::collections::BTreeSet;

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
