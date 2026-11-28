//! ok1, ok4: the complete fixture sets of the written wire formats (D-69AY3: "every later rdy
//! reads every dump format that rdy has released"; D-WWAK7: each object records its encoding
//! version, and feature compatibility replaces the format number; D-F0904). Each set holds dump
//! format 4 and sync batch format 2 of a feature store of manifest grammar 1. The stem names the
//! set; it is no store format number. Write a set once: never rewrite it, and never regenerate it
//! to fix a later reader.
//!
//! - `v4-f1-e0` and `v2-f1-e0` (ok1): no feature, every kind's latest encoding 0. They follow the
//!   `(3, 18)` set (`io_dump_fixture_s18`), built by the shared builders' store format 18 stages.
//! - `v4-f1-e1` and `v2-f1-e1` (ok4): object encoding 1. CHANGE, LANDING and REDACTION_RESIDUE
//!   are encoding 1, and kinds 25 to 28 are new at encoding 1. The project holds a load of the
//!   released `(3, 18)` chain, so its old changes, landings and residues stay encoding 0; the
//!   carried records follow (`chain_fixture`, the e1 sequence). Every manifest holds the seven
//!   registered features, each through its first use.
//!
//! The members of each set are built by the shared builders through their stage selector of
//! that time (`chain_fixture::project_chain_current`, `holder_chain_current`; the standalone
//! builders are shared):
//!
//! - `-chain-full`, `-chain-1` and `-chain-2` are a full dump and two increments of one project,
//!   and the bare stem its standalone full fixture;
//! - `-holder-chain-*` and `-holder` are the same for a holder;
//! - the `.rdysync` member is one sync batch, the history of one holder tag, exported from the
//!   standalone holder.
//!
//! Every expect file pins what a load of its files must give, as the `(3, 18)` set pins it, and
//! the formats the set holds (`chain_fixture::current_formats`): the dump and sync formats, the
//! feature manifest a new store writes and the latest-encoding map. A load of a dump of the
//! current format appends no batch of its own. A future dump format, newly registered feature or
//! new latest encoding needs a new complete set in its own task;
//! [`ok1_written_wire_format_has_a_complete_fixture_set`] refuses a written format without one.
use crate::io_dump_fixture_s15::{
    RELEASED, RELEASED_CHAINS, first_start_logs_moves, fixture, without_moves,
};
use crate::io_dump_fixture_s18 as s18;
use crate::io_sync_fixture::{SYNC_TAG, stream_facts, sync_fixture, take_split};
use rdy_engine::Rdy;
use rdy_engine::stream_check::check_batch;
use rdy_model::Hash;
use rdy_qa::chain_fixture;
use rdy_qa::every_kind;
use rdy_store::dump::{
    DUMP_FORMAT, DumpBatch, DumpItem, DumpReader, DumpStore, DumpWriter, ENCODED_DROPPED_LEN,
    Frame, READS, rec,
};
use rdy_store::format::{
    FEATURE_SNAPSHOT_DELTA, REF_STORE_FEATURES, StoreFeatures, baseline_features,
    registered_features,
};
use rdy_store::kinds;
use rdy_store::kinds::RefUpdate;
use rdy_store::object_refs::ObjectKey;
use rdy_store::redaction::StoredFrame;
use rdy_store::segment::Location;
use rdy_store::sync_stream::STREAM_FORMAT;
use rdy_store::sync_stream::{StreamReader, StreamRecord};
use serde_json::{Value, json};
use std::io::BufReader;
use std::path::{Path, PathBuf};

const FULL: &str = "v4-f1-e0.rdydump";
const FULL_EXPECT: &str = "v4-f1-e0.expect.json";
const CHAIN_FULL: &str = "v4-f1-e0-chain-full.rdydump";
const CHAIN_1: &str = "v4-f1-e0-chain-1.rdydump";
const CHAIN_2: &str = "v4-f1-e0-chain-2.rdydump";
const CHAIN_EXPECT: &str = "v4-f1-e0-chain.expect.json";
const HOLDER: &str = "v4-f1-e0-holder.rdydump";
const HOLDER_EXPECT: &str = "v4-f1-e0-holder.expect.json";
const HOLDER_CHAIN_FULL: &str = "v4-f1-e0-holder-chain-full.rdydump";
const HOLDER_CHAIN_1: &str = "v4-f1-e0-holder-chain-1.rdydump";
const HOLDER_CHAIN_2: &str = "v4-f1-e0-holder-chain-2.rdydump";
const HOLDER_CHAIN_EXPECT: &str = "v4-f1-e0-holder-chain.expect.json";
const SYNC: &str = "v2-f1-e0.rdysync";
const SYNC_EXPECT: &str = "v2-f1-e0.expect.json";

/// Each dump member of the set `v4-f1-e0` and its blake3, set when it was written. A change here
/// needs a founder decision.
const MEMBERS: [(&str, &str); 12] = [
    (
        FULL,
        "98eae17a8266e141d81020985c5bd0e98b715fd73f04e01515227ac3bb80db38",
    ),
    (
        FULL_EXPECT,
        "76f66f75d566582ba3aad326a4494b43a635ddcee8cf95ba5be1f84090d59d02",
    ),
    (
        CHAIN_FULL,
        "7f23c524d0280e02100c61f66faf7631d0548f61b39166b77cb6400de14a2f2a",
    ),
    (
        CHAIN_1,
        "5b70a0ff2026dc669e0527f5cfd81284777eee7f30c671c6ffdadb8cfee5e339",
    ),
    (
        CHAIN_2,
        "0fbf09ec74745d52f8c0c948a866248616f6667184574f0bc8b30caec9bd76f8",
    ),
    (
        CHAIN_EXPECT,
        "1498668a30224e7ceb4e0c8ab4e79a2e7b74f785162e848688041742283375da",
    ),
    (
        HOLDER,
        "dbd9823bac8e2031afc9631285b8887f72d2e144d7823e8c9bf33ac2e3558565",
    ),
    (
        HOLDER_EXPECT,
        "9501975b36034f0a3da5d77b309f326c5d51fb871fe99b6065c9d0c98f173257",
    ),
    (
        HOLDER_CHAIN_FULL,
        "1f4f83c314d09cccd59474539c68f9147bb279940601d69c43f17ffcca6fad48",
    ),
    (
        HOLDER_CHAIN_1,
        "065b2827b5a7140929f40ccc9f74ad487b9bce2c098322ce5209f6c2e66b18f2",
    ),
    (
        HOLDER_CHAIN_2,
        "9dbd39c463411c5194f0461611dec57c14c7fb32cb44fc44ada8510e66e47172",
    ),
    (
        HOLDER_CHAIN_EXPECT,
        "5d9a15291ca62b211347d82997e939c3e40b9cd893c66e1914d379f64cf0b670",
    ),
];

/// The sync members of the set and their blake3, set when they were written.
const SYNC_MEMBERS: [(&str, &str); 2] = [
    (
        SYNC,
        "bd76ed879f89470f01b0c96734a5b43c8a4a41848f6184713edc279e7f568077",
    ),
    (
        SYNC_EXPECT,
        "41c739398eff4112f85e8b86bfd324110a4d8e9d97280dcdcaee62164156989c",
    ),
];

const E1_FULL: &str = "v4-f1-e1.rdydump";
const E1_FULL_EXPECT: &str = "v4-f1-e1.expect.json";
const E1_CHAIN_FULL: &str = "v4-f1-e1-chain-full.rdydump";
const E1_CHAIN_1: &str = "v4-f1-e1-chain-1.rdydump";
const E1_CHAIN_2: &str = "v4-f1-e1-chain-2.rdydump";
const E1_CHAIN_EXPECT: &str = "v4-f1-e1-chain.expect.json";
const E1_HOLDER: &str = "v4-f1-e1-holder.rdydump";
const E1_HOLDER_EXPECT: &str = "v4-f1-e1-holder.expect.json";
const E1_HOLDER_CHAIN_FULL: &str = "v4-f1-e1-holder-chain-full.rdydump";
const E1_HOLDER_CHAIN_1: &str = "v4-f1-e1-holder-chain-1.rdydump";
const E1_HOLDER_CHAIN_2: &str = "v4-f1-e1-holder-chain-2.rdydump";
const E1_HOLDER_CHAIN_EXPECT: &str = "v4-f1-e1-holder-chain.expect.json";
const E1_SYNC: &str = "v2-f1-e1.rdysync";
const E1_SYNC_EXPECT: &str = "v2-f1-e1.expect.json";

