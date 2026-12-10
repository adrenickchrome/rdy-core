//! Holdout family 2, corruption and bounds: interior damage and bound breaches are refused before
//! a durable append, a load, a truncation or an approval.
//!
//! Every offset, row, damage and count is drawn from the scenario's seeded generator. A scenario
//! collects every breach it finds, so one run names them all with its seed, and prints how long it
//! ran.
use rdy_engine::clone::{CloneSource, clone};
use rdy_engine::dump_stop::DumpStop;
use rdy_engine::load::{load, load_chain};
use rdy_engine::sync_dump::fetch_dump_url;
use rdy_engine::{Rdy, RdyError};
use rdy_model::foreign::{
    ForeignEntry, ForeignEvent, ForeignPublication, ForeignSource, selection_identity,
};
use rdy_model::{Block, BlockId, Change, ChangeLinks, Hash, Op, Provenance, RepoId, Role};
use rdy_qa::chain_fixture;
use rdy_qa::fixtures::{approver, writer};
use rdy_qa::holdout::{self, Rng};
use rdy_qa::sync_hub::{Home, Hub, REMOTE_PATH, land_doc};
use rdy_store::check_holder::holder_check_limit;
use rdy_store::dedup::{self, MapOpen, SPANMAP_FILE, SpanMap};
use rdy_store::foreign::{ADR_REF_PREFIX, MAX_CHAIN};
use rdy_store::take_batch::{HolderCapacity, UploadTarget, set_holder_capacity_for_tests};
use rdy_store::{Store, StoreError, codec, kinds};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Prints how long its scenario ran, also when it fails. Nothing asserts on it.
struct RunTime(&'static str, Instant);

impl RunTime {
    fn of(name: &'static str) -> RunTime {
        RunTime(name, Instant::now())
    }
}

impl Drop for RunTime {
    fn drop(&mut self) {
        println!("{}: ran {} s", self.0, self.1.elapsed().as_secs());
    }
}

/// Fails the scenario with every breach it collected.
#[track_caller]
fn no_breach(name: &str, breaches: &[String]) {
    assert!(
        breaches.is_empty(),
        "{name}: {} breach(es) of the invariant (run seed {}):\n{}",
        breaches.len(),
        holdout::seed(),
        breaches.join("\n")
    );
}

/// Every file and directory under `root`, by relative path: a file with its bytes.
fn tree(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<PathBuf, Option<Vec<u8>>>) {
        for entry in std::fs::read_dir(at).expect("read a directory") {
            let path = entry.expect("a directory entry").path();
            let name = path
                .strip_prefix(root)
                .expect("under the root")
                .to_path_buf();
            if path.is_dir() {
                out.insert(name, None);
                walk(root, &path, out);
            } else {
                out.insert(name, Some(std::fs::read(&path).expect("read a file")));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

/// The paths at which two trees differ.
fn differences(
    before: &BTreeMap<PathBuf, Option<Vec<u8>>>,
    after: &BTreeMap<PathBuf, Option<Vec<u8>>>,
) -> Vec<PathBuf> {
    before
        .keys()
        .chain(after.keys())
        .filter(|p| before.get(*p) != after.get(*p))
        .cloned()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

// ---------------------------------------------------------------------------------------------
// A flipped bit in a dump

/// The container record kinds of a dump (`rdy_store::dump`'s format); every other kind is a
/// store frame.
const HEADER_RECORD: u8 = 0xF0;
const FILE_RECORD: u8 = 0xF1;
const BATCH_RECORD: u8 = 0xF2;
const DROPPED_RECORD: u8 = 0xF3;
const TRAILER_RECORD: u8 = 0xFF;
/// The prelude: the magic and the dump format.
const PRELUDE: usize = 12;
/// A record's head: its length, kind and hash.
const RECORD_HEAD: usize = 37;
/// The size of the large blob chunk every set of dumps must hold.
const BIG: usize = 1 << 20;
/// The dump id the hub serves.
const DUMP_ID: &str = "dmp_holdout";

/// One record of a dump: where its head starts, its kind and its payload length.
#[derive(Clone, Copy)]
struct Record {
    at: usize,
    kind: u8,
    len: usize,
}

/// The records of the intact dump `bytes`.
fn records(bytes: &[u8]) -> Vec<Record> {
    let mut out = vec![];
    let mut at = PRELUDE;
    while at < bytes.len() {
        let len = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes")) as usize;
        out.push(Record {
            at,
            kind: bytes[at + 4],
            len,
        });
        at += RECORD_HEAD + len;
    }
    assert_eq!(at, bytes.len(), "the intact dump parses to its end");
    assert_eq!(out.first().map(|r| r.kind), Some(HEADER_RECORD));
    assert_eq!(out.last().map(|r| r.kind), Some(TRAILER_RECORD));
    out
}

/// The exact batch ends of `bytes` that a stop can name: where the next batch starts in the same
/// segment.
fn batch_ends(bytes: &[u8]) -> Vec<(u32, u64)> {
    let starts: Vec<(u32, u64)> = records(bytes)
        .iter()
        .filter(|r| r.kind == BATCH_RECORD)
        .map(|r| {
            let p = &bytes[r.at + RECORD_HEAD..];
            (
                u32::from_le_bytes(p[..4].try_into().expect("4 bytes")),
                u64::from_le_bytes(p[4..12].try_into().expect("8 bytes")),
            )
        })
        .collect();
    starts
        .windows(2)
        .filter(|w| w[0].0 == w[1].0)
        .map(|w| w[1])
        .collect()
}

/// The part of a dump a drawn offset falls in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Region {
    /// The prelude and the header record.
    Header,
    /// The head (length, kind, hash) of a record between them.
    FrameHead,
    /// The payload of a data frame of at least 1 MiB.
    BigPayload,
    DroppedPayload,
    FilePayload,
    BatchPayload,
    /// The payload of any record between the header and the trailer.
    AnyPayload,
    Trailer,
}

/// The 32 regions of one case: eight in the header, eight in record heads, eight in payloads (the
/// large blob twice, a dropped record, a project file, a batch record, three more) and eight in
/// the trailer.
fn regions() -> Vec<Region> {
    use Region::*;
    let mut out = vec![Header; 8];
    out.extend([FrameHead; 8]);
    out.extend([
        BigPayload,
        BigPayload,
        DroppedPayload,
        FilePayload,
        BatchPayload,
        AnyPayload,
        AnyPayload,
        AnyPayload,
    ]);
    out.extend([Trailer; 8]);
    out
}

/// The byte ranges of `region` in the intact dump `bytes`, one per record it covers.
fn ranges(bytes: &[u8], region: Region) -> Vec<(usize, usize)> {
    let all = records(bytes);
    let inner = |r: &&Record| r.kind != HEADER_RECORD && r.kind != TRAILER_RECORD;
    let payload = |r: &Record| (r.at + RECORD_HEAD, r.at + RECORD_HEAD + r.len);
    let pick = |f: &dyn Fn(&Record) -> bool| -> Vec<(usize, usize)> {
        all.iter()
            .filter(inner)
            .filter(|r| r.len > 0 && f(r))
            .map(payload)
            .collect()
    };
    match region {
        Region::Header => vec![(0, all[0].at + RECORD_HEAD + all[0].len)],
        Region::Trailer => vec![(all[all.len() - 1].at, bytes.len())],
        Region::FrameHead => all
            .iter()
            .filter(inner)
            .map(|r| (r.at, r.at + RECORD_HEAD))
            .collect(),
        Region::BigPayload => pick(&|r| r.kind < HEADER_RECORD && r.len >= BIG),
        Region::DroppedPayload => pick(&|r| r.kind == DROPPED_RECORD),
        Region::FilePayload => pick(&|r| r.kind == FILE_RECORD),
        Region::BatchPayload => pick(&|r| r.kind == BATCH_RECORD),
        Region::AnyPayload => pick(&|_| true),
    }
}

/// One drawn bit of a chain of dumps.
#[derive(Clone, Copy, Debug)]
struct Flip {
    file: usize,
    byte: usize,
    bit: u8,
    region: Region,
}

/// The flips of one case over the intact files `files`: per region of [`regions`], a drawn file
/// among those that have the region, a drawn record of it, a drawn byte and a drawn bit.
fn draw_flips(rng: &mut Rng, files: &[Vec<u8>]) -> Vec<Flip> {
    regions()
        .into_iter()
        .map(|region| {
            let holders: Vec<usize> = (0..files.len())
                .filter(|i| !ranges(&files[*i], region).is_empty())
                .collect();
            assert!(!holders.is_empty(), "no file of the case has {region:?}");
            let file = *rng.pick(&holders);
            let all = ranges(&files[file], region);
            let (from, to) = *rng.pick(&all);
            Flip {
                file,
                byte: from + rng.below(to - from),
                bit: rng.below(8) as u8,
                region,
            }
        })
        .collect()
}

/// How a case reads its dumps.
enum Shape {
    /// One full dump, whole: `rdy load`, the fetch check and `rdy clone`.
    Whole,
    /// One full dump loaded to a drawn batch end: `rdy load --stop-at`.
    Stop(Vec<DumpStop>),
    /// A full dump and its increments: `rdy load --then`.
    Then,
}

/// A target directory with one file in it, which a refused load or clone leaves as it was.
fn target() -> (tempfile::TempDir, PathBuf) {
    let work = tempfile::tempdir().expect("tempdir");
    let target = work.path().join("target");
    std::fs::create_dir(&target).expect("the target");
    std::fs::write(target.join("keep.txt"), "the person's file\n").expect("their file");
    (work, target)
}

/// The hub that serves a dump, with a signed-in home that trusts it.
struct Fetcher {
    hub: Hub,
    home: Home,
}

impl Fetcher {
    fn new() -> Fetcher {
        let hub = Hub::start();
        let home = Home::new(&hub);
        home.signed_in(hub.origin());
        Fetcher { hub, home }
    }

    /// Fetches `bytes` as a hub dump of the repo `repo` into `dir`.
    fn fetch(&self, repo: &str, bytes: &[u8], dir: &Path) -> Result<(), RdyError> {
        self.hub.set_canon(None, Some(repo.to_string()));
        self.hub.dump(DUMP_ID, bytes.to_vec());
        let url = format!("{}{REMOTE_PATH}", self.hub.origin());
        let out = dir.join("fetched.rdydump");
        fetch_dump_url(&writer(), &url, DUMP_ID, &out, &self.home.config()).map(|_| ())
    }
}

/// A set of dumps of one format: a full dump, then its increments.
struct DumpSet {
    name: String,
    format: u32,
    files: Vec<Vec<u8>>,
}

impl DumpSet {
    fn read(name: &str, format: u32, paths: &[PathBuf]) -> DumpSet {
        let files: Vec<Vec<u8>> = paths
            .iter()
            .map(|p| std::fs::read(p).expect("a dump file"))
            .collect();
        for f in &files {
            let got = u32::from_le_bytes(f[8..PRELUDE].try_into().expect("4 bytes"));
            assert_eq!(got, format, "{name}: the dump format");
        }
        // the set holds what the case is about: a dropped record and a 1 MiB blob, both in the
        // full dump, which every shape reads
        assert!(
            !ranges(&files[0], Region::DroppedPayload).is_empty(),
            "{name}"
        );
        assert!(!ranges(&files[0], Region::BigPayload).is_empty(), "{name}");
        DumpSet {
            name: name.to_string(),
            format,
            files,
        }
    }

    /// The released chain `stem` of the fixtures.
    fn released(stem: &str, format: u32) -> DumpSet {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/dump");
        let paths: Vec<PathBuf> = ["full", "1", "2"]
            .iter()
            .map(|n| dir.join(format!("{stem}-chain-{n}.rdydump")))
            .collect();
        DumpSet::read(stem, format, &paths)
    }
}

/// Writes `files` into `dir` and returns their paths.
fn place(dir: &Path, files: &[Vec<u8>]) -> Vec<PathBuf> {
    files
        .iter()
        .enumerate()
        .map(|(i, bytes)| {
            let path = dir.join(format!("input-{i}.rdydump"));
            std::fs::write(&path, bytes).expect("write a dump");
            path
        })
        .collect()
}

/// One read of a dump by one of the three consumers.
#[derive(Clone, Copy, Debug)]
enum Consumer {
    Load,
    Fetch,
    Clone,
}

/// Runs `consumer` over `files` (written into `inputs`): what it returned, and the paths it
/// changed in its target.
fn consume(
    consumer: Consumer,
    shape: &Shape,
    stop: usize,
    files: &[Vec<u8>],
    repo: &str,
    fetcher: &Fetcher,
) -> (Result<(), RdyError>, Vec<PathBuf>) {
    let inputs = tempfile::tempdir().expect("tempdir");
    let paths = place(inputs.path(), files);
    match consumer {
        Consumer::Fetch => {
            // the fetch's target: a directory that a refused fetch leaves empty
            let out = tempfile::tempdir().expect("tempdir");
            let before = tree(out.path());
            let got = fetcher.fetch(repo, &files[0], out.path());
            (got, differences(&before, &tree(out.path())))
        }
        Consumer::Load | Consumer::Clone => {
            let (work, into) = target();
            let before = tree(work.path());
            let got = match (consumer, shape) {
                (Consumer::Clone, _) => {
                    clone(CloneSource::File(&paths[0]), &into, false).map(|_| ())
                }
                (_, Shape::Whole) => load(&paths[0], &into).map(|_| ()),
                (_, Shape::Stop(stops)) => {
                    load_chain(&paths, &into, Some(&stops[stop % stops.len()])).map(|_| ())
                }
                (_, Shape::Then) => load_chain(&paths, &into, None).map(|_| ()),
            };
            (got, differences(&before, &tree(work.path())))
        }
    }
}

/// The repo id of the project that the intact full dump `full` loads into: the control of the
/// whole load.
fn repo_of(set: &DumpSet) -> String {
    let inputs = tempfile::tempdir().expect("tempdir");
    let paths = place(inputs.path(), &set.files[..1]);
    let (_work, into) = target();
    load(&paths[0], &into).expect("the intact full dump loads");
    let r = Rdy::open(&into).expect("the loaded project opens");
    let id = r.read().repo_id().expect("a repo id").to_string();
    r.close().expect("close");
    id
}

/// The controls, then every flip of one case; breaches go to `breaches`, and `refusals` counts
/// the codes each consumer refused with.
#[allow(clippy::too_many_arguments)]
fn run_case(
    rng: &mut Rng,
    set: &DumpSet,
    label: &str,
    shape: Shape,
    repo: &str,
    fetcher: &Fetcher,
    breaches: &mut Vec<String>,
    refusals: &mut BTreeMap<String, usize>,
) {
    let files: Vec<Vec<u8>> = match shape {
        Shape::Then => set.files.clone(),
        _ => set.files[..1].to_vec(),
    };
    let consumers: &[Consumer] = match shape {
        Shape::Whole => &[Consumer::Load, Consumer::Fetch, Consumer::Clone],
        _ => &[Consumer::Load],
    };
    // controls: the intact files pass every consumer, with every stop
    let stops = match &shape {
        Shape::Stop(s) => s.len(),
        _ => 1,
    };
    for consumer in consumers {
        for stop in 0..stops {
            let (got, _) = consume(*consumer, &shape, stop, &files, repo, fetcher);
            if let Err(e) = got {
                panic!(
                    "{} {label}: the intact files were refused by {consumer:?}: {e:?}",
                    set.name
                );
            }
        }
    }
    for (i, flip) in draw_flips(rng, &files).into_iter().enumerate() {
        let mut damaged = files.clone();
        damaged[flip.file][flip.byte] ^= 1 << flip.bit;
        for consumer in consumers {
            let at = format!(
                "{} (format {}) {label} {consumer:?}: bit {} of byte {} of file {} ({:?})",
                set.name, set.format, flip.bit, flip.byte, flip.file, flip.region
            );
            let (got, changed) = consume(*consumer, &shape, i, &damaged, repo, fetcher);
            match got {
                Ok(()) => breaches.push(format!("{at}: accepted")),
                // the fetch compares the repo id only after the file check passed
                Err(e) if e.code == "E_REPO_MISMATCH" => {
                    breaches.push(format!("{at}: passed the file check ({e:?})"));
                }
                Err(e) => {
                    *refusals
                        .entry(format!("{consumer:?} {}", e.code))
                        .or_default() += 1;
                    if !changed.is_empty() {
                        breaches.push(format!("{at}: refused, but changed {changed:?}"));
                    }
                }
            }
        }
    }
}

/// Deterministic fetch regressions for the payloads the chain pre-pass used to seek past.
/// Both released formats contain a large frame, a dropped frame and a project file.
#[test]
fn fetch_refuses_flipped_payloads_in_formats_3_and_4() {
    let fetcher = Fetcher::new();
    for (stem, format) in [("v3-s18", 3), ("v4-f1-e1", 4)] {
        let set = DumpSet::released(stem, format);
        let repo = repo_of(&set);
        let intact = &set.files[0];
        // Pick an offset inside each kind, not a record head. The middle of a large frame
        // exercises the path that used to skip ordinary payload bytes.
        for region in [
            Region::BigPayload,
            Region::DroppedPayload,
            Region::FilePayload,
            Region::BatchPayload,
            Region::AnyPayload,
        ] {
            let (from, to) = *ranges(intact, region).first().expect("fixture has region");
            let mut damaged = intact.clone();
            damaged[(from + to) / 2] ^= 1;
            let out = tempfile::tempdir().expect("fetch target");
            let got = fetcher.fetch(&repo, &damaged, out.path());
            let failure = got.expect_err("fetch must reject a flipped payload bit");
            assert_eq!(failure.code, "E_DUMP", "{stem} {region:?}: {failure:?}");
            assert!(
                tree(out.path()).is_empty(),
                "{stem} {region:?}: left a file"
            );
        }
    }
    fetcher.hub.finish();
}

/// A flipped bit anywhere in a dump (header, record heads, payloads, trailer) is refused by
/// `rdy load` (whole, to a stop, and as a chain), by the check of a fetched dump and by
/// `rdy clone`, and a refusal leaves the target as it was.
#[test]
fn hold_corrupt_any_flipped_bit_in_a_dump_is_refused() {
    const NAME: &str = "hold_corrupt_any_flipped_bit_in_a_dump_is_refused";
    let _time = RunTime::of(NAME);
    let mut rng = holdout::scenario(NAME);
    // format 3 from a drawn released chain; format 4 from dumps this build writes now
    let released = *rng.pick(&["v3-s16", "v3-s17", "v3-s18"]);
    let fresh = chain_fixture::project_chain_current();
    let mut sets = vec![
        DumpSet::released(released, 3),
        DumpSet::read("fresh", rdy_store::dump::DUMP_FORMAT, &fresh.files()),
    ];
    // once this build writes a later format, format 4 comes from its released chain
    if rdy_store::dump::DUMP_FORMAT != 4 {
        sets.push(DumpSet::released("v4-f1-e1", 4));
    }
    let fetcher = Fetcher::new();
    let mut breaches = vec![];
    let mut refusals = BTreeMap::new();
    for set in &sets {
        let repo = repo_of(set);
        let ends = batch_ends(&set.files[0]);
        // stops in the middle half, so bytes lie on both sides of each
        let middle = &ends[ends.len() / 4..ends.len() * 3 / 4];
        let stops: Vec<DumpStop> = (0..2)
            .map(|_| {
                let (segment, offset) = *rng.pick(middle);
                DumpStop::parse(&format!("pos:{segment}.{offset}")).expect("a stop")
            })
            .collect();
        for (label, shape) in [
            ("whole", Shape::Whole),
            ("--stop-at", Shape::Stop(stops)),
            ("--then", Shape::Then),
        ] {
            run_case(
                &mut rng,
                set,
                label,
                shape,
                &repo,
                &fetcher,
                &mut breaches,
                &mut refusals,
            );
        }
    }
    fetcher.hub.finish();
    println!("{NAME}: format 3 set {released}; refusals {refusals:?}");
    no_breach(NAME, &breaches);
}

// ---------------------------------------------------------------------------------------------
// A damaged row length in the span map

fn block(id: &str, body: &str) -> Block {
    Block {
        id: BlockId::parse(id).expect("a block id"),
        block_type: "claim".into(),
        parent: None,
        order: "V".into(),
        fields: BTreeMap::new(),
        body: body.into(),
        links: BTreeMap::new(),
        pins: BTreeMap::new(),
        foreign: Default::default(),
        read_identity: None,
    }
}

fn change(ops: Vec<Op>) -> Change {
    Change {
        view: "work".into(),
        ops,
        deps: vec![],
        provenance: Provenance {
            actor: "agent:w".into(),
            run: Some("w1".into()),
            role: Role::Writer,
            at_ms: 10,
        },
        justification: None,
        message: String::new(),
        links: ChangeLinks::default(),
        read_identity: None,
    }
}

/// `n` bytes of text from `rng` that repeat no 4,096-byte window.
fn text(rng: &mut Rng, n: usize) -> String {
    (0..n)
        .map(|_| char::from(b'a' + rng.below(26) as u8))
        .collect()
}

/// The store at `dir` with drawn rounds of big changes, each round compacted, so its span map
/// holds several rows. Returns the changes and what each reads.
fn mapped_store(rng: &mut Rng, dir: &Path) -> Vec<(Hash, Change)> {
    let mut s = Store::create(dir).expect("a store");
    let mut ids = vec![];
    for round in 0..3 + rng.below(3) {
        for n in 0..1 + rng.below(3) {
            let len = 20_000 + rng.below(30_000);
            let body = text(rng, len);
            let b = block(&format!("b-{round:02}{n:02}1"), &body);
            let id = s
                .commit_to_view("work", change(vec![Op::Create { block: b }]))
                .expect("a change");
            ids.push(id);
        }
        s.compact(false).expect("compact");
    }
    let out = ids
        .iter()
        .map(|id| (*id, s.change(id).expect("the change reads")))
        .collect();
    s.close().expect("close");
    out
}

/// The offset of each row of the span map `bytes` and its postcard length.
fn map_rows(bytes: &[u8]) -> Vec<(usize, u32)> {
    let mut out = vec![];
    let mut at = dedup::FILE_HEADER as usize;
    while at < bytes.len() {
        let n = u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        out.push((at, n));
        at += 4 + n as usize + 32;
    }
    assert_eq!(at, bytes.len(), "the intact span map parses to its end");
    out
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).expect("a directory");
    for entry in std::fs::read_dir(from).expect("read a directory") {
        let path = entry.expect("a directory entry").path();
        let dest = to.join(path.file_name().expect("a name"));
        if path.is_dir() {
            copy_dir(&path, &dest);
        } else {
            std::fs::copy(&path, &dest).expect("copy a file");
        }
    }
}

/// The span map quarantine files of the store at `dir`.
fn map_quarantines(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("the store directory")
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| dedup::is_quarantine_name(n))
        .collect()
}

/// A span map row whose length prefix is damaged, with valid rows after it, is interior damage:
/// a writable open refuses the store and cuts nothing from the map.
#[test]
fn hold_corrupt_damaged_map_row_length_refuses_before_truncation() {
    const NAME: &str = "hold_corrupt_damaged_map_row_length_refuses_before_truncation";
    let _time = RunTime::of(NAME);
    let mut rng = holdout::scenario(NAME);
    let work = tempfile::tempdir().expect("tempdir");
    let src = work.path().join("src");
    let want = mapped_store(&mut rng, &src);
    let good = std::fs::read(src.join(SPANMAP_FILE)).expect("the span map");
    let rows = map_rows(&good);
    let mapped = SpanMap::load(&src, MapOpen::ReadOnly).expect("the intact map");
    assert_eq!(mapped.rows(), rows.len() as u64);
    assert!(rows.len() >= 6, "{} rows", rows.len());
    assert!(mapped.mappings().count() >= 3);
    // control: the intact store opens writable, cuts nothing and reads every change
    {
        let copy = work.path().join("control");
        copy_dir(&src, &copy);
        let s = Store::open(&copy).expect("the intact store opens");
        assert!(s.open_report().quarantined.is_empty());
        for (id, c) in &want {
            assert_eq!(&s.change(id).expect("the change reads"), c);
        }
    }
    let mut breaches = vec![];
    let mut refused: BTreeMap<String, usize> = BTreeMap::new();
    for trial in 0..32 {
        // never the last row: valid rows follow the damaged one
        let row = rng.below(rows.len() - 1);
        let (at, len) = rows[row];
        // 24 flipped bits, six in each byte of the prefix; 8 replaced values
        let (damaged_len, what) = if trial < 24 {
            let bit = (trial % 4) * 8 + rng.below(8);
            (len ^ (1u32 << bit), format!("bit {bit} flipped"))
        } else {
            let v = match trial % 4 {
                0 => rng.below(len as usize) as u32,
                1 => len + 1 + rng.below(dedup::MAX_ROW_BYTES - len as usize) as u32,
                2 => dedup::MAX_ROW_BYTES as u32 + 1 + rng.below(good.len()) as u32,
                _ => u32::MAX - rng.below(1000) as u32,
            };
            (v, "replaced".to_string())
        };
        assert_ne!(damaged_len, len);
        let mut bytes = good.clone();
        bytes[at..at + 4].copy_from_slice(&damaged_len.to_le_bytes());
        let copy = work.path().join(format!("trial-{trial}"));
        copy_dir(&src, &copy);
        std::fs::write(copy.join(SPANMAP_FILE), &bytes).expect("the damage");
        let tag = format!(
            "row {row} of {} at byte {at}: length {len} -> {damaged_len} ({what})",
            rows.len()
        );
        let opened = Store::open(&copy);
        let after = std::fs::read(copy.join(SPANMAP_FILE)).expect("the span map");
        let quarantined = map_quarantines(&copy);
        match opened {
            Ok(s) => {
                let lost = want
                    .iter()
                    .filter(|(id, c)| s.change(id).ok().as_ref() != Some(c))
                    .count();
                breaches.push(format!(
                    "{tag}: a writable open took it; quarantined {:?}; the map went from {} to {} \
                     bytes; {lost} of {} changes no longer read",
                    s.open_report().quarantined,
                    bytes.len(),
                    after.len(),
                    want.len()
                ));
            }
            Err(e) => {
                *refused.entry(variant(&e)).or_default() += 1;
                if after != bytes || !quarantined.is_empty() {
                    breaches.push(format!(
                        "{tag}: refused ({e}) after cutting the map from {} to {} bytes \
                         (quarantine {quarantined:?})",
                        bytes.len(),
                        after.len()
                    ));
                }
            }
        }
        std::fs::remove_dir_all(&copy).expect("remove the trial");
    }
    println!("{NAME}: {} rows; refusals {refused:?}", rows.len());
    no_breach(NAME, &breaches);
}

fn variant(e: &StoreError) -> String {
    format!("{e:?}")
        .split(|c: char| !c.is_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_string()
}

// ---------------------------------------------------------------------------------------------
// A foreign source's chain at its bound

/// An entry of the ADR source `name`.
fn foreign_entry(name: &str, event: ForeignEvent) -> ForeignEntry {
    ForeignEntry {
        repo: RepoId([7; 16]),
        source: ForeignSource::Adr {
            source: name.into(),
            revision: "r".into(),
        },
        event,
    }
}

/// A delivery of no member that follows `prev`.
fn delivery(name: &str, prev: Option<Hash>) -> ForeignEntry {
    foreign_entry(
        name,
        ForeignEvent::Delivery {
            prev,
            publication: ForeignPublication {
                tag: "v1".into(),
                profile: "pp-00001".into(),
                profile_version: None,
            },
            set: None,
            added: vec![],
            changed: vec![],
            removed: vec![],
            shells: vec![],
            selection: selection_identity(std::iter::empty::<(&BlockId, &Hash)>())
                .expect("the empty selection"),
        },
    )
}

/// Lengthens the chain of the source `name`, whose newest entry is `head` and which holds `from`
/// entries, to `to` entries: the records the writer writes, in batches of `batch`, then the ref.
/// The writer itself walks the whole chain on every append, so it would take hours to get there.
fn extend_chain(
    s: &mut Store,
    name: &str,
    mut head: Hash,
    from: usize,
    to: usize,
    batch: usize,
) -> Hash {
    let mut n = from;
    while n < to {
        let items: Vec<(u8, Vec<u8>)> = (0..batch.min(to - n))
            .map(|_| {
                let item = codec::item_new(kinds::FOREIGN, &delivery(name, Some(head)));
                head = Hash::of(&item.1);
                item
            })
            .collect();
        n += items.len();
        s.write_guarded_for_tests(items)
            .expect("a batch of entries");
        s.seal(vec![]).expect("seal the batch");
    }
    s.set_refs_unchecked_for_tests(vec![(format!("{ADR_REF_PREFIX}{name}"), head.0.to_vec())])
        .expect("the source's ref");
    s.seal(vec![]).expect("seal the ref");
    head
}

/// The newest entry of the source `name` of a project whose source view reads and whose fsck
/// passes, or what failed.
fn sound_source(r: &Rdy, name: &str) -> Result<Hash, String> {
    let view = r
        .store()
        .reader()
        .source_view(&format!("{ADR_REF_PREFIX}{name}"))
        .map_err(|e| format!("source_view: {e}"))?;
    r.fsck().map_err(|e| format!("fsck: {e}"))?;
    view.map(|v| v.head)
        .ok_or_else(|| "the source has no view".into())
}

/// A foreign source whose chain holds as many entries as a reader takes refuses the next entry, a
/// delivery or a revocation, before it appends anything: its view and fsck stay valid.
///
/// Bulk construction uses the test seams `write_guarded_for_tests` and
/// `set_refs_unchecked_for_tests`: all but the first few entries below the bound are written
/// through them. The boundary append uses the writer, `put_foreign`, and so does every append past
/// it.
#[test]
fn hold_corrupt_foreign_chain_bound_refused_before_append() {
    const NAME: &str = "hold_corrupt_foreign_chain_bound_refused_before_append";
    let _time = RunTime::of(NAME);
    let mut rng = holdout::scenario(NAME);
    let name = format!("adrs-{}", rng.below(1000));
    let written = 1 + rng.below(4);
    let batch = 500 + rng.below(1001);
    let revoke_first = rng.below(2) == 1;
    let work = tempfile::tempdir().expect("tempdir");
    let full = work.path().join("full");
    let mut r = Rdy::init(&full, "rdy-standard").expect("init");
    let mut head = None;
    for _ in 0..written {
        let entry = delivery(&name, head);
        head = Some(
            r.store_mut()
                .put_foreign(&entry, &[])
                .expect("an early entry"),
        );
    }
    let head = head.expect("an entry");
    let head = extend_chain(r.store_mut(), &name, head, written, MAX_CHAIN - 1, batch);
    // control: the writer takes the entry that fills the chain, and the full chain is sound
    let head = r
        .store_mut()
        .put_foreign(&delivery(&name, Some(head)), &[])
        .expect("the entry that fills the chain");
    r.close().expect("close");
    let r = Rdy::open(&full).expect("the full project opens");
    assert_eq!(sound_source(&r, &name), Ok(head), "at the bound");
    r.close().expect("close");
    println!("{NAME}: source {name}, {written} entries written one by one, batches of {batch}");

    let mut next = [
        ("a delivery", delivery(&name, Some(head))),
        (
            "a revocation",
            foreign_entry(&name, ForeignEvent::Revoked { prev: head }),
        ),
    ];
    if revoke_first {
        next.reverse();
    }
    let mut breaches = vec![];
    for (n, (what, entry)) in next.iter().enumerate() {
        let copy = work.path().join(format!("next-{n}"));
        copy_dir(&full, &copy);
        let mut r = Rdy::open(&copy).expect("the copy opens");
        let end = r.store().log_end();
        let got = r.store_mut().put_foreign(entry, &[]);
        let grew = r.store().log_end() != end;
        r.close().expect("close");
        match got {
            Ok(id) => breaches.push(format!(
                "{what} past {MAX_CHAIN} entries was appended as {id}"
            )),
            Err(e) if grew => breaches.push(format!("{what}: refused ({e}), but the log grew")),
            Err(e) => println!("{NAME}: {what}: refused: {e}"),
        }
        // what is durable: the project reopened
        let r = Rdy::open(&copy).expect("the copy reopens");
        let state = sound_source(&r, &name);
        if state != Ok(head) {
            breaches.push(format!("after the attempt of {what}: {state:?}"));
        }
        r.close().expect("close");
        std::fs::remove_dir_all(&copy).expect("remove the copy");
    }
    no_breach(NAME, &breaches);
}

// ---------------------------------------------------------------------------------------------
// A take over a held landing whose depth is unresolved

/// Lowers the take's landing depth bound on this thread for the guard's life.
struct DepthBound;

impl DepthBound {
    fn set(depth: u64) -> DepthBound {
        set_holder_capacity_for_tests(Some(HolderCapacity {
            landing_depth: depth,
            ..HolderCapacity::DEFAULT
        }));
        DepthBound
    }
}

impl Drop for DepthBound {
    fn drop(&mut self) {
        set_holder_capacity_for_tests(None);
    }
}

/// A source history of `total` landings: its repo id, its landings oldest first, and one upload
/// of the tag at landing `low` and one of the tag at the last.
struct History {
    dir: tempfile::TempDir,
    root: PathBuf,
    landings: Vec<Hash>,
    low: (PathBuf, UploadTarget),
    high: (PathBuf, UploadTarget),
}

fn history(low: usize, total: usize) -> History {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().join("source");
    let mut r = Rdy::init(&root, "rdy-standard").expect("init");
    let mut landings = vec![];
    let mut uploads = vec![];
    for n in 1..=total {
        landings.push(land_doc(&mut r, &format!("doc-{n}")));
        if n == low || n == total {
            let name = format!("v{n}.0.0");
            r.tag(&approver(), &name, None, None).expect("tag");
            r.seal_open().expect("seal");
            let (.., tag) = r
                .store()
                .tags()
                .expect("tags")
                .into_iter()
                .find(|(t, ..)| *t == name)
                .expect("the new tag");
            let path = dir.path().join(format!("{name}.rdysync"));
            let out = File::create(&path).expect("the upload file");
            rdy_engine::stream_export::write(&r.read(), tag.id(), &Default::default(), out)
                .expect("export the tag");
            uploads.push((
                path,
                UploadTarget {
                    tag: name,
                    landing: tag.landing,
                },
            ));
        }
    }
    r.close().expect("close");
    let high = uploads.pop().expect("the high upload");
    let low = uploads.pop().expect("the low upload");
    History {
        dir,
        root,
        landings,
        low,
        high,
    }
}

impl History {
    /// A new holder `name` of the source's repo that holds the records of the source's landings
    /// `held` (1 is the oldest) and nothing else of its history: the first waits for its `prev`,
    /// which the holder lacks, and each next one waits on the one before it.
    fn holder(&self, name: &str, held: std::ops::Range<usize>) -> Rdy {
        let source = Rdy::open(&self.root).expect("the source opens");
        let repo = source.store().repo_id().expect("read").expect("a repo id");
        let mut h = Rdy::create_holder(&self.dir.path().join(name), repo).expect("a holder");
        for n in held.clone() {
            let id = self.landings[n - 1];
            let rec = source.store().landing(&id).expect("the source's landing");
            let put = h
                .store_mut()
                .put_landing_for_tests(&rec)
                .expect("the held landing");
            assert_eq!(put, id, "the held record is the source's landing {n}");
        }
        h.seal_open().expect("seal");
        source.close().expect("close");
        for n in held {
            assert_eq!(
                depth_of(&h, &self.landings[n - 1]),
                None,
                "landing {n} waits"
            );
        }
        h
    }
}

fn depth_of(h: &Rdy, landing: &Hash) -> Option<u64> {
    h.store()
        .reader()
        .landing_depth(landing)
        .expect("the index")
}

fn take(h: &mut Rdy, upload: &(PathBuf, UploadTarget)) -> Result<(), RdyError> {
    let file = File::open(&upload.0).expect("the upload");
    rdy_engine::stream_take::take(h, &[file], upload.1.clone()).map(|_| ())
}

/// The holder check at landing depth `bound`.
fn check_at(h: &Rdy, bound: u64) -> Result<(), StoreError> {
    h.store()
        .reader()
        .check_holder_bounded_for_tests(
            bound as usize,
            HolderCapacity::DEFAULT.objects as usize,
            HolderCapacity::DEFAULT.edges as usize,
        )
        .map(|_| ())
}

/// The held block and what is left above it, for a history of `total` landings under `bound`,
/// with at most `bound` landings below the block and at most `bound` above it. With `above`
/// false the block ends at the tip: the take only supplies the missing `prev`.
fn held_block(rng: &mut Rng, bound: usize, total: usize, above: bool) -> std::ops::Range<usize> {
    if above {
        let below = 1 + rng.below(bound.min(total - 2));
        let rest = 1 + rng.below(bound.min(total - below - 1));
        below + 1..total - rest + 1
    } else {
        let below = 1 + rng.below(bound.min(total - 1));
        below + 1..total + 1
    }
}

/// A holder keeps the landing depth bound its check reads: a take never leaves it with a chain
/// past the bound, also when held landings wait for a `prev` (their depth is not known yet) and
/// the take brings that `prev`, or builds on them. The take is refused and writes nothing.
#[test]
fn hold_corrupt_unresolved_prev_counts_toward_depth() {
    const NAME: &str = "hold_corrupt_unresolved_prev_counts_toward_depth";
    let _time = RunTime::of(NAME);
    let mut rng = holdout::scenario(NAME);
    // a store that writes no snapshot delta: a landing's record then stands alone, so a test can
    // hold it before its `prev`
    let _writer = rdy_store::format::legacy_writer_for_tests();
    let mut breaches = vec![];
    for trial in 0..6 {
        let above = trial % 2 == 1;
        let bound = 4 + rng.below(9);
        let total = bound + 1 + rng.below(bound);
        let src = history(bound, total);
        let held = held_block(&mut rng, bound, total, above);
        let fits = held_block(&mut rng, bound, bound, above);
        let tag = format!(
            "trial {trial}: bound {bound}, {total} landings, held {}..={}",
            held.start,
            held.end - 1
        );
        println!(
            "{NAME}: {tag}; at the bound, held {}..={}",
            fits.start,
            fits.end - 1
        );
        let _bound = DepthBound::set(bound as u64);
        // control: a holder with nothing held refuses the over-deep upload by the bound
        {
            let mut h = src.holder("plain", 1..1);
            let e = take(&mut h, &src.high).expect_err("the over-deep upload");
            assert_eq!(
                (e.code, e.message.as_str()),
                (
                    "E_LIMIT",
                    format!("holder check exceeds {bound} landing depth").as_str()
                ),
                "{tag}"
            );
        }
        // control: a take that resolves held landings within the bound leaves a holder that the
        // check passes; a build may also refuse it by the bound, and then writes nothing
        {
            let mut h = src.holder("fits", fits);
            let end = h.store().log_end();
            match take(&mut h, &src.low) {
                Ok(()) => {
                    assert_eq!(
                        depth_of(&h, &src.low.1.landing),
                        Some(bound as u64),
                        "{tag}"
                    );
                    check_at(&h, bound as u64)
                        .unwrap_or_else(|e| panic!("{tag}: at the bound: {e}"));
                }
                Err(e) => {
                    assert_eq!(
                        (e.code, h.store().log_end()),
                        ("E_LIMIT", end),
                        "{tag}: {e:?}"
                    );
                    println!("{NAME}: {tag}: a take within the bound is refused too");
                }
            }
        }
        let mut h = src.holder("deep", held);
        let end = h.store().log_end();
        match take(&mut h, &src.high) {
            Ok(()) => {
                let check = check_at(&h, bound as u64);
                let limit = check
                    .as_ref()
                    .err()
                    .and_then(holder_check_limit)
                    .map(str::to_string);
                breaches.push(format!(
                    "{tag}: the take was accepted; the tip is now at depth {:?}; the holder \
                     check at {bound} gives {}",
                    depth_of(&h, &src.high.1.landing),
                    limit.map_or_else(
                        || format!("{:?}", check.map_err(|e| e.to_string())),
                        |l| format!("`holder check exceeds {l}`")
                    )
                ));
            }
            Err(e) if e.code != "E_LIMIT" => {
                breaches.push(format!("{tag}: refused, but not by a bound: {e:?}"));
            }
            Err(e) if h.store().log_end() != end => {
                breaches.push(format!("{tag}: refused ({e:?}), but the log grew"));
            }
            Err(e) => println!("{NAME}: {tag}: refused: {} {}", e.code, e.message),
        }
    }
    no_breach(NAME, &breaches);
}
