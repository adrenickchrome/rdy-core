//! r6804: damage that a take's committed batch follows, with no index, refuses the open.
//!
//! A take writes the batch it receives as one sealed batch, and a dropped frame of that batch
//! is a hole: its header and zeros (D-4YRQ4). With `index.redb` gone, the open finds the end of
//! the acknowledged log by the marker rule alone. Damage in an earlier batch stops that scan, and
//! the committed batch behind it holds zeros that only a removal authorizes. The ruling: that
//! open refuses; it cuts nothing, changes no byte and writes no quarantine file, and its refusal
//! names the segment and the offset of the damage. The read-only open refuses the same way. Damage
//! in the last batch, with no committed batch after it, is still a torn tail.
//!
//! The matrix: a holder store (`take_batches`) and a project store (`take_fetched`); the zeros'
//! authority in the same later batch, in an earlier batch before the damage, or in a carried
//! record; two committed batches after the damage, the zeros in the second; and the damage in a
//! frame header, in a payload, or in the batch marker.
use crate::carried_fixture;
use crate::redaction_fixture;

use carried_fixture::{
    Framed, HEADER, block_residue, change_residue, copy_store, find, framed_at, load, log_bytes,
    record, span,
};
use rdy_model::redaction::RedactTarget;
use rdy_model::*;
use rdy_store::closure::{END_OF_LOG, StoreSource, closure, write_batch};
use rdy_store::kinds::{self, BatchCommit, batch_digest};
use rdy_store::segment::{Location, seg_path};
use rdy_store::sync_stream::{StreamHeader, StreamPurpose};
use rdy_store::take_batch::FetchTarget;
use rdy_store::{Store, StoreError, StoreReader};
use redaction_fixture::{FixtureOptions, Proof, RequestSpec, authorized_batch_fixture};
use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

fn prov(actor: &str, role: Role) -> Provenance {
    Provenance {
        actor: actor.into(),
        run: None,
        role,
        at_ms: 1,
    }
}

fn block(id: &str, body: &str) -> Block {
    Block {
        id: BlockId::parse(id).unwrap(),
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
        provenance: prov("agent:w", Role::Writer),
        justification: None,
        message: String::new(),
        links: ChangeLinks::default(),
        read_identity: None,
    }
}

/// The source project (closed): a kept block landed as `l0` and tagged `v0` and `v0b`, then a
/// secret block and another block, landed as `l1` and tagged `v1`.
struct Src {
    dir: tempfile::TempDir,
    path: PathBuf,
    kept: Block,
    secret: Block,
    other: Block,
    change: Change,
    change_id: Hash,
    l0: Hash,
    l1: Hash,
    v0: Hash,
    v0b: Hash,
    v1: Hash,
}

fn source() -> Src {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("src");
    let mut s = Store::create(&path).unwrap();
    let writer = prov("agent:w", Role::Writer);
    let human = prov("human:alice", Role::Approver);
    let tag = |s: &mut Store, name: &str, landing: Hash| {
        s.put_tag(&Tag {
            name: name.into(),
            landing,
            message: None,
            tagged_by: human.clone(),
        })
        .unwrap()
    };
    let kept = block("b-00003", "kept text");
    s.commit_to_view(
        "work",
        change(vec![Op::Create {
            block: kept.clone(),
        }]),
    )
    .unwrap();
    let p0 = s.propose("work", "kept", writer.clone()).unwrap();
    let l0 = s.land(&p0, human.clone()).unwrap();
    let v0 = tag(&mut s, "v0", l0);
    let v0b = tag(&mut s, "v0b", l0);
    let secret = block("b-00001", "canary alpha secret");
    let other = block("b-00002", "other text");
    let change_id = s
        .commit_to_view(
            "work",
            change(vec![
                Op::Create {
                    block: secret.clone(),
                },
                Op::Create {
                    block: other.clone(),
                },
            ]),
        )
        .unwrap();
    let stored = s.change(&change_id).unwrap();
    let p1 = s.propose("work", "secret", writer).unwrap();
    let l1 = s.land(&p1, human.clone()).unwrap();
    let v1 = tag(&mut s, "v1", l1);
    drop(s);
    Src {
        dir,
        path,
        kept,
        secret,
        other,
        change: stored,
        change_id,
        l0,
        l1,
        v0,
        v0b,
        v1,
    }
}