/// Each dump member of the set `v4-f1-e1` and its blake3, set when it was written. A change here
/// needs a founder decision.
const E1_MEMBERS: [(&str, &str); 12] = [
    (
        E1_FULL,
        "35b141c49c82442ea87a3b2919796f277e91779ffd1f1fc1471bd40547d7fea0",
    ),
    (
        E1_FULL_EXPECT,
        "26dd1b3eac47340d062b8293d29012f433de440c40d646b535c03b4f20795082",
    ),
    (
        E1_CHAIN_FULL,
        "06db66330e29cdba3949e567a2584d56d1d1a5b0936596c63bf98765bd8ddd4a",
    ),
    (
        E1_CHAIN_1,
        "ccff46dc7689f9f6fb500cb7604ff71a732249c600785b18bb66085e28a7ff92",
    ),
    (
        E1_CHAIN_2,
        "0747507dc2cedd59a5f7bb326addd1f97c5e7368bf7a87e79c687c306ebdf1dd",
    ),
    (
        E1_CHAIN_EXPECT,
        "18cf578e614d05705ff66e51fe84ad7ce5d39cd6251c3a1244746c43a728838a",
    ),
    (
        E1_HOLDER,
        "4e6001ad4f964b71009736244700b9b7f906b3b3531037c7e72268a6e0889842",
    ),
    (
        E1_HOLDER_EXPECT,
        "21663e97caff9a1230e52a2a19d7ba73660bda44d32f19ec27317348e74b0a30",
    ),
    (
        E1_HOLDER_CHAIN_FULL,
        "ded080d6d9ce7d1b9d64ee4bb331dd924f61a1ed2140335daa131c52330a2d12",
    ),
    (
        E1_HOLDER_CHAIN_1,
        "49a98826eb8c1bb79f02301ce1430526a6f4e012dba10c26673f2280c76bd6cf",
    ),
    (
        E1_HOLDER_CHAIN_2,
        "fe9739ea5b0d378f5112f48857be3fd55cd46ae0b56c0e6cc513f8593020a9c2",
    ),
    (
        E1_HOLDER_CHAIN_EXPECT,
        "00847ad6d0dc7baa07147e1cd5efc43240012eb338e3e6174ad2010a0060da1f",
    ),
];

/// The sync members of the set `v2-f1-e1` and their blake3, set when they were written.
const E1_SYNC_MEMBERS: [(&str, &str); 2] = [
    (
        E1_SYNC,
        "7e6d2097cead2408ec60a99add09e4138dcbf729b6eff1b25c36b19c76334ddc",
    ),
    (
        E1_SYNC_EXPECT,
        "8c5369c80a9be4d8da3c6d6e8e7457a7ab35da89616964480efbd167dae6fd70",
    ),
];

/// The names of a complete set's members, and the holder tag its sync batch carries.
struct Names {
    full: &'static str,
    full_expect: &'static str,
    chain: [&'static str; 3],
    chain_expect: &'static str,
    holder: &'static str,
    holder_expect: &'static str,
    holder_chain: [&'static str; 3],
    holder_chain_expect: &'static str,
    sync: &'static str,
    sync_expect: &'static str,
    sync_tag: &'static str,
}

impl Names {
    fn expects(&self) -> [&'static str; 4] {
        [
            self.full_expect,
            self.chain_expect,
            self.holder_expect,
            self.holder_chain_expect,
        ]
    }
}

const E0: Names = Names {
    full: FULL,
    full_expect: FULL_EXPECT,
    chain: [CHAIN_FULL, CHAIN_1, CHAIN_2],
    chain_expect: CHAIN_EXPECT,
    holder: HOLDER,
    holder_expect: HOLDER_EXPECT,
    holder_chain: [HOLDER_CHAIN_FULL, HOLDER_CHAIN_1, HOLDER_CHAIN_2],
    holder_chain_expect: HOLDER_CHAIN_EXPECT,
    sync: SYNC,
    sync_expect: SYNC_EXPECT,
    sync_tag: SYNC_TAG,
};

const E1: Names = Names {
    full: E1_FULL,
    full_expect: E1_FULL_EXPECT,
    chain: [E1_CHAIN_FULL, E1_CHAIN_1, E1_CHAIN_2],
    chain_expect: E1_CHAIN_EXPECT,
    holder: E1_HOLDER,
    holder_expect: E1_HOLDER_EXPECT,
    holder_chain: [E1_HOLDER_CHAIN_FULL, E1_HOLDER_CHAIN_1, E1_HOLDER_CHAIN_2],
    holder_chain_expect: E1_HOLDER_CHAIN_EXPECT,
    sync: E1_SYNC,
    sync_expect: E1_SYNC_EXPECT,
    sync_tag: chain_fixture::E1_TAGS[2],
};

/// A complete fixture set of a written wire format: its names, its dump members and its sync
/// members with their blake3.
struct FeatureSet {
    names: &'static Names,
    dump: &'static [(&'static str, &'static str)],
    sync: &'static [(&'static str, &'static str)],
}

/// The registered complete sets, oldest first. A set, once registered, never leaves this list.
const SETS: [FeatureSet; 2] = [
    FeatureSet {
        names: &E0,
        dump: &MEMBERS,
        sync: &SYNC_MEMBERS,
    },
    FeatureSet {
        names: &E1,
        dump: &E1_MEMBERS,
        sync: &E1_SYNC_MEMBERS,
    },
];

/// The dump members of every registered set and every per-feature first-use fixture: the on-disk
/// inventory of `ha17_` adds them to the released pairs' members.
pub(crate) fn dump_members() -> Vec<&'static str> {
    SETS.iter()
        .flat_map(|s| s.dump.iter().map(|(n, _)| *n))
        .chain(first_use_members())
        .collect()
}

fn read_expect(name: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(fixture(name)).unwrap()).unwrap()
}

fn read_sync_expect(n: &Names) -> Value {
    serde_json::from_str(&std::fs::read_to_string(sync_fixture(n.sync_expect)).unwrap()).unwrap()
}

/// The current wire formats have a complete registered set, every member of it on disk with its
/// pinned blake3 (`ha17_` and `ok1_` both ask).
pub(crate) fn assert_written_set_is_registered() {
    let now = complete_set_formats(&chain_fixture::current_formats());
    let set = SETS
        .iter()
        .find(|s| {
            fixture(s.names.full_expect).exists()
                && read_expect(s.names.full_expect)["formats"] == now
        })
        .unwrap_or_else(|| {
            panic!(
                "the written formats {now} have no complete fixture set: freeze one in this task"
            )
        });
    assert_eq!(
        set.dump.len(),
        12,
        "a project and a holder, full and chained"
    );
    assert_eq!(set.sync.len(), 2, "a sync batch and its expect file");
    for (name, digest) in set.dump {
        let bytes = std::fs::read(fixture(name)).unwrap();
        assert_eq!(Hash::of(&bytes).to_string(), *digest, "{name}");
    }
    for (name, digest) in set.sync {
        let bytes = std::fs::read(sync_fixture(name)).unwrap();
        assert_eq!(Hash::of(&bytes).to_string(), *digest, "{name}");
    }
}

/// Writes `bytes` to a new member `p`; refuses when `p` exists.
fn write_new(p: &Path, bytes: &[u8]) {
    s18::write_new(p, bytes);
}

/// The expect file of the chain `files`, as the `(3, 18)` set writes it, with the formats.
fn chain_expect(
    files: &[PathBuf],
    names: [&str; 3],
    c: &chain_fixture::Chain,
    scratch: &Path,
    holder: bool,
) -> Value {
    let mut v = s18::chain_expect(files, names, c, scratch, holder);
    v["formats"] = chain_fixture::current_formats();
    v
}

/// The expect file of a standalone full fixture, as the `(3, 18)` set writes it, with the
/// formats.
fn standalone_expect(
    file: &Path,
    name: &str,
    built_from: &str,
    stop: &str,
    scratch: &Path,
    holder: bool,
) -> Value {
    let mut v = s18::standalone_expect(file, name, built_from, stop, scratch, holder);
    v["formats"] = chain_fixture::current_formats();
    v
}

/// Fixture members by file name: `(name, bytes)`.
type Members = Vec<(&'static str, Vec<u8>)>;

/// Builds the fourteen members of the set named `n` in memory from the shared builders' current
/// stages; scratch stores go under `scratch`. The dump members first, then the sync members.
fn build_members(n: &Names, scratch: &Path) -> (Members, Members) {
    let mut out: Vec<(&str, Vec<u8>)> = vec![];

    let c = chain_fixture::project_chain_current();
    let s = chain_fixture::project_standalone(&c);
    let d = scratch.join("project");
    std::fs::create_dir_all(&d).unwrap();
    let expect = chain_expect(&c.files(), n.chain, &c, &d, false);
    for (name, p) in n.chain.into_iter().zip(c.files()) {
        out.push((name, std::fs::read(p).unwrap()));
    }
    out.push((n.chain_expect, s18::pretty(&expect)));
    let expect = standalone_expect(&s.dump, n.full, &c.missing_stop, &s.stop, &d, false);
    out.push((n.full, std::fs::read(&s.dump).unwrap()));
    out.push((n.full_expect, s18::pretty(&expect)));

    let (hc, ups) = chain_fixture::holder_chain_current();
    let hs = chain_fixture::holder_standalone(&hc, &ups);
    let d = scratch.join("holder");
    std::fs::create_dir_all(&d).unwrap();
    let expect = chain_expect(&hc.files(), n.holder_chain, &hc, &d, true);
    for (name, p) in n.holder_chain.into_iter().zip(hc.files()) {
        out.push((name, std::fs::read(p).unwrap()));
    }
    out.push((n.holder_chain_expect, s18::pretty(&expect)));
    let expect = standalone_expect(&hs.dump, n.holder, &hc.missing_stop, &hs.stop, &d, true);
    out.push((n.holder, std::fs::read(&hs.dump).unwrap()));
    out.push((n.holder_expect, s18::pretty(&expect)));

    // the sync batch: the tag's history, exported from the standalone holder
    let bytes = export_sync_tag(&hs.root, n.sync_tag);
    let (h, _, taken) = take_split(&bytes, &scratch.join("sync"));
    h.close().unwrap();
    let expect = json!({
        "formats": chain_fixture::current_formats(),
        "tag": n.sync_tag,
        "stream": stream_facts(&bytes),
        "taken": taken,
    });
    let sync = vec![(n.sync, bytes), (n.sync_expect, s18::pretty(&expect))];
    (out, sync)
}

/// The sync batch of `tag`'s history, exported by this rdy from the holder at `root`.
fn export_sync_tag(root: &Path, tag: &str) -> Vec<u8> {
    let held = Rdy::open_holder(root).unwrap();
    let t = held
        .store()
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, ..)| n == tag)
        .unwrap()
        .1;
    let bytes = every_kind::export_tag(&held, t);
    held.close().unwrap();
    bytes
}

/// The latest encoding of each kind that object encoding 1 moved or added: every other kind's
/// is 0.
const E1_ENCODINGS: [u8; 7] = [
    kinds::CHANGE,
    kinds::LANDING,
    kinds::REDACTION_RESIDUE,
    kinds::ASSESSMENT,
    kinds::DISPUTE,
    kinds::DISPUTE_RESOLUTION,
    kinds::CHECK_REQUEST,
];

/// The latest-encoding map of the e1 set.
fn e1_encodings() -> Value {
    let m: serde_json::Map<String, Value> = rdy_store::dump::current_frame_kinds()
        .iter()
        .map(|k| (k.to_string(), json!(u16::from(E1_ENCODINGS.contains(k)))))
        .collect();
    json!(m)
}

/// A registered first-use feature that a later task froze in a fixture of its own, not in a
/// complete set: its dump members with their blake3 and its native store fixture. Its dump's
/// manifest holds the feature, through first use, with its class and minimum rdy. A feature
/// that only a ref activates and that no dump pair freezes (`sync_state`) is frozen by its sync
/// members instead: their first expect file records the receiver's manifest after the take.
struct FirstUse {
    name: &'static str,
    dump: &'static [(&'static str, &'static str)],
    /// Its sync members with their blake3: none for a feature frozen with a dump pair alone.
    sync: &'static [(&'static str, &'static str)],
    /// Its native store fixture's expect file: none for a feature its sync members freeze.
    native: Option<&'static str>,
    /// Whether a new store writes the feature from its first batch (`baseline_features`): its
    /// expect files then name the written formats, and the complete sets pin the written formats
    /// less it ([`complete_set_formats`]).
    baseline: bool,
}

/// The per-feature first-use fixtures, oldest first. One, once registered, never leaves this
/// list. `foreign_copy` (repo links, registered by Task 3) is frozen by Task 33 ("Freeze the
/// released-format compatibility matrix"): the dump pair `v4-f1-e1-foreign-copy` and the native
/// store `store/foreign-copy-1`, whose own tests are `rpl33_` in the release and store areas.
/// `figure_dark` (D-MKSFF, README from rdy Task 2): the dump pair `v4-f1-e1-figure-dark` and the
/// native store `store/figure-dark-1`, whose own tests are `rfr2_` in the release and store areas.
/// `snapshot_delta` (D-918YB, SD1 Task 6), the first feature a new store writes from its first
/// batch that a complete set does not hold: the dump pair `v4-f1-e1-snapshot-delta`, the sync pair
/// `v2-f1-e1-snapshot-delta` and the native store `store/snapshot-delta-1`, whose own tests are
/// `sdl6_` in the store area. `hub_canon` (D-DZDB7, Sync client A Task 1b), a holder's first
/// move activates it: the dump pair `v4-f1-e1-hub-canon` and the native holder
/// `store/hub-canon-1`, whose own tests are `scc1_` in the store area. `sync_state` (D-3RSCW,
/// Sync client A Task 2), a project's first `meta/sync/` ref activates it: the format-4 sync
/// pairs `sync4-canon-history` and `sync4-view-history`, whose fetch activates it in the
/// receiver; their own tests are `scc2_` in the store area. `ported_change` (D-RHYNQ, D-PKC71,
/// hub ports Task 5), the first port or the residue of one activates it: the dump pair
/// `v4-f1-e1-ported-change` and the native store `store/ported-change-1`, whose own tests are
/// `hpt5_` in the release area. `dedup_spans` (D-1ER84), the second feature a new store writes
/// from its first batch that a complete set does not hold: the dump pair `v4-f1-dedup-spans`
/// and the native store `store/dedup-spans-1` with its span map, whose own tests are `r5902_` in
/// the io area. `plan_delta` (D-3PNRK), any PLAN of encoding 1 activates it: the dump pair
/// `v4-f1-reduction`, the dump chain `v4-f1-reduction-chain`, the sync pair `sync4-reduction`
/// and the native store `store/reduction-1`, whose own tests are `r5906_` in the io and release
/// areas. `partial_history` (D-GGTYA, D-4PV25), the canon state of format 5 lists it: the sync
/// pair `sync5-canon-state`, the state of the frozen `sync4-canon-history` root, whose own tests
/// are `r59017_` in the sync areas, and the native store `store/partial-history-1`, the store
/// that took it, whose own tests are `r59018_` in the io area. Its expect file's `receiver_features` is the state stream's
/// header manifest, the manifest a receiver is expected to hold after its take; it is expected
/// only until the take of a canon state checks it.
const FIRST_USE: &[FirstUse] = &[
    FirstUse {
        name: "foreign_copy",
        dump: &[
            (
                "v4-f1-e1-foreign-copy.rdydump",
                "6aca7c40fefdff88db530fdbce96355f38e068c85e65ba4e8e627b9977a78bbf",
            ),
            (
                "v4-f1-e1-foreign-copy.expect.json",
                "1d74a9af451d64935717c941b16fb656888f740ff655bb6a681ef00b0b72afd3",
            ),
        ],
        sync: &[],
        native: Some("fixtures/store/foreign-copy-1/expect.json"),
        baseline: false,
    },
    FirstUse {
        name: "figure_dark",
        dump: &[
            (
                "v4-f1-e1-figure-dark.rdydump",
                "a64524b4ae80f73235ae9b06b773b0e15cfe4ca34be859b81bdeb33474969aa0",
            ),
            (
                "v4-f1-e1-figure-dark.expect.json",
                "de7494771ae5abb3ee975a270b222d0e22b63eff45077bba96fc7ceb9f50f7ba",
            ),
        ],
        sync: &[],
        native: Some("fixtures/store/figure-dark-1/expect.json"),
        baseline: false,
    },
    FirstUse {
        name: "snapshot_delta",
        dump: &[
            (
                "v4-f1-e1-snapshot-delta.rdydump",
                "f92ef939bd0054285f7ac442390afc64b2ea753a0944301c8785d8d615fe3ceb",
            ),
            (
                "v4-f1-e1-snapshot-delta.expect.json",
                "917e36512b6a05848dbf36cb12066da12c632c0e43bfca21fd9a394885ed0a36",
            ),
        ],
        sync: &[
            (
                "v2-f1-e1-snapshot-delta.rdysync",
                "c6b332bcfba05ba97676bf76911bac1598ea3030e3dad15b06b123a8c2f1fa4c",
            ),
            (
                "v2-f1-e1-snapshot-delta.expect.json",
                "8aaa56853f67f2b25db4f2174097602c38cef0e7291c98ba9d68735dcab28e3c",
            ),
        ],
        native: Some("fixtures/store/snapshot-delta-1/expect.json"),
        baseline: true,
    },
    FirstUse {
        name: "hub_canon",
        dump: &[
            (
                "v4-f1-e1-hub-canon.rdydump",
                "69c214a9813fb5e1b1f0ac13da4a440df158e28f67b0d4c6312fc93d34e6e9ec",
            ),
            (
                "v4-f1-e1-hub-canon.expect.json",
                "2d81d696b42558566a9d8619cb79caa57cdb36a2e7d33078e77cd13d92b9967c",
            ),
        ],
        sync: &[],
        native: Some("fixtures/store/hub-canon-1/expect.json"),
        baseline: false,
    },
    FirstUse {
        name: "ported_change",
        dump: &[
            (
                "v4-f1-e1-ported-change.rdydump",
                "4dc15e868554e8d8b6dc486cacbdcd8865493576f9f25bc433b1e543a3513b7e",
            ),
            (
                "v4-f1-e1-ported-change.expect.json",
                "c292102672ba4c9ed2417b26dcef23a0677863da15e170e26352163d3f22cc54",
            ),
        ],
        sync: &[],
        native: Some("fixtures/store/ported-change-1/expect.json"),
        baseline: false,
    },
    FirstUse {
        name: "sync_state",
        dump: &[],
        sync: &[
            (
                "sync4-canon-history.expect.json",
                "19bd7fd90178c3883d3d9cd018577877a7aaa6eadfb6d1da99355a9693574e5c",
            ),
            (
                "sync4-canon-history.bin",
                "8d51365e1d9bd84bf9c00526e672d401298d0128cdf3590d1c09f50eb5f746e4",
            ),
            (
                "sync4-view-history.expect.json",
                "3c4a8147ee8439998f41895ed2905165f7f3461dac089e8069b7e7dfa326eff4",
            ),
            (
                "sync4-view-history.bin",
                "0abb9333ec131aa4f87c78e0a549322d053c49048c0c7ab15dd309ec96f7dace",
            ),
        ],
        native: None,
        baseline: false,
    },
    FirstUse {
        name: "dedup_spans",
        dump: &[
            (
                "v4-f1-dedup-spans.rdydump",
                "25ca2264bb1dfaab5f795818d751e33ed5072a8c26b712b0a36739d99cfe19cf",
            ),
            (
                "v4-f1-dedup-spans.expect.json",
                "cf7643c1e2ad43fbbfcb03c28e25295b816c55842e8abad33b7ce2aaebb50440",
            ),
        ],
        sync: &[],
        native: Some("fixtures/store/dedup-spans-1/expect.json"),
        baseline: true,
    },
    FirstUse {
        name: "plan_delta",
        dump: &[
            (
                "v4-f1-reduction.rdydump",
                "f28b47c0aa917a437595414764d28c63da0555b7c5b48a1f3bbf27a2dc7a7f5e",
            ),
            (
                "v4-f1-reduction.expect.json",
                "a9f8cb83c0cf518679f0ad2d1dbef4fbb16d39669f73dc72587393ede0c45e39",
            ),
            (
                "v4-f1-reduction-chain-full.rdydump",
                "df6e09b996a596d872c0182a3473774ce982536a05153e8228ccecfd4f5d899c",
            ),
            (
                "v4-f1-reduction-chain-1.rdydump",
                "c6af8dfeeaf50d172551a22812d372bb7c0cc044642253918fa70ceb87cc78af",
            ),
            (
                "v4-f1-reduction-chain-2.rdydump",
                "6738a89812341f7a45c8c3b1fe825ef4ef0ce3bca7ae3b91628c1182af897cfd",
            ),
            (
                "v4-f1-reduction-chain.expect.json",
                "c8c3e52e9affa20779591bac9b1eb1497002b60152e6f7eff688efcc80adbe8c",
            ),
        ],
        sync: &[
            (
                "sync4-reduction.bin",
                "88826bbea0c7eba4df575915fec0b4cebd19ee840fdedfa1306a1e7712983b07",
            ),
            (
                "sync4-reduction.expect.json",
                "2d796533cf09c0faede758f5b41dfd6e3c49467953cb0f3d5ac72e1b1295c8ea",
            ),
        ],
        native: Some("fixtures/store/reduction-1/expect.json"),
        baseline: false,
    },
    FirstUse {
        name: "partial_history",
        dump: &[],
        sync: &[
            (
                "sync5-canon-state.expect.json",
                "4ab5dea998333f1ae3426497d7c055ecc097dbca19dc632691a0e7f07831784c",
            ),
            (
                "sync5-canon-state.bin",
                "bdd142ebcf05c1d9ad83303718f45bf199f545cffa4f60caf961c654f8d5b8af",
            ),
        ],
        native: Some("fixtures/store/partial-history-1/expect.json"),
        baseline: false,
    },
    FirstUse {
        name: "neighbor_plan",
        dump: &[
            (
                "v4-f1-neighbor-plan.rdydump",
                "afc959fb5638dce10a18dc2075db30095c329fe23ec82f7d4ce917d7ae188a04",
            ),
            (
                "v4-f1-neighbor-plan.expect.json",
                "2b020310cc89fc6c47830741dcaa50687a12e64f51bd8418bae748e3be2fb52b",
            ),
        ],
        sync: &[],
        native: Some("fixtures/store/neighbor-plan-1/expect.json"),
        baseline: false,
    },
];