impl Src {
    /// A new directory beside the source.
    fn at(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn targets(&self) -> Vec<RedactTarget> {
        vec![RedactTarget::Version {
            id: self.secret.id.clone(),
            version: self.secret.version_hash(),
        }]
    }

    /// A copy of the source where a person removed the secret.
    fn removed(&self) -> PathBuf {
        let removed = self.at("removed");
        copy_store(&self.path, &removed);
        authorized_batch_fixture(
            &removed,
            &[RequestSpec::new("work", self.targets()).at(60)],
            &FixtureOptions::approved(Proof::local_human()),
        );
        drop(Store::open(&removed).unwrap());
        removed
    }

    fn repo(&self) -> RepoId {
        let s = Store::open(&self.path).unwrap();
        s.repo_id().unwrap().unwrap()
    }
}

/// The closure of `tag` in `reader`, written as one sync batch.
fn tag_stream(reader: &StoreReader, tag: Hash) -> Vec<u8> {
    let c = closure(reader, tag, &Default::default()).unwrap();
    let header = StreamHeader::tag_history(
        rdy_store::format::baseline_features(),
        reader.repo_id().unwrap().unwrap(),
        tag,
        c.prerequisites,
    );
    let mut source = StoreSource {
        reader,
        end: END_OF_LOG,
    };
    write_batch(&mut source, &header, &c.records, Vec::new())
        .unwrap()
        .0
}

fn incoming(
    _: &mut dyn rdy_store::sync_proof::ObjectSource,
    _: &rdy_store::take_batch::UploadFacts,
) -> Result<rdy_store::take_batch::TagChoice, rdy_store::stream_error::StreamError> {
    Ok(rdy_store::take_batch::TagChoice::Incoming)
}

/// The holder at `holder` takes the history of `tag` from the closed store at `from`, and
/// returns its log's end after the take.
fn take_from(from: &Path, holder: &Path, tag: Hash, file: &Path) -> Location {
    let s = Store::open(from).unwrap();
    let r = s.reader();
    std::fs::write(file, tag_stream(&r, tag)).unwrap();
    let t: Tag = r.get_typed(kinds::TAG, &tag).unwrap();
    drop(r);
    drop(s);
    let mut h = Store::open(holder).unwrap();
    h.take_batches(
        &[std::fs::File::open(file).unwrap()],
        &rdy_store::take_batch::UploadTarget {
            tag: t.name,
            landing: t.landing,
        },
        incoming,
    )
    .unwrap();
    h.log_end()
}

/// The canon history of `root` less `base`'s closure in `reader`, written as one sync batch.
fn canon_stream(reader: &StoreReader, root: Hash, base: Option<Hash>) -> Vec<u8> {
    let p = rdy_store::closure::prepared_history_closure_before(
        reader,
        StreamPurpose::CanonHistory,
        root,
        &BTreeSet::new(),
        base,
        END_OF_LOG,
    )
    .unwrap();
    let header = StreamHeader::canon_history(
        p.history.features,
        reader.repo_id().unwrap().unwrap(),
        root,
        p.history.prerequisites,
    );
    let mut source = StoreSource {
        reader,
        end: END_OF_LOG,
    };
    write_batch(&mut source, &header, &p.history.records, Vec::new())
        .unwrap()
        .0
}

/// The project at `project` fetches the canon history of `root` (less `base`'s) from the
/// closed store at `from`, and returns its log's end after the fetch.
fn fetch_from(
    from: &Path,
    project: &Path,
    root: Hash,
    base: Option<Hash>,
    file: &Path,
) -> Location {
    let s = Store::open(from).unwrap();
    std::fs::write(file, canon_stream(&s.reader(), root, base)).unwrap();
    drop(s);
    let mut p = Store::open(project).unwrap();
    p.take_fetched::<Infallible>(
        &[std::fs::File::open(file).unwrap()],
        &FetchTarget {
            remote: "origin".into(),
            url: "https://127.0.0.1/r/demo".into(),
            purpose: StreamPurpose::CanonHistory,
            root,
            view: None,
        },
        |_, _| Ok(()),
    )
    .unwrap();
    p.log_end()
}

/// The dropped CHANGE frame the take of `l1` from the removed copy wrote at `dir`: an
/// encoding-1 CHANGE with an all-zero payload.
fn dropped_change(src: &Src, dir: &Path) -> Framed {
    let c = find(&framed_at(dir), kinds::CHANGE, src.change_id);
    let seg = &log_bytes(dir)[&seg_name(c.loc.segment)];
    let raw = seg[c.loc.offset as usize + 4];
    assert_eq!(rdy_store::codec::logical_kind(raw), kinds::CHANGE);
    assert_ne!(raw, kinds::CHANGE, "an encoding-1 CHANGE");
    let start = (c.loc.offset + HEADER) as usize;
    assert!(
        seg[start..start + c.len as usize].iter().all(|b| *b == 0),
        "the take wrote the change as zeros"
    );
    c
}

fn seg_name(segment: u32) -> String {
    format!("seg-{segment:06}.log")
}

/// The layout of a store a row damages: its path, the frames of its log, and the start and end
/// of each batch the rows name.
struct Laid {
    path: PathBuf,
    frames: Vec<Framed>,
    /// The end of the batch the damage goes in.
    damaged_end: Location,
}

/// A holder that took `v0` from the source, then `v1` from the removed copy: the second take's
/// batch holds the secret's CHANGE as zeros that an apply of the same batch authorizes. With
/// `between`, it took `v0b` (its own small batch) between them.
fn holder_takes(src: &Src, between: bool) -> Laid {
    let removed = src.removed();
    let holder = src.at("holder");
    drop(Store::create_holder(&holder, src.repo()).unwrap());
    let first_end = take_from(&src.path, &holder, src.v0, &src.at("v0.rdysync"));
    let middle_end =
        between.then(|| take_from(&src.path, &holder, src.v0b, &src.at("v0b.rdysync")));
    take_from(&removed, &holder, src.v1, &src.at("v1.rdysync"));
    let c = dropped_change(src, &holder);
    assert!(
        c.loc >= middle_end.unwrap_or(first_end),
        "the change came with the last take"
    );
    Laid {
        frames: framed_at(&holder),
        path: holder,
        damaged_end: first_end,
    }
}

/// A project that fetched canon `l0` from the source, then `l1` from the removed copy: the
/// second fetch's batch holds the secret's CHANGE as zeros that the apply it fetched in the same
/// batch authorizes.
fn project_fetches(src: &Src) -> Laid {
    let removed = src.removed();
    let project = src.at("project");
    drop(Store::create_fork_project(&project, src.repo()).unwrap());
    let first_end = fetch_from(&src.path, &project, src.l0, None, &src.at("l0.rdysync"));
    fetch_from(
        &removed,
        &project,
        src.l1,
        Some(src.l0),
        &src.at("l1.rdysync"),
    );
    let c = dropped_change(src, &project);
    assert!(c.loc >= first_end, "the change came with the second fetch");
    Laid {
        frames: framed_at(&project),
        path: project,
        damaged_end: first_end,
    }
}

/// Appends to the closed store at `dir` one sealed batch that holds a copy of frame `f`: its
/// header (raw kind included) and an all-zero payload. Returns where the copy went.
fn append_zero_copy(dir: &Path, f: &Framed) -> Location {
    append_zero_batch(dir, f, Close::Marker)
}

/// How [`append_zero_batch`] closes the copy it appends.
#[derive(Clone, Copy, Debug)]
enum Close {
    /// A hash-valid marker whose start, frame count and digest match the copy: a complete
    /// candidate batch.
    Marker,
    /// That marker with its last payload byte flipped: its hash does not match.
    BrokenMarker,
    /// A hash-valid marker whose digest names a different frame hash: its chain does not match.
    WrongDigest,
    /// No marker at all.
    None,
}

/// Appends to the closed store at `dir` a copy of frame `f` (its header, raw kind included, and
/// an all-zero payload), closed as `close` says. Returns where the copy went.
fn append_zero_batch(dir: &Path, f: &Framed, close: Close) -> Location {
    let name = seg_name(f.loc.segment);
    let seg = log_bytes(dir)[&name].clone();
    let at = seg.len() as u64;
    let header = &seg[f.loc.offset as usize..(f.loc.offset + HEADER) as usize];
    let hash = Hash(header[5..37].try_into().unwrap());
    let mut bytes = header.to_vec();
    bytes.extend(std::iter::repeat_n(0u8, f.len as usize));
    let named = match close {
        Close::WrongDigest => Hash::of(b"another frame"),
        _ => hash,
    };
    let marker = postcard::to_allocvec(&BatchCommit {
        start: Location {
            segment: f.loc.segment,
            offset: at,
        },
        frames: 1,
        digest: batch_digest([&named]),
    })
    .unwrap();
    if !matches!(close, Close::None) {
        let mut sealed = marker.clone();
        if matches!(close, Close::BrokenMarker) {
            *sealed.last_mut().unwrap() ^= 0x01;
        }
        bytes.extend_from_slice(&(marker.len() as u32).to_le_bytes());
        bytes.push(kinds::BATCH_COMMIT);
        bytes.extend_from_slice(&Hash::of(&marker).0);
        bytes.extend_from_slice(&sealed);
    }
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("segments").join(&name))
        .unwrap();
    file.write_all(&bytes).unwrap();
    file.sync_all().unwrap();
    Location {
        segment: f.loc.segment,
        offset: at,
    }
}

/// Where a row damages a frame.
#[derive(Clone, Copy, Debug)]
enum Damage {
    /// A byte of the frame header's hash.
    Header,
    /// The first byte of the frame's payload.
    Payload,
    /// The last payload byte of the marker of the batch that holds the frame.
    Marker,
}

/// XORs the byte at absolute `offset` of segment `segment` of the closed store at `dir` with 1.
fn flip(dir: &Path, segment: u32, offset: u64) {
    let path = dir.join("segments").join(seg_name(segment));
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let byte =
        std::fs::read(dir.join("segments").join(seg_name(segment))).unwrap()[offset as usize];
    file.seek(SeekFrom::Start(offset)).unwrap();
    file.write_all(&[byte ^ 0x01]).unwrap();
    file.sync_all().unwrap();
}

/// The offset and payload length of the first batch marker at or after frame start `from` of
/// segment bytes `seg`, walked frame by frame by their headers.
fn marker_after(seg: &[u8], from: u64) -> (u64, u64) {
    let mut at = from as usize;
    loop {
        let len = u32::from_le_bytes(seg[at..at + 4].try_into().unwrap()) as usize;
        if seg[at + 4] == kinds::BATCH_COMMIT {
            return (at as u64, len as u64);
        }
        at += HEADER as usize + len;
    }
}