/// The written formats `now` as the baseline first-use fixture at position `at` of
/// [`FIRST_USE`] recorded them: `now` less each later baseline feature, which a new store
/// started writing after that fixture was frozen. The registry is append-only, so each frozen
/// expect file keeps the baseline of its own time.
fn first_use_formats(now: &Value, at: usize) -> Value {
    let mut v = now.clone();
    let features = v["features"]["features"].as_array_mut().unwrap();
    features.retain(|f| {
        !FIRST_USE[at + 1..]
            .iter()
            .any(|u| u.baseline && f["name"] == json!(u.name))
    });
    v
}

/// The formats the complete sets pin for the written formats `now`: `now` less each
/// [`FIRST_USE`] feature a new store writes from its first batch. Each of those is frozen in
/// its own first-use members, whose expect files name `now` itself.
pub(crate) fn complete_set_formats(now: &Value) -> Value {
    let mut v = now.clone();
    let features = v["features"]["features"].as_array_mut().unwrap();
    features.retain(|f| {
        !FIRST_USE
            .iter()
            .any(|u| u.baseline && f["name"] == json!(u.name))
    });
    v
}

/// The dump members of every per-feature first-use fixture.
fn first_use_members() -> Vec<&'static str> {
    FIRST_USE
        .iter()
        .flat_map(|f| f.dump.iter().map(|(n, _)| *n))
        .collect()
}

/// The manifest of a store that has used every registered feature that a complete set covers:
/// every registered feature less the per-feature [`FIRST_USE`] ones. Each of those is checked
/// here as every other feature is checked by its set: registered, out of what a new store writes,
/// its members on disk with their pinned blake3, its dump manifest holding it through first use,
/// and its native store fixture recording the same manifest. With the complete set's manifest,
/// the per-feature manifests cover every registered feature.
fn all_features() -> StoreFeatures {
    let registered = registered_features();
    let mut covered: Vec<String> = vec![];
    for (at, f) in FIRST_USE.iter().enumerate() {
        let reg = registered
            .iter()
            .find(|r| r.name == f.name)
            .unwrap_or_else(|| panic!("{}: a first-use feature is registered", f.name));
        // a feature a new store writes is frozen here only when it says so: its members then
        // name the written formats
        assert_eq!(
            baseline_features()
                .features
                .iter()
                .any(|b| b.name == f.name),
            f.baseline,
            "{}: a new store writes it, so a complete set or its own baseline members cover it",
            f.name
        );
        for (name, digest) in f.dump {
            let bytes = std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(Hash::of(&bytes).to_string(), *digest, "{name}");
        }
        for (name, digest) in f.sync {
            let bytes = std::fs::read(sync_fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"));
            assert_eq!(Hash::of(&bytes).to_string(), *digest, "{name}");
        }
        if f.baseline {
            let now = first_use_formats(&chain_fixture::current_formats(), at);
            for (name, _) in f.dump.iter().filter(|(n, _)| n.ends_with(".expect.json")) {
                assert_eq!(read_expect(name)["formats"], now, "{name}");
            }
            for (name, _) in f.sync.iter().filter(|(n, _)| n.ends_with(".expect.json")) {
                let v: Value =
                    serde_json::from_str(&std::fs::read_to_string(sync_fixture(name)).unwrap())
                        .unwrap();
                assert_eq!(v["formats"], now, "{name}");
            }
        }
        let (dump, manifest) = match f.dump.iter().find(|(n, _)| n.ends_with(".rdydump")) {
            Some((dump, _)) => (
                *dump,
                s18::file_facts(dump, &fixture(dump))["store_format"]["features"].clone(),
            ),
            None => {
                let (name, _) = f
                    .sync
                    .iter()
                    .find(|(n, _)| n.ends_with(".expect.json"))
                    .expect("a sync-frozen feature has a sync expect file");
                let v: Value =
                    serde_json::from_str(&std::fs::read_to_string(sync_fixture(name)).unwrap())
                        .unwrap();
                (*name, v["receiver_features"].clone())
            }
        };
        let features = manifest["features"].as_array().unwrap();
        assert!(
            features.contains(&serde_json::to_value(reg).unwrap()),
            "{dump}: its manifest holds {} as registered",
            f.name
        );
        if let Some(path) = f.native {
            let native: Value = serde_json::from_str(
                &std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join(path)).unwrap(),
            )
            .unwrap();
            // a feature only a sync pair freezes records the receiver's expected manifest,
            // which the store that took it holds with the features its own writer adds
            if f.dump.is_empty() {
                let held = native["store"]["manifest"]["features"].as_array().unwrap();
                for g in features {
                    assert!(held.contains(g), "{path}: its manifest holds {g}");
                }
            } else {
                assert_eq!(native["store"]["manifest"], manifest, "{path}");
            }
        }
        for g in features {
            let name = g["name"].as_str().unwrap().to_string();
            assert!(
                registered.iter().any(|r| r.name == name),
                "{dump}: {name} is registered"
            );
            covered.push(name);
        }
    }
    let all = StoreFeatures {
        manifest_version: 1,
        features: registered
            .iter()
            .filter(|r| !FIRST_USE.iter().any(|f| f.name == r.name))
            .cloned()
            .collect(),
    };
    covered.extend(all.features.iter().map(|f| f.name.clone()));
    for r in &registered {
        assert!(
            covered.contains(&r.name),
            "{}: no frozen fixture covers it",
            r.name
        );
    }
    all
}