/// Damages frame `f` of the closed store at `dir` as `how` says, removes its index, and returns
/// where the damage starts: the place the refusal names.
fn damage(dir: &Path, f: &Framed, how: Damage) -> Location {
    let stop = damage_bytes(dir, f, how);
    std::fs::remove_file(dir.join("index.redb")).unwrap();
    stop
}

/// [`damage`], keeping the index.
fn damage_bytes(dir: &Path, f: &Framed, how: Damage) -> Location {
    let seg = log_bytes(dir)[&seg_name(f.loc.segment)].clone();
    let stop = match how {
        Damage::Header => {
            flip(dir, f.loc.segment, f.loc.offset + 5);
            f.loc.offset
        }
        Damage::Payload => {
            flip(dir, f.loc.segment, f.loc.offset + HEADER);
            f.loc.offset
        }
        Damage::Marker => {
            let (m, len) = marker_after(&seg, f.loc.offset);
            flip(dir, f.loc.segment, m + HEADER + len - 1);
            m
        }
    };
    Location {
        segment: f.loc.segment,
        offset: stop,
    }
}

/// The quarantine files in the store's segment directory.
fn torn_files(dir: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir.join("segments"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".torn-"))
        .collect();
    out.sort();
    out
}

/// The open of the damaged store at `dir`, with no index, refuses: nothing is cut, no byte
/// changes, no quarantine file appears, and the refusal names the segment and offset `stop`.
/// The read-only open refuses the same way and writes nothing.
fn assert_refused(dir: &Path, stop: Location) {
    assert!(!dir.join("index.redb").exists(), "no index");
    assert_refused_whatever_index(dir, stop);
}

/// [`assert_refused`], with or without the index.
fn assert_refused_whatever_index(dir: &Path, stop: Location) {
    let before = log_bytes(dir);
    let lengths = |m: &BTreeMap<String, Vec<u8>>| {
        m.iter()
            .map(|(k, v)| (k.clone(), v.len()))
            .collect::<Vec<_>>()
    };
    let opened = Store::open(dir).map(drop);
    assert_eq!(lengths(&log_bytes(dir)), lengths(&before), "nothing is cut");
    assert!(log_bytes(dir) == before, "no acknowledged byte changes");
    assert_eq!(torn_files(dir), Vec::<String>::new(), "no quarantine");
    let e = opened.expect_err("damage a committed take's batch follows");
    let at = stop.offset;
    let want = format!(
        "corruption at offset {at} in {} damages acknowledged data; refusing to truncate. Frames before offset {at} are intact: move the damaged segment aside or restore it from backup, then reopen",
        seg_path(&dir.join("segments"), stop.segment).display()
    );
    assert!(matches!(e, StoreError::Io(_)), "{e:?}");
    assert!(e.to_string().contains(&want), "{e}");
    let ro = Store::open_source_read_only(dir).map(drop);
    let e = ro.expect_err("the read-only open refuses too");
    assert!(matches!(e, StoreError::Io(_)), "{e:?}");
    assert!(e.to_string().contains(&want), "{e}");
    assert!(
        log_bytes(dir) == before,
        "the read-only open changes nothing"
    );
    assert_eq!(torn_files(dir), Vec::<String>::new(), "no quarantine");
}

/// The kept block's frame, in the first take's batch.
fn kept_frame(src: &Src, laid: &Laid) -> Framed {
    let kept = find(&laid.frames, kinds::BLOCK, src.kept.version_hash());
    assert!(
        kept.loc < laid.damaged_end,
        "the kept block is in the damaged batch"
    );
    kept
}

/// A holder: damage `how` in the first take's batch, the zeros and their apply in the second.
fn holder_row(how: Damage) {
    let src = source();
    let laid = holder_takes(&src, false);
    let stop = damage(&laid.path, &kept_frame(&src, &laid), how);
    assert_refused(&laid.path, stop);
}

/// A project: damage `how` in the first fetch's batch, the zeros and their apply in the second.
fn project_row(how: Damage) {
    let src = source();
    let laid = project_fetches(&src);
    let stop = damage(&laid.path, &kept_frame(&src, &laid), how);
    assert_refused(&laid.path, stop);
}

#[test]
fn r6804_take_damage_refuses_holder_header() {
    holder_row(Damage::Header);
}

#[test]
fn r6804_take_damage_refuses_holder_payload() {
    holder_row(Damage::Payload);
}

#[test]
fn r6804_take_damage_refuses_holder_marker() {
    holder_row(Damage::Marker);
}

#[test]
fn r6804_take_damage_refuses_project_header() {
    project_row(Damage::Header);
}

#[test]
fn r6804_take_damage_refuses_project_payload() {
    project_row(Damage::Payload);
}

#[test]
fn r6804_take_damage_refuses_project_marker() {
    project_row(Damage::Marker);
}

/// The holder took `v0`, `v0b` and `v1` (from the removed copy): the apply that authorizes the
/// secret's CHANGE is in `v1`'s batch. The damage goes in a later batch, `v1b`'s, and the zeros
/// past it are a copy of that CHANGE in one more committed batch, which the earlier apply
/// authorizes by its logical tuple.
fn holder_apply_before(how: Damage) {
    let src = source();
    let removed = src.removed();
    let holder = src.at("holder");
    drop(Store::create_holder(&holder, src.repo()).unwrap());
    take_from(&src.path, &holder, src.v0, &src.at("v0.rdysync"));
    let apply_end = take_from(&removed, &holder, src.v1, &src.at("v1.rdysync"));
    // a new tag on l1 in the removed copy: its take is a batch after the apply's
    let v1b = {
        let mut s = Store::open(&removed).unwrap();
        let t = s
            .put_tag(&Tag {
                name: "v1b".into(),
                landing: src.l1,
                message: None,
                tagged_by: prov("human:alice", Role::Approver),
            })
            .unwrap();
        drop(s);
        t
    };
    let damaged_end = take_from(&removed, &holder, v1b, &src.at("v1b.rdysync"));
    let c = dropped_change(&src, &holder);
    assert!(c.loc < apply_end, "the apply's batch holds the first zeros");
    let copy = append_zero_copy(&holder, &c);
    assert!(copy >= damaged_end);
    // the copy is authorized: the store opens whole, with no index
    std::fs::remove_file(holder.join("index.redb")).unwrap();
    let frames = framed_at(&holder);
    assert!(
        frames
            .iter()
            .any(|f| f.loc == copy && f.hash == src.change_id),
        "the copy is a frame of the log"
    );
    let tag = find(&frames, kinds::TAG, v1b);
    assert!(tag.loc >= apply_end && tag.loc < damaged_end, "v1b's batch");
    let stop = damage(&holder, &tag, how);
    assert_refused(&holder, stop);
}

#[test]
fn r6804_take_damage_refuses_holder_apply_before_the_damage() {
    holder_apply_before(Damage::Payload);
}

#[test]
fn r6804_take_damage_refuses_holder_apply_before_the_damage_marker() {
    holder_apply_before(Damage::Marker);
}

/// Two committed batches after the damage, the zeros in the second: the holder took `v0`
/// (damaged), then `v0b`, then `v1` from the removed copy.
#[test]
fn r6804_take_damage_refuses_holder_two_batches_after() {
    let src = source();
    let laid = holder_takes(&src, true);
    let stop = damage(&laid.path, &kept_frame(&src, &laid), Damage::Marker);
    assert_refused(&laid.path, stop);
}