/// Writes the fourteen members of the set `v4-f1-e1` once. Run by hand, never by the gate, after
/// the readers fail: `cargo test -p rdy-qa --release --test io ok4_write_encoding_fixture_set_once
/// -- --ignored`. It refuses a member that exists. (The e0 set's writer went with its stages:
/// the current builders write the e1 sequence.)
#[test]
#[ignore]
fn ok4_write_encoding_fixture_set_once() {
    for (m, _) in E1_MEMBERS {
        assert!(
            !fixture(m).exists(),
            "{m}: the v4-f1-e1 fixtures are written once: never rewrite them"
        );
    }
    for (m, _) in E1_SYNC_MEMBERS {
        assert!(
            !sync_fixture(m).exists(),
            "{m}: the v2-f1-e1 fixtures are written once: never rewrite them"
        );
    }
    assert_eq!(
        chain_fixture::current_formats(),
        json!({
            "dump_format": 4,
            "stream_format": 2,
            "features": baseline_features(),
            "encodings": e1_encodings(),
        }),
        "the v4-f1-e1 set holds dump format 4, sync format 2 and object encoding 1"
    );
    let scratch = tempfile::tempdir().unwrap();
    let (dump, sync) = build_members(&E1, scratch.path());
    assert_eq!(dump.len(), E1_MEMBERS.len());
    assert_eq!(sync.len(), E1_SYNC_MEMBERS.len());
    for (name, bytes) in &dump {
        write_new(&fixture(name), bytes);
        eprintln!("{name} blake3 {}", Hash::of(bytes));
    }
    for (name, bytes) in &sync {
        write_new(&sync_fixture(name), bytes);
        eprintln!("{name} blake3 {}", Hash::of(bytes));
    }
}

// ---------------------------------------------------------------------------------------------
// the checks

/// The four inputs of a set: the project and holder chains, then their full fixtures.
fn inputs(
    n: &'static Names,
    canaries: [&'static [&'static [u8]]; 2],
    held: &'static [&'static [u8]],
) -> [s18::Input; 4] {
    [
        s18::Input {
            names: &n.chain,
            expect: n.chain_expect,
            holder: false,
            stops: &["held_stop", "missing_stop"],
            canaries: canaries[0],
            held,
        },
        s18::Input {
            names: &n.holder_chain,
            expect: n.holder_chain_expect,
            holder: true,
            stops: &["held_stop", "missing_stop"],
            canaries: canaries[1],
            held,
        },
        s18::Input {
            names: std::slice::from_ref(&n.full),
            expect: n.full_expect,
            holder: false,
            stops: &["missing_stop"],
            canaries: canaries[0],
            held,
        },
        s18::Input {
            names: std::slice::from_ref(&n.holder),
            expect: n.holder_expect,
            holder: true,
            stops: &["missing_stop"],
            canaries: canaries[1],
            held,
        },
    ]
}

/// The removed payloads of the e1 set: the released chain's and every e1 removal's, in both the
/// project and the holder.
const E1_CANARIES: &[&[u8]] = &[
    chain_fixture::EARLY_CANARY.as_bytes(),
    chain_fixture::LATE_CANARY.as_bytes(),
    chain_fixture::BLOB_CANARY,
    chain_fixture::STANDALONE_CANARY.as_bytes(),
    every_kind::CANARY_BODY.as_bytes(),
    every_kind::CANARY_FIELD.as_bytes(),
    chain_fixture::E1_EARLY_CANARY.as_bytes(),
    chain_fixture::E1_LATE_CANARY.as_bytes(),
    chain_fixture::E1_BLOB_CANARY,
    chain_fixture::E1_OLD_CANARY.as_bytes(),
];

/// The payloads an e1 chain's stops hold: the first e1 removal's (the holder takes no blob).
const E1_HELD: &[&[u8]] = &[
    chain_fixture::E1_EARLY_CANARY.as_bytes(),
    chain_fixture::E1_BLOB_CANARY,
    chain_fixture::E1_OLD_CANARY.as_bytes(),
];

/// The upgrade batch past `end` in the store at `dir`, which a load of a complete set's files
/// appends since SD1 Task 6 (every set predates `snapshot_delta`): the snapshot delta of each
/// landing, then one move of `meta/store_features` to the source manifest (`source`, as the
/// expect file pins it) with `snapshot_delta` merged in, then its marker. Returns the delta count
/// and the manifest written.
fn delta_upgrade_after(
    dir: &Path,
    end: Location,
    holder: bool,
    source: &Value,
    what: &str,
) -> (u64, Vec<u8>) {
    let r = s18::open(dir, holder);
    let mut tail = vec![];
    r.store()
        .reader()
        .for_each_record_from(end, r.store().log_end(), |_, f, _| {
            match f {
                StoredFrame::Present { kind, payload, .. } => tail.push((kind, payload.to_vec())),
                StoredFrame::Dropped { kind, .. } => tail.push((kind, vec![])),
            }
            Ok(())
        })
        .unwrap();
    let deltas = chain_fixture::take_delta_head(&mut tail, r.store());
    assert!(deltas > 0, "{what}: the set holds landings");
    assert_eq!(
        tail.len(),
        2,
        "{what}: one ref frame and its marker: {tail:?}"
    );
    assert_eq!(tail[0].0, kinds::REF_UPDATE, "{what}");
    assert_eq!(tail[1].0, kinds::BATCH_COMMIT, "{what}");
    let u: RefUpdate = postcard::from_bytes(&tail[0].1).unwrap();
    assert_eq!(u.name, REF_STORE_FEATURES, "{what}");
    // the source manifest with the feature merged in
    let source: StoreFeatures = serde_json::from_value(source.clone()).unwrap();
    let conv = rdy_qa::chain_fixture::conversion_features();
    assert_eq!(
        StoreFeatures::parse(&u.value).unwrap(),
        source.merged(&conv),
        "{what}: the source manifest and snapshot_delta"
    );
    r.close().unwrap();
    (deltas, u.value)
}

/// The frozen store facts `want` (`{"facts": ...}` as `s18::store_facts` writes them) as this
/// rdy reads them after the upgrade batch of `deltas` snapshot deltas and the manifest ref move
/// to `manifest`.
fn store_as_read_now(want: &Value, deltas: u64, manifest: &[u8]) -> Value {
    let mut want = want.clone();
    want["facts"]["refs"][REF_STORE_FEATURES] = json!(s18::hex(manifest));
    want["features"]["manifest"] = json!(StoreFeatures::parse(manifest).unwrap());
    let objects = &mut want["facts"]["objects"];
    let n = &mut objects[kinds::REF_UPDATE.to_string()];
    *n = json!(n.as_u64().unwrap() + 1);
    let raw = kinds::SNAPSHOT_DELTA | rdy_store::codec::VERSIONED;
    objects[raw.to_string()] = json!(deltas);
    let fsck = want["facts"]["fsck"].as_object_mut().unwrap();
    for member in ["frames", "checked_payloads"] {
        // a redaction count is in the report only while a redaction is active
        if let Some(n) = fsck.get_mut(member) {
            *n = json!(n.as_u64().unwrap() + 1 + deltas);
        }
    }
    want
}

/// The frozen facts of a whole load (`{"end", "summary", "segments", "store"}`) as this rdy
/// reads them: the store's after the upgrade batch past `end` in `dir`, which this checks.
pub(crate) fn whole_as_read_now(
    want: &Value,
    dir: &Path,
    end: Location,
    holder: bool,
    what: &str,
) -> Value {
    let source = &want["store"]["features"]["manifest"];
    let (deltas, manifest) = delta_upgrade_after(dir, end, holder, source, what);
    let mut want = want.clone();
    want["store"] = store_as_read_now(&want["store"], deltas, &manifest);
    want
}

/// Every member of `set` keeps its pinned blake3, and the writer refuses it.
fn members_are_immutable(set: &FeatureSet) {
    // A change to any member needs a founder decision. The checksums are fixed here, apart from
    // any writer: a later writer that writes other bytes changes nothing in this check.
    let paths = set
        .dump
        .iter()
        .map(|(n, d)| (fixture(n), *d))
        .chain(set.sync.iter().map(|(n, d)| (sync_fixture(n), *d)));
    for (p, digest) in paths {
        let bytes = std::fs::read(&p).unwrap();
        assert_eq!(Hash::of(&bytes).to_string(), digest, "{}", p.display());
        let refused = std::panic::catch_unwind(|| write_new(&p, b"never"));
        assert!(
            refused.is_err(),
            "{}: the writer refuses an existing member",
            p.display()
        );
        assert_eq!(std::fs::read(&p).unwrap(), bytes, "{}", p.display());
    }
}