/// The carried record's spans of the secret's block and CHANGE frames in `frames`.
fn carried_record(src: &Src, frames: &[Framed]) -> rdy_model::redaction::RedactionCarried {
    let secret = find(frames, kinds::BLOCK, src.secret.version_hash());
    let c = find(frames, kinds::CHANGE, src.change_id);
    let mut spans = vec![
        span(&secret, Some(&block_residue(&src.secret)), false),
        span(&c, Some(&change_residue(&src.change)), false),
    ];
    spans.sort_by_key(|s| s.place);
    record(src.targets(), spans)
}

fn residues(src: &Src) -> Vec<rdy_model::redaction::RedactionResidue> {
    vec![block_residue(&src.secret), change_residue(&src.change)]
}

/// A holder that took `v0` and then `v1` from the source, loaded with a carried record of the
/// secret's frames: `v1`'s batch holds them as zeros, and the carried batch at the end
/// accounts for them. The damage goes in `v0`'s batch.
#[test]
fn r6804_take_damage_refuses_holder_carried_record() {
    let src = source();
    let holder = src.at("holder");
    drop(Store::create_holder(&holder, src.repo()).unwrap());
    let first_end = take_from(&src.path, &holder, src.v0, &src.at("v0.rdysync"));
    take_from(&src.path, &holder, src.v1, &src.at("v1.rdysync"));
    let rec = carried_record(&src, &framed_at(&holder));
    let to = src.at("holder-carried");
    load(&holder, &to, &residues(&src), std::slice::from_ref(&rec)).unwrap();
    let frames = framed_at(&to);
    let kept = find(&frames, kinds::BLOCK, src.kept.version_hash());
    assert!(kept.loc < first_end, "the kept block is in v0's batch");
    let stop = damage(&to, &kept, Damage::Marker);
    assert_refused(&to, stop);
}

/// A project loaded from the source with a carried record of the secret's frames: the batch of
/// the change that wrote them holds them as zeros, and the carried batch at the end accounts
/// for them. The damage goes in the kept block's batch.
#[test]
fn r6804_take_damage_refuses_project_carried_record() {
    let src = source();
    let rec = carried_record(&src, &framed_at(&src.path));
    let to = src.at("project-carried");
    load(&src.path, &to, &residues(&src), std::slice::from_ref(&rec)).unwrap();
    let frames = framed_at(&to);
    let kept = find(&frames, kinds::BLOCK, src.kept.version_hash());
    let secret = find(&frames, kinds::BLOCK, src.secret.version_hash());
    assert!(kept.loc < secret.loc);
    let stop = damage(&to, &kept, Damage::Marker);
    assert_refused(&to, stop);
}

/// The control: damage in the last take's batch, with no committed batch after it, is a torn
/// tail. The hole its apply authorizes does not make a damaged batch whole: the open
/// quarantines the batch and cuts the log at the first take's end.
#[test]
fn r6804_damage_in_the_last_batch_is_a_torn_tail() {
    for how in [Damage::Header, Damage::Payload, Damage::Marker] {
        let src = source();
        let laid = holder_takes(&src, false);
        let other = find(&laid.frames, kinds::BLOCK, src.other.version_hash());
        assert!(
            other.loc >= laid.damaged_end,
            "{how:?}: the second take's batch"
        );
        damage(&laid.path, &other, how);
        let name = seg_name(other.loc.segment);
        let before = log_bytes(&laid.path)[&name].clone();
        let s = Store::open(&laid.path).unwrap();
        assert_eq!(
            s.log_end(),
            laid.damaged_end,
            "{how:?}: the log ends at the first take"
        );
        drop(s);
        let cut = laid.damaged_end.offset as usize;
        let after = &log_bytes(&laid.path)[&name];
        assert_eq!(after.len(), cut, "{how:?}: cut at the first take's end");
        assert!(
            after[..] == before[..cut],
            "{how:?}: only the torn tail is cut"
        );
        let torn = torn_files(&laid.path);
        assert_eq!(torn, vec![format!("{name}.torn-{cut}")], "{how:?}");
        let q = std::fs::read(laid.path.join("segments").join(&torn[0])).unwrap();
        assert!(
            q[..] == before[cut..],
            "{how:?}: the quarantine holds the tail"
        );
    }
}