#[test]
fn ok1_feature_fixture_members_are_immutable() {
    members_are_immutable(&SETS[0]);
}

#[test]
fn ok4_encoding_fixture_members_are_immutable() {
    members_are_immutable(&SETS[1]);
}

#[test]
fn ok1_written_wire_format_has_a_complete_fixture_set() {
    let now = chain_fixture::current_formats();
    assert_eq!(now["dump_format"], json!(DUMP_FORMAT));
    assert_eq!(now["stream_format"], json!(STREAM_FORMAT));
    assert_eq!(now["features"], json!(baseline_features()));
    // the latest-encoding map of object encoding 1
    assert_eq!(now["encodings"], e1_encodings());
    assert_written_set_is_registered();
    // every expect file of the set names the same formats, less the features its own first-use
    // members freeze (SD1: `snapshot_delta`)
    let set_formats = complete_set_formats(&now);
    for name in E1.expects() {
        assert_eq!(read_expect(name)["formats"], set_formats, "{name}");
    }
    assert_eq!(read_sync_expect(&E1)["formats"], set_formats);
    // the registered set's manifests hold every registered feature, through first use
    let all = json!({"features": all_features()});
    for name in [E1.full, E1.holder] {
        assert_eq!(
            s18::file_facts(name, &fixture(name))["store_format"],
            all,
            "{name}"
        );
    }
    for name in E1.chain.iter().chain(&E1.holder_chain) {
        let f = s18::file_facts(name, &fixture(name));
        assert!(
            f["store_format"]["features"]["features"]
                .as_array()
                .unwrap()
                .len()
                >= 2,
            "{name}"
        );
    }
    assert_eq!(
        s18::file_facts(E1.chain[2], &fixture(E1.chain[2]))["store_format"],
        all
    );
    assert_eq!(
        s18::file_facts(E1.holder_chain[2], &fixture(E1.holder_chain[2]))["store_format"],
        all
    );
}

/// ok13: the written format has a fixture. The dump format, the sync format, the feature
/// manifest and the latest-encoding map this rdy writes match one complete registered set, and
/// the native store fixture records the same manifest and map. This extends the current-set
/// assertion of `ok1_` and `ha17_`; it does not postpone it. A new dump format, a newly
/// registered feature or a new latest encoding fails here until the same task freezes a new
/// complete set.
#[test]
fn ok13_the_written_format_has_a_fixture() {
    let now = chain_fixture::current_formats();
    assert_eq!(now["dump_format"], json!(DUMP_FORMAT));
    assert_eq!(now["stream_format"], json!(STREAM_FORMAT));
    // exactly one registered set matches the written formats, and it is the newest: the
    // formats less each feature a new store writes that its own first-use members freeze
    // (`all_features` checks those members against `now` itself)
    let set_formats = complete_set_formats(&now);
    let matching: Vec<&FeatureSet> = SETS
        .iter()
        .filter(|s| {
            fixture(s.names.full_expect).exists()
                && read_expect(s.names.full_expect)["formats"] == set_formats
        })
        .collect();
    assert_eq!(matching.len(), 1, "one complete set matches {now}");
    let set = matching[0];
    assert!(std::ptr::eq(set, SETS.last().unwrap()), "the newest set");
    // twelve dump members and two sync members, each with a verified digest
    assert_eq!(set.dump.len(), 12);
    assert_eq!(set.sync.len(), 2);
    assert_written_set_is_registered();
    // the sync pair is current too: its expect file and its batch name the written formats
    assert_eq!(read_sync_expect(set.names)["formats"], set_formats);
    // every expect file of the set names the written formats
    for name in set.names.expects() {
        assert_eq!(read_expect(name)["formats"], set_formats, "{name}");
    }
    // the manifest: every registered feature, through first use, in the set's full fixtures
    let all = json!({"features": all_features()});
    for name in [set.names.full, set.names.holder] {
        assert_eq!(
            s18::file_facts(name, &fixture(name))["store_format"],
            all,
            "{name}"
        );
    }
    // the latest-encoding map covers every kind this rdy writes
    let map = now["encodings"].as_object().unwrap();
    let kinds_now: Vec<String> = rdy_store::dump::current_frame_kinds()
        .iter()
        .map(|k| k.to_string())
        .collect();
    assert_eq!(
        map.keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        kinds_now.into_iter().collect()
    );
    // the native store fixture of the format this rdy writes records the same manifest and map
    // while that format is unpublished. A native fixture is owed for each published store format
    // (D-WWAK7), not for each change: once feature-1 is published it is frozen, and only the next
    // published format owes the next one. Only this guard compares it with the current code; the
    // store reader test never does, so an immutable fixture that still opens is not failed by a
    // later registry
    let native = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/store/feature-1/expect.json");
    let native: Value = serde_json::from_str(&std::fs::read_to_string(native).unwrap()).unwrap();
    if native["published"] == json!(false) {
        assert_eq!(native["store"]["manifest"], all["features"]);
        assert_eq!(native["store"]["encodings"], now["encodings"]);
    }
    // no complete set is lost: e0 stays registered with all its members, and the nine legacy
    // pairs keep their dump and expect files
    for s in &SETS {
        for (name, _) in s.dump {
            assert!(fixture(name).exists(), "{name}");
        }
        for (name, _) in s.sync {
            assert!(sync_fixture(name).exists(), "{name}");
        }
    }
    assert_eq!(SETS[0].names.full, FULL);
    assert_eq!(SETS[0].dump.len(), 12);
    assert_eq!(SETS[0].sync.len(), 2);
    let pairs: std::collections::BTreeSet<(u32, u32)> = RELEASED.iter().map(|f| f.pair).collect();
    assert_eq!(pairs.len(), 9, "the nine legacy pairs");
    for f in &RELEASED {
        assert!(
            fixture(f.dump).exists() && fixture(f.expect).exists(),
            "{}",
            f.dump
        );
    }
    for c in &RELEASED_CHAINS {
        for name in c.files.iter().chain([&c.expect]) {
            assert!(fixture(name).exists(), "{name}");
        }
    }
}

#[test]
fn ok1_complete_feature_fixture_set_loads() {
    let store = StoreFeatures {
        manifest_version: 1,
        features: vec![],
    };
    let canaries = [s18::PROJECT_CANARIES, s18::HOLDER_CANARIES];
    let store = json!({ "features": store });
    check_set_loads(&E0, &inputs(&E0, canaries, s18::HELD), Some(&store), true);
}

#[test]
fn ok4_complete_encoding_fixture_set_loads() {
    let input = inputs(&E1, [E1_CANARIES, E1_CANARIES], E1_HELD);
    // each file's manifest is the one its expect file pins: the features used up to its end
    // (`ok1_written_wire_format_has_a_complete_fixture_set` pins all seven in the full fixtures
    // and the last increments)
    check_set_loads(&E1, &input, None, false);
    // the e1 records under their latest encodings, the old records under encoding 0: each kind
    // of each encoding the set promises is in its files
    for i in &input {
        let files: Vec<PathBuf> = i.names.iter().map(|n| fixture(n)).collect();
        let mut seen = std::collections::BTreeSet::new();
        let mut dropped = std::collections::BTreeSet::new();
        for p in &files {
            let (mut rd, _, _) =
                DumpReader::open(BufReader::new(std::fs::File::open(p).unwrap())).unwrap();
            while let Some(item) = rd.next().unwrap() {
                if let DumpItem::Batch(b) = item {
                    for f in &b.frames {
                        match f {
                            Frame::Present { kind, .. } => {
                                seen.insert(*kind);
                            }
                            Frame::Dropped { kind, .. } => {
                                dropped.insert(*kind);
                            }
                        }
                    }
                }
            }
        }
        let v = rdy_store::codec::VERSIONED;
        for k in [kinds::CHANGE, kinds::LANDING, kinds::REDACTION_RESIDUE] {
            assert!(seen.contains(&k), "{}: kind {k} encoding 0", i.expect);
            assert!(seen.contains(&(k | v)), "{}: kind {k} encoding 1", i.expect);
        }
        let new = [
            kinds::ASSESSMENT,
            kinds::DISPUTE,
            kinds::DISPUTE_RESOLUTION,
            kinds::CHECK_REQUEST,
        ];
        for k in new {
            assert!(seen.contains(&(k | v)), "{}: kind {k}", i.expect);
        }
        // a removed change of either encoding keeps its raw kind, in a project and a holder
        for k in [kinds::CHANGE, kinds::CHANGE | v] {
            assert!(dropped.contains(&k), "{}: a removed kind {k}", i.expect);
        }
    }
}