// r6902: zero content after a torn batch. The open's tail check counts a whole frame with an
// all-zero payload as a frame of a candidate batch (a hole reads as zeros), so a complete
// candidate batch of zeros that nothing authorizes, behind damage in what would otherwise be the
// last batch, makes the open refuse rather than cut. The ruling is preservation: that refusal is
// conservative and stays; the zeros authorize no read; and without a valid later marker and
// chain the damage is still a torn tail.

/// The store an r6902 row builds.
#[derive(Clone, Copy, Debug)]
enum Kind {
    Holder,
    Project,
}

/// A store with no removal, so no erasure authority: its path, its frames, and the ends of its
/// two batches.
struct Plain {
    path: PathBuf,
    frames: Vec<Framed>,
    /// The end of the first batch.
    first_end: Location,
    /// The end of the second and last batch: the end of the log.
    end: Location,
}

/// A holder that took `v0` and then `v1` from the source, or a project that fetched canon `l0`
/// and then `l1` from it. The second batch holds the other block and the secret's CHANGE whole.
fn plain_store(src: &Src, kind: Kind) -> Plain {
    let (path, first_end, end) = match kind {
        Kind::Holder => {
            let holder = src.at("holder");
            drop(Store::create_holder(&holder, src.repo()).unwrap());
            let first_end = take_from(&src.path, &holder, src.v0, &src.at("v0.rdysync"));
            let end = take_from(&src.path, &holder, src.v1, &src.at("v1.rdysync"));
            (holder, first_end, end)
        }
        Kind::Project => {
            let project = src.at("project");
            drop(Store::create_fork_project(&project, src.repo()).unwrap());
            let first_end = fetch_from(&src.path, &project, src.l0, None, &src.at("l0.rdysync"));
            let end = fetch_from(
                &src.path,
                &project,
                src.l1,
                Some(src.l0),
                &src.at("l1.rdysync"),
            );
            (project, first_end, end)
        }
    };
    Plain {
        frames: framed_at(&path),
        path,
        first_end,
        end,
    }
}

impl Plain {
    /// The other block's frame: in the second batch, the one the damage goes in.
    fn other(&self, src: &Src) -> Framed {
        let other = find(&self.frames, kinds::BLOCK, src.other.version_hash());
        assert!(other.loc >= self.first_end, "the second batch");
        other
    }

    /// The secret's CHANGE frame, held whole: the frame the zero copy copies.
    fn change(&self, src: &Src) -> Framed {
        let c = find(&self.frames, kinds::CHANGE, src.change_id);
        let seg = &log_bytes(&self.path)[&seg_name(c.loc.segment)];
        let start = (c.loc.offset + HEADER) as usize;
        assert!(
            seg[start..start + c.len as usize].iter().any(|b| *b != 0),
            "the change is held whole: nothing authorizes zeros for it"
        );
        c
    }

    /// Appends the zero copy of the secret's CHANGE, closed as `close` says, right at the end
    /// of the log.
    fn append_zeros(&self, src: &Src, close: Close) -> Location {
        let copy = append_zero_batch(&self.path, &self.change(src), close);
        assert_eq!(copy, self.end, "the copy follows the last batch");
        copy
    }
}

/// Damage in the last batch, followed by a complete candidate batch (whole frame header, a hash-
/// valid marker whose start, count and digest match) of nonempty zeros that no apply, no
/// earlier removal and no carried record authorizes. The open refuses: it cuts nothing, changes
/// no byte and writes no quarantine file, and it names the damage, not the zeros. The read-only
/// open refuses the same way. With the index kept, its floor is past the damage, and the
/// refusal is the same diagnostic.
#[test]
fn r6902_torn_batch_before_zero_content_refuses_without_cut() {
    for kind in [Kind::Holder, Kind::Project] {
        for how in [Damage::Header, Damage::Payload, Damage::Marker] {
            for keep_index in [false, true] {
                let src = source();
                let st = plain_store(&src, kind);
                let other = st.other(&src);
                st.append_zeros(&src, Close::Marker);
                let stop = if keep_index {
                    damage_bytes(&st.path, &other, how)
                } else {
                    damage(&st.path, &other, how)
                };
                assert!(stop >= st.first_end && stop < st.end, "{kind:?} {how:?}");
                assert_eq!(
                    st.path.join("index.redb").exists(),
                    keep_index,
                    "{kind:?} {how:?}"
                );
                assert_refused_whatever_index(&st.path, stop);
            }
        }
    }
}

/// The zeros alone: the same complete candidate batch of unauthorized zeros, with no damage
/// before it. The tail check's zero rule decides only between a refusal and a cut, and here
/// there is no damage for it to weigh: the redaction bootstrap reaches the zeros, no apply
/// authorizes them, and the scan's hash check stops at them, so they are damage in the last
/// batch. With or without the index, the read-only open ends the log before them and changes
/// nothing; the open quarantines the batch (its bytes kept aside) and cuts the log there. No
/// open ever reads the zeros as the frame their header names.
#[test]
fn r6902_zero_evidence_never_authorizes_a_read() {
    for kind in [Kind::Holder, Kind::Project] {
        for keep_index in [false, true] {
            let src = source();
            let st = plain_store(&src, kind);
            let copy = st.append_zeros(&src, Close::Marker);
            if !keep_index {
                std::fs::remove_file(st.path.join("index.redb")).unwrap();
            }
            let row = format!("{kind:?} index {keep_index}");
            let name = seg_name(copy.segment);
            let before = log_bytes(&st.path)[&name].clone();
            let ro = Store::open_source_read_only(&st.path).unwrap();
            assert_eq!(
                ro.log_end(),
                copy,
                "{row}: read-only, the log ends before the zeros"
            );
            drop(ro);
            assert!(
                log_bytes(&st.path)[&name] == before,
                "{row}: the read-only open changes nothing"
            );
            assert_eq!(torn_files(&st.path), Vec::<String>::new(), "{row}");
            let s = Store::open(&st.path).unwrap();
            assert_eq!(s.log_end(), copy, "{row}: the log ends before the zeros");
            drop(s);
            let cut = copy.offset as usize;
            let after = &log_bytes(&st.path)[&name];
            assert_eq!(after.len(), cut, "{row}: cut at the zeros");
            assert!(
                after[..] == before[..cut],
                "{row}: only the zeros' batch is cut"
            );
            let torn = torn_files(&st.path);
            assert_eq!(torn, vec![format!("{name}.torn-{cut}")], "{row}");
            let q = std::fs::read(st.path.join("segments").join(&torn[0])).unwrap();
            assert!(
                q[..] == before[cut..],
                "{row}: the quarantine keeps the zeros' batch"
            );
            assert!(
                framed_at(&st.path).iter().all(|f| f.loc < copy),
                "{row}: no frame of the log is the zeros"
            );
        }
    }
}

/// The control: the same damage in the last batch, followed by zeros with no valid later marker
/// and chain (a marker whose hash fails, a marker whose digest names another frame, or no
/// marker), is a torn tail. The read-only open ignores the tail and changes nothing; the open
/// quarantines it, zeros included, and cuts the log at the first batch's end.
#[test]
fn r6902_no_later_commit_keeps_torn_tail_rule() {
    let rows = [
        (Close::BrokenMarker, Damage::Header),
        (Close::WrongDigest, Damage::Payload),
        (Close::None, Damage::Marker),
    ];
    for kind in [Kind::Holder, Kind::Project] {
        for (close, how) in rows {
            let src = source();
            let st = plain_store(&src, kind);
            let other = st.other(&src);
            st.append_zeros(&src, close);
            damage(&st.path, &other, how);
            let name = seg_name(other.loc.segment);
            let before = log_bytes(&st.path)[&name].clone();
            let ro = Store::open_source_read_only(&st.path).unwrap();
            assert_eq!(ro.log_end(), st.first_end, "{kind:?} {close:?}: read-only");
            drop(ro);
            assert!(
                log_bytes(&st.path)[&name] == before,
                "{kind:?} {close:?}: the read-only open changes nothing"
            );
            assert_eq!(torn_files(&st.path), Vec::<String>::new());
            let s = Store::open(&st.path).unwrap();
            assert_eq!(s.log_end(), st.first_end, "{kind:?} {close:?}");
            drop(s);
            let cut = st.first_end.offset as usize;
            let after = &log_bytes(&st.path)[&name];
            assert_eq!(after.len(), cut, "{kind:?} {close:?}: cut at the first end");
            assert!(
                after[..] == before[..cut],
                "{kind:?} {close:?}: only the tail"
            );
            let torn = torn_files(&st.path);
            assert_eq!(
                torn,
                vec![format!("{name}.torn-{cut}")],
                "{kind:?} {close:?}"
            );
            let q = std::fs::read(st.path.join("segments").join(&torn[0])).unwrap();
            assert!(
                q[..] == before[cut..],
                "{kind:?} {close:?}: the quarantine holds the tail, zeros included"
            );
        }
    }
}