/// The checks of one complete set `n` over its four `inputs`: each file's facts and, when the set
/// has one manifest, that manifest (`store`), the whole load (byte for byte, no batch after it, no removed
/// payload, every frame, a reindex, fsck, the invariants), a chain's full dump alone, each fixed
/// stop, and the sync batch (its facts, its check, the current export and its take). `moves`:
/// the set was written before content-2, so its unlogged move count is analysis, which the first
/// writable start logs (`first_start_logs_moves`).
fn check_set_loads(n: &Names, inputs: &[s18::Input], store: Option<&Value>, moves: bool) {
    let d = tempfile::tempdir().unwrap();
    for input in inputs {
        let what = input.expect;
        let expect = read_expect(input.expect);
        let files: Vec<PathBuf> = input.names.iter().map(|n| fixture(n)).collect();
        // each file's envelope and body, read without a load
        let facts: Vec<Value> = files
            .iter()
            .zip(input.names)
            .map(|(p, n)| s18::file_facts(n, p))
            .collect();
        if files.len() == 1 {
            assert_eq!(facts[0], expect["file"], "{what}");
        } else {
            assert_eq!(json!(facts), expect["files"], "{what}");
        }
        for (i, f) in facts.iter().enumerate() {
            assert_eq!(f["dump_format"], json!(4), "{what}");
            if let Some(store) = store {
                assert_eq!(&f["store_format"], store, "{what}: the feature manifest");
            }
            assert_eq!(f["batches"], f["trailer"]["batches"]);
            assert_eq!(f["frames"], f["trailer"]["frames"]);
            if i > 0 {
                let prev = &facts[i - 1];
                assert_eq!(f["chain"]["kind"], "increment", "{what}");
                assert_eq!(f["chain"]["base_batch"], prev["chain"]["end_batch"]);
                assert_eq!(f["chain"]["prev"], prev["trailer"]["digest"]);
            }
        }
        // the whole load: the source log byte for byte, and no batch after it
        let to = d.path().join(format!("{what}-whole"));
        let w = s18::watch(input.canaries.to_vec());
        let s = s18::chain_load(&files, &to, None);
        assert!(
            !w.0.get(),
            "{what}: a write held a payload removed in the chain"
        );
        drop(w);
        let got = s18::whole_facts_of(&s, &files, &to, input.holder);
        // the set predates snapshot_delta: one upgrade batch follows the source log
        let want = whole_as_read_now(
            &expect["whole"],
            &to,
            s18::chain_end(&files),
            input.holder,
            what,
        );
        if moves {
            assert_eq!(
                without_moves(&got),
                without_moves(&want),
                "{what}: the whole load"
            );
        } else {
            assert_eq!(got, want, "{what}: the whole load");
        }
        for c in input.canaries {
            assert!(
                !s18::holds(&to, c),
                "{what}: a removed payload is in the store"
            );
        }
        // every frame of every file under its own kind and hash
        let mut r = s18::open(&to, input.holder);
        let mut frames = 0;
        for p in &files {
            let (mut rd, _, _) =
                DumpReader::open(BufReader::new(std::fs::File::open(p).unwrap())).unwrap();
            while let Some(item) = rd.next().unwrap() {
                if let DumpItem::Batch(b) = item {
                    for f in &b.frames {
                        frames += 1;
                        let kind = f.kind() & !rdy_store::codec::VERSIONED;
                        assert!(r.store().has_kind(kind, f.hash()).unwrap(), "{what}");
                    }
                }
            }
        }
        assert_eq!(json!(frames), s18::expect_frames(&expect), "{what}");
        // the plan tables a reindex rebuilds are the ones the load built
        let tables = r.store().index_dump_for_tests().unwrap();
        r.reindex().unwrap();
        assert_eq!(
            r.store().index_dump_for_tests().unwrap(),
            tables,
            "{what}: a reindex rebuilds every table"
        );
        r.fsck().unwrap();
        r.close().unwrap();
        if moves {
            first_start_logs_moves(&to, input.holder, what);
        }
        let r = s18::open(&to, input.holder);
        if input.holder {
            r.close().unwrap();
        } else {
            rdy_qa::invariants::check_all(&r).unwrap_or_else(|v| panic!("{what}: {v:#?}"));
            r.close().unwrap();
            rdy_qa::reindex_check::reindex_reproduces(&to).unwrap_or_else(|v| panic!("{v:#?}"));
        }
        // a chain's full dump alone
        if files.len() > 1 {
            let to = d.path().join(format!("{what}-alone"));
            let got = s18::whole_facts(&files[..1], &to, input.holder);
            let want = whole_as_read_now(
                &expect["full_alone"],
                &to,
                s18::chain_end(&files[..1]),
                input.holder,
                what,
            );
            if moves {
                assert_eq!(
                    without_moves(&got),
                    without_moves(&want),
                    "{what}: the full dump alone"
                );
            } else {
                assert_eq!(got, want, "{what}: the full dump alone");
            }
        }
        // each fixed stop: its position, its carried batch byte for byte, and its facts
        for name in input.stops {
            let what = format!("{}: {name}", input.expect);
            let want = &expect[*name];
            let to = d.path().join(format!("{}-{name}", input.expect));
            let missing: Vec<&'static [u8]> = input
                .canaries
                .iter()
                .copied()
                .filter(|c| !s18::stop_holds(want, input, c))
                .collect();
            let w = s18::watch(missing.clone());
            let selector = want["selector"].as_str().unwrap();
            let s = s18::chain_load(&files, &to, Some(selector));
            assert!(
                !w.0.get(),
                "{what}: a write held a payload removed at the stop"
            );
            drop(w);
            for c in &missing {
                assert!(!s18::holds(&to, c), "{what}");
            }
            // the carried batch ends where the expect file pins it; the upgrade batch follows
            let end = s18::loc_of(&want["end"]);
            let got = s18::stop_facts_of(&s, selector, &to, input.holder, Some(end));
            let source = &want["store"]["features"]["manifest"];
            let (deltas, manifest) = delta_upgrade_after(&to, end, input.holder, source, &what);
            let mut want = want.clone();
            want["store"] = store_as_read_now(&want["store"], deltas, &manifest);
            if moves {
                assert_eq!(without_moves(&got), without_moves(&want), "{what}");
            } else {
                assert_eq!(got, want, "{what}");
            }
            let r = s18::open(&to, input.holder);
            r.fsck().unwrap();
            r.close().unwrap();
        }
    }
    // the sync batch: its bytes and facts, its check, the current export of the same tag from
    // the loaded holder fixture, and its take
    let bytes = std::fs::read(sync_fixture(n.sync)).unwrap();
    let expect = read_sync_expect(n);
    assert_eq!(&bytes[8..12], &2u32.to_le_bytes(), "sync batch format 2");
    assert_eq!(expect["tag"], json!(n.sync_tag));
    assert_eq!(stream_facts(&bytes), expect["stream"]);
    let report = check_batch(bytes.as_slice(), None).unwrap();
    assert_eq!(
        json!(report.keys),
        expect["stream"]["records"]
            .as_array()
            .map(|rs| {
                json!(
                    rs.iter()
                        .map(|r| json!({"kind": r["kind"], "hash": r["hash"]}))
                        .collect::<Vec<_>>()
                )
            })
            .unwrap()
    );
    let loaded = d.path().join("sync-holder");
    s18::chain_load(&[fixture(n.holder)], &loaded, None);
    // the loaded holder holds a delta of each landing (SD1 Task 6): its export is the frozen
    // batch's records, each with its raw kind and bytes, in order, with each landing's delta
    // added, and its header lists the feature
    let now = export_sync_tag(&loaded, n.sync_tag);
    assert_exports_with_deltas(&now, &bytes);
    let (h, _, taken) = take_split(&bytes, &d.path().join("sync-take"));
    h.close().unwrap();
    // the new holder lists snapshot_delta from its first batch, so the take adds a delta of
    // each landing (SD1 Task 6); less those, the take is the frozen one
    let (taken, deltas) = taken_without_deltas(&taken);
    let landings = expect["stream"]["records"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["kind"] == json!(kinds::LANDING))
        .count();
    assert_eq!(deltas, landings as u64, "one delta per landing taken");
    let manifest = |v: &Value| {
        let text = v["holder"]["refs"][REF_STORE_FEATURES].as_str().unwrap();
        let bytes: Vec<u8> = (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect();
        StoreFeatures::parse(&bytes).unwrap()
    };
    let got = manifest(&taken);
    assert!(got.has(FEATURE_SNAPSHOT_DELTA));
    if moves {
        // the take writes this rdy's baseline manifest into its new holder: the holder's
        // manifest ref and its ref updates differ from the frozen take's, which wrote none
        assert_eq!(got, baseline_features());
    } else {
        let conv = rdy_qa::chain_fixture::conversion_features();
        assert_eq!(got, manifest(&expect["taken"]).merged(&conv));
    }
    // the manifest moves differ in their value: the ref and its updates are compared above
    assert_eq!(
        without_manifest(&taken),
        without_manifest(&expect["taken"]),
        "the take and what the holder reads"
    );
}

/// The take facts `got` (a take of a frozen pre-delta batch into a new holder) less what the
/// snapshot-delta conversion adds: each landing's delta (its key, its object count, its frame
/// and checked payload, and its record taken and frame written). Returns them and the delta
/// count.
pub(crate) fn taken_without_deltas(got: &Value) -> (Value, u64) {
    let raw = (kinds::SNAPSHOT_DELTA | rdy_store::codec::VERSIONED).to_string();
    let mut v = got.clone();
    let n = v["holder"]["objects"]
        .as_object_mut()
        .unwrap()
        .remove(&raw)
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    let prefix = format!("{raw}:");
    v["holder"]["identity"]["keys"]
        .as_array_mut()
        .unwrap()
        .retain(|k| !k.as_str().unwrap().starts_with(&prefix));
    for m in ["frames", "checked_payloads"] {
        if let Some(x) = v["holder"]["fsck"].get_mut(m) {
            *x = json!(x.as_u64().unwrap() - n);
        }
    }
    for m in ["records_taken", "frames_written"] {
        let x = &mut v["outcome"][m];
        *x = json!(x.as_u64().unwrap() - n);
    }
    (v, n)
}

/// One record of a sync batch: its key, its raw kind and its payload (none for a dropped record).
type BatchRecord = (ObjectKey, u8, Option<Vec<u8>>);

/// The records of the sync batch `bytes`, in wire order, and the header's features.
fn batch_records(bytes: &[u8]) -> (Vec<BatchRecord>, StoreFeatures) {
    let (mut rd, header) = StreamReader::open(bytes).unwrap();
    let mut out = vec![];
    while let Some(r) = rd.next().unwrap() {
        let payload = match &r {
            StreamRecord::Present { payload, .. } => Some(payload.clone()),
            StreamRecord::Dropped { .. } => None,
        };
        out.push((r.key(), r.raw_kind(), payload));
    }
    rd.finish().unwrap();
    (out, header.features)
}

/// `now`, this rdy's export of a frozen batch's tag (`frozen`, written before SD1), holds every
/// record of `frozen` but its SNAPSHOTs, in its order with its raw kind and bytes, and adds only
/// a delta of each landing; its header lists the frozen features and `snapshot_delta`.
fn assert_exports_with_deltas(now: &[u8], frozen: &[u8]) {
    let (got, got_features) = batch_records(now);
    let (old, old_features) = batch_records(frozen);
    let kept: Vec<_> = got
        .iter()
        .filter(|(k, ..)| k.kind != kinds::SNAPSHOT_DELTA)
        .cloned()
        .collect();
    // a landing's state travels as its delta now: the held legacy SNAPSHOTs stay in the store
    // and leave the export
    let old_kept: Vec<_> = old
        .iter()
        .filter(|(k, ..)| k.kind != kinds::SNAPSHOT)
        .cloned()
        .collect();
    assert!(
        old_kept.len() < old.len(),
        "the frozen batch holds snapshots"
    );
    assert_eq!(
        kept, old_kept,
        "every other frozen record, in order, byte for byte"
    );
    let landings = old
        .iter()
        .filter(|(k, ..)| k.kind == kinds::LANDING)
        .count();
    assert_eq!(got.len() - kept.len(), landings, "one delta per landing");
    assert!(got_features.has(FEATURE_SNAPSHOT_DELTA));
    for f in &old_features.features {
        assert!(got_features.has(&f.name), "{}", f.name);
    }
}

/// `v` without the facts a new holder's feature manifest decides: its `meta/store_features`
/// ref and every ref update (kind 8) it holds.
fn without_manifest(v: &Value) -> Value {
    match v {
        Value::Object(m) => Value::Object(
            m.iter()
                .filter(|(k, _)| k.as_str() != "meta/store_features")
                .map(|(k, v)| (k.clone(), without_manifest(v)))
                .collect(),
        ),
        Value::Array(a) => Value::Array(
            a.iter()
                .filter(|x| {
                    !x.as_str()
                        .is_some_and(|s| s.starts_with(&format!("{}:", kinds::REF_UPDATE)))
                })
                .map(without_manifest)
                .collect(),
        ),
        _ => v.clone(),
    }
}

#[test]
fn ok1_old_dump_pairs_keep_hashes() {
    // all nine released pairs remain accepted, each fixture of each with its pinned blake3
    let pairs: std::collections::BTreeSet<(u32, u32)> = RELEASED.iter().map(|f| f.pair).collect();
    assert_eq!(pairs.len(), 9);
    assert_eq!(
        READS
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>(),
        pairs
    );
    let files = RELEASED
        .iter()
        .map(|f| (f.dump, f.dump_blake3, f.pair))
        .chain(RELEASED.iter().map(|f| (f.expect, f.expect_blake3, f.pair)))
        .chain(RELEASED_CHAINS.iter().flat_map(|c| {
            c.files
                .iter()
                .chain([&c.expect])
                .zip(c.blake3)
                .map(move |(n, d)| (*n, d, c.pair))
        }));
    for (name, digest, pair) in files {
        let bytes = std::fs::read(fixture(name)).unwrap();
        assert_eq!(Hash::of(&bytes).to_string(), digest, "{name}");
        if name.ends_with(".rdydump") {
            let (_, format, h) = DumpReader::open(&bytes[..]).unwrap();
            assert_eq!(
                (format, h.store),
                (pair.0, DumpStore::Legacy(pair.1)),
                "{name}"
            );
        }
    }
}

/// The dropped frames of the dump files `files`, in order, as the reader gives them.
fn dropped_of(files: &[PathBuf]) -> Vec<Frame> {
    let mut out = vec![];
    for p in files {
        let (mut rd, _, _) =
            DumpReader::open(BufReader::new(std::fs::File::open(p).unwrap())).unwrap();
        while let Some(item) = rd.next().unwrap() {
            if let DumpItem::Batch(b) = item {
                out.extend(
                    b.frames
                        .into_iter()
                        .filter(|f| matches!(f, Frame::Dropped { .. })),
                );
            }
        }
    }
    out
}

#[test]
fn ok1_dropped_frames_keep_their_encoding() {
    // the released project and holder removals: a load of each (3, 18) chain dumped again by
    // this rdy keeps every dropped frame's kind, encoding 0, length and proof
    let d = tempfile::tempdir().unwrap();
    for (files, holder) in [
        (s18::chain_files(), false),
        (s18::holder_chain_files(), true),
    ] {
        let before = dropped_of(&files);
        assert!(!before.is_empty(), "the chain holds removals");
        let to = d.path().join(if holder { "holder" } else { "project" });
        s18::chain_load(&files, &to, None);
        let r = s18::open(&to, holder);
        let mut stored = vec![];
        r.store()
            .reader()
            .for_each_batch(r.store().log_end(), |b| {
                stored.extend(
                    b.frames
                        .into_iter()
                        .filter(|f| matches!(f, Frame::Dropped { .. })),
                );
                Ok(())
            })
            .unwrap();
        let out = d.path().join(if holder {
            "holder.rdydump"
        } else {
            "project.rdydump"
        });
        r.read().dump(&out).unwrap();
        r.close().unwrap();
        // the loaded log's removals, the released files' ones among them (a later file's apply
        // also removes what an earlier file still held), each kept as it was
        let after = dropped_of(std::slice::from_ref(&out));
        assert_eq!(after, stored);
        for f in &before {
            assert!(after.contains(f), "{f:?} is kept");
        }
        let before = after;
        let bytes = std::fs::read(&out).unwrap();
        // each DROPPED record: the logical kind, encoding 0, then the format-3 proof
        let mut at = 12usize;
        let mut seen = 0;
        while at < bytes.len() {
            let len = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) as usize;
            if bytes[at + 4] == rec::DROPPED {
                assert_eq!(len, ENCODED_DROPPED_LEN);
                assert_eq!(&bytes[at + 38..at + 40], &[0, 0], "encoding 0");
                seen += 1;
            }
            at += 37 + len;
        }
        assert_eq!(seen, before.len());
    }
    // a versioned removal has no residue adapter: the writer refuses it before a byte
    let frame = Frame::Dropped {
        kind: rdy_store::kinds::BLOCK | rdy_store::codec::VERSIONED,
        hash: Hash([1; 32]),
        len: 5,
        apply: Hash([2; 32]),
        residue: Some(Hash([3; 32])),
    };
    let b = DumpBatch {
        start: Location {
            segment: 0,
            offset: 0,
        },
        digest: rdy_store::kinds::batch_digest([frame.hash()]),
        frames: vec![frame],
    };
    let header = rdy_store::dump::DumpHeader {
        store: DumpStore::Features(baseline_features()),
        log_end: rdy_store::dump_chain::batch_end(&b).unwrap(),
        rdy: "test".into(),
        chain: Some(rdy_store::dump_chain::DumpChainHeader::full(
            rdy_model::RepoId([7; 16]),
            rdy_store::dump_chain::BatchMarker::of(&b),
        )),
    };
    let mut w = DumpWriter::new(Vec::new(), &header).unwrap();
    match w.batch(&b) {
        Err(rdy_store::StoreError::Refused(m)) => {
            assert!(
                m == "unknown encoding version" || m.ends_with("cannot stand here"),
                "{m}"
            )
        }
        other => panic!("{other:?}"),
    }
}
