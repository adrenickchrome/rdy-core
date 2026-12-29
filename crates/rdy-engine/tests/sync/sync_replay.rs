//! scc3 (D-QCE8M, D-NME32, D-8ZEHP, D-9YAQS, D-3RSCW, D-HVZC9): a pull's second batch. Canon
//! takes the fetched hub tip, and the unpushed local landings replay onto it oldest first, with
//! their authors, tokens, approvals and signatures. A replay that stops keeps its prefix and puts
//! the rest in a `pull-<n>` view the caller owns; the old tip stays readable under `replaced/`.
//! The whole second batch is one batch.
use crate::common;

use ed25519_dalek::Signer as _;
use rdy_engine::alt::{AltMemberInput, AltPick};
use rdy_engine::landing_check::{CheckInputs, LandingCheck, check_landing};
use rdy_engine::pending::{CARD_MAX_TOKENS, ItemKind, PendingQuery};
use rdy_engine::plan::api::{ItemState, PlanAnswerInput, PlanRow};
use rdy_engine::plan::compute::allowed_acts;
use rdy_engine::redaction::RedactInput;
use rdy_engine::replay_test::{ReplayStopCause, replay_test};
use rdy_engine::signature_check::{SignatureCheck, signature_checks};
use rdy_engine::signing_read::signature_line;
use rdy_engine::stream_export;
use rdy_engine::sync_fetch::{self, HubState};
use rdy_engine::sync_replay::{
    self, NO_SYNC_STATE, PULLED, PULLED_WITH_CONFLICTS, PullOutcome, PullRequest, StopReason,
};
use rdy_engine::sync_views;
use rdy_engine::*;
use rdy_model::signature::{Signature, StatementSource, parse_statement, statement};
use rdy_model::*;
use rdy_store::hub_canon::{Replaced, replaced_ref};
use rdy_store::kinds;
use rdy_store::sync_state::{SyncCanon, SyncStep};
use rdy_store::sync_stream::StreamPurpose;
use rdy_store::take_batch::FetchTarget;
use serde_json::{Value, json};
use ssh_encoding::Encode;
use ssh_key::public::{Ed25519PublicKey, KeyData};
use ssh_key::{Algorithm, HashAlg, SshSig};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};

const URL: &str = "https://127.0.0.1:9/r/demo";

fn session(role: Role) -> Session {
    Session {
        actor: if role == Role::Approver {
            "human:founder".into()
        } else {
            "agent:a".into()
        },
        run: if role == Role::Approver {
            None
        } else {
            Some("run-a".into())
        },
        role,
        kind: SessionKind::Human,
    }
}

/// The caller of a pull: a person who owns the `pull-<n>` view.
fn puller() -> Session {
    Session {
        actor: "human:puller".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    }
}

fn write_in(r: &mut Rdy, view: &str, ops: Value, message: &str) -> WriteResult {
    r.write(
        &session(Role::Writer),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: message.into(),
        },
    )
    .unwrap()
}

fn land_view(r: &mut Rdy, view: &str, title: &str, opts: LandOptions) -> Hash {
    let p = r
        .propose(
            &session(Role::Writer),
            view,
            title,
            Some(common::TEST_SUMMARY),
        )
        .unwrap();
    common::confirm_exceptions(r, &session(Role::Approver), &p);
    r.land_with(&session(Role::Approver), &p.id, opts)
        .unwrap()
        .landing
        .parse()
        .unwrap()
}

/// Writes a new doc named `name` in `work` and lands it; returns the landing.
fn land_doc(r: &mut Rdy, name: &str) -> Hash {
    write_in(
        r,
        "work",
        json!([{"op": "create", "type": "doc", "fields": {"name": name, "title": name, "doc_type": "page"}}]),
        name,
    );
    land_view(r, "work", name, LandOptions::default())
}

/// Sets the title of block `id` in `work` and lands it; returns the landing.
fn land_title(r: &mut Rdy, id: &str, title: &str) -> Hash {
    write_in(
        r,
        "work",
        json!([{"op": "update", "id": id, "fields": {"title": title}}]),
        title,
    );
    land_view(r, "work", title, LandOptions::default())
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let p = e.path();
        if p.is_dir() {
            copy_dir(&p, &to.join(e.file_name()));
        } else {
            std::fs::copy(&p, to.join(e.file_name())).unwrap();
        }
    }
}

/// The hub's copy (`hub`) and the local project (`local`) after one shared landing `base`,
/// which holds doc `doc` and its prose `prose`.
struct World {
    dir: tempfile::TempDir,
    hub: Rdy,
    local: Rdy,
    base: Hash,
    doc: String,
    prose: String,
}

fn world() -> World {
    world_after(|_, base| base)
}

/// [`world`], where `more` lands on the hub before the local project is copied from it and
/// returns the shared base.
fn world_after(more: impl FnOnce(&mut Rdy, Hash) -> Hash) -> World {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("hub");
    let mut hub = Rdy::init(&a, "rdy-standard").unwrap();
    let w = write_in(
        &mut hub,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "a", "title": "A", "doc_type": "page"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "scc3-secret-token"}
        ]),
        "seed",
    );
    let base = land_view(&mut hub, "work", "seed", LandOptions::default());
    let base = more(&mut hub, base);
    drop(hub);
    let b = dir.path().join("local");
    copy_dir(&a, &b);
    World {
        hub: Rdy::open(&a).unwrap(),
        local: Rdy::open(&b).unwrap(),
        base,
        doc: w.created["$d"].clone(),
        prose: w.created["$p"].clone(),
        dir,
    }
}

impl World {
    fn repo(&self) -> RepoId {
        self.hub.store().reader().repo_id().unwrap().unwrap()
    }

    /// Records that the hub held local landing `applied` when this project last synced.
    fn applied(&mut self, applied: Hash) {
        let state = SyncCanon {
            repo_id: self.repo(),
            url: URL.into(),
            fetched: Some(applied),
            applied: Some(applied),
            held: None,
        };
        self.local
            .store_mut()
            .write_sync("origin", vec![SyncStep::Canon(state)])
            .unwrap();
    }

    /// Records a sync state with no `applied` tip.
    fn forget_applied(&mut self) {
        let state = SyncCanon {
            repo_id: self.repo(),
            url: URL.into(),
            fetched: None,
            applied: None,
            held: None,
        };
        self.local
            .store_mut()
            .write_sync("origin", vec![SyncStep::Canon(state)])
            .unwrap();
    }

    /// Fetches the hub's canon above `base` into the local project; returns the hub's reply.
    fn fetch(&mut self) -> HubState {
        let tip = self.hub.store().reader().canon_head().unwrap().unwrap();
        let mut out = Vec::new();
        stream_export::write_history(
            &self.hub.read(),
            StreamPurpose::CanonHistory,
            tip,
            Some(self.base),
            &BTreeSet::new(),
            &mut out,
        )
        .unwrap();
        let path: PathBuf = self.dir.path().join("batch");
        std::fs::write(&path, out).unwrap();
        let target = FetchTarget {
            remote: "origin".into(),
            url: URL.into(),
            purpose: StreamPurpose::CanonHistory,
            root: tip,
            view: None,
        };
        sync_fetch::fetch(&mut self.local, &[File::open(&path).unwrap()], &target).unwrap();
        HubState {
            repo_id: Some(self.repo()),
            canon: Some(tip),
        }
    }

    fn pull_with(&mut self, take: bool, strict: bool) -> Result<PullOutcome, RdyError> {
        let hub = self.fetch();
        self.pull_only(hub, take, strict)
    }

    fn pull_only(
        &mut self,
        hub: HubState,
        take: bool,
        strict: bool,
    ) -> Result<PullOutcome, RdyError> {
        sync_replay::pull(
            &mut self.local,
            &puller(),
            &PullRequest {
                remote: "origin".into(),
                hub,
                take,
                strict,
            },
        )
    }

    fn pull(&mut self) -> PullOutcome {
        self.pull_with(false, false).unwrap()
    }

    /// Closes the local project and opens it again.
    fn reopen(&mut self) {
        self.close_local();
        self.local = Rdy::open(&self.dir.path().join("local")).unwrap();
    }

    /// Closes the local project: `local` holds a spare project until it is opened again.
    fn close_local(&mut self) {
        let spare = self.dir.path().join("spare");
        if !spare.exists() {
            drop(Rdy::init(&spare, "rdy-standard").unwrap());
        }
        drop(std::mem::replace(
            &mut self.local,
            Rdy::open(&spare).unwrap(),
        ));
    }

    fn landing(&self, h: &Hash) -> LandingRecord {
        self.local.store().reader().landing(h).unwrap()
    }

    fn canon(&self) -> Option<Hash> {
        self.local.store().reader().canon_head().unwrap()
    }

    fn change(&self, h: &Hash) -> Change {
        self.local.store().reader().change(h).unwrap()
    }

    fn replaced(&self, old: &Hash) -> Option<Replaced> {
        self.local
            .store()
            .reader()
            .get_ref(&replaced_ref(old))
            .unwrap()
            .map(|v| Replaced::decode(&v).unwrap())
    }

    fn applied_tip(&self) -> Option<Hash> {
        self.local
            .store()
            .reader()
            .sync_canon("origin")
            .unwrap()
            .unwrap()
            .applied
    }
}

fn sorted(mut v: Vec<Hash>) -> Vec<Hash> {
    v.sort();
    v
}

fn h(s: &str) -> Hash {
    s.parse().unwrap()
}

/// The canon chain of `r`, oldest first.
fn chain(r: &Rdy) -> Vec<Hash> {
    let reader = r.store().reader();
    let mut out = vec![];
    let mut at = reader.canon_head().unwrap();
    while let Some(l) = at {
        out.push(l);
        at = reader.landing(&l).unwrap().prev;
    }
    out.reverse();
    out
}

// ---- the software signer (test only, fixed in-memory seed) ----

const SEED: [u8; 32] = [0x61; 32];

fn key_data() -> KeyData {
    KeyData::Ed25519(Ed25519PublicKey(
        ed25519_dalek::SigningKey::from_bytes(&SEED)
            .verifying_key()
            .to_bytes(),
    ))
}

fn fingerprint() -> String {
    let mut blob = vec![];
    key_data().encode(&mut blob).unwrap();
    rdy_engine::signing_crypto::blob_fingerprint(&blob)
}

fn sshsig(ns: &str, msg: &[u8]) -> Vec<u8> {
    let data = SshSig::signed_data(ns, HashAlg::Sha512, msg).unwrap();
    let raw = ed25519_dalek::SigningKey::from_bytes(&SEED).sign(&data);
    let sig = ssh_key::Signature::new(Algorithm::Ed25519, raw.to_bytes().to_vec()).unwrap();
    let mut out = vec![];
    SshSig::new(key_data(), ns, HashAlg::Sha512, sig)
        .unwrap()
        .encode(&mut out)
        .unwrap();
    out
}

/// The signature of `source` for `repo`, with subject `subject`.
fn signed(subject: Hash, source: StatementSource<'_>, repo: RepoId) -> Signature {
    let stmt = statement(source, Some(repo), &fingerprint()).unwrap();
    let ns = parse_statement(&stmt).unwrap().namespace().to_string();
    Signature {
        subject,
        sig: sshsig(&ns, &stmt),
        namespace: ns,
        statement: stmt,
        signed_by: Provenance {
            actor: "agent:signer".into(),
            run: Some("s/1".into()),
            role: Role::Approver,
            at_ms: 1_000,
        },
    }
}

fn put_signature(r: &mut Rdy, g: &Signature) -> Hash {
    let id = r.store_mut().put_signature(g).unwrap();
    r.seal_open().unwrap();
    id
}

fn checks(r: &Rdy, l: &Hash) -> Vec<SignatureCheck> {
    signature_checks(&r.read(), l, None).unwrap()
}

fn relayed() -> LandOptions {
    LandOptions {
        strict: false,
        relay: Some(Relay {
            by: ActorRun {
                actor: "agent:relay".into(),
                run: Some("r-9".into()),
            },
            evidence: RelayEvidence {
                quoted: "Yes, land it.".into(),
                session_ref: "chat-1".into(),
                question: Some("Land it?".into()),
            },
        }),
        evidence: Some(ApprovalEvidence {
            kind: EvidenceKind::Text,
            options: vec![],
            choice: None,
            card_hash: None,
        }),
    }
}

// ---- tests ----

/// D-NME32: L′ copies L's approval fields, takes the new base, changes, state and
/// `rebased_from`, and names no assessment when L names none; one fresh ASSESSMENT of L's
/// approved version at L′'s base is written in the batch. Each new change keeps its source's
/// author, justification, message and briefing token and names the source.
#[test]
fn scc3_replay_preserves_authors_tokens_and_approval() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    write_in(
        &mut w.local,
        "work",
        json!([{"op": "create", "type": "doc", "fields": {"name": "local", "title": "Local", "doc_type": "page"}}]),
        "local work",
    );
    let l = land_view(&mut w.local, "work", "local", relayed());
    let t = land_doc(&mut w.hub, "hub");
    let hub = w.fetch();
    let before = w.local.store().write_count();
    let out = w.pull_only(hub, false, false).unwrap();
    assert_eq!(out.status, PULLED);
    assert_eq!(out.hub_tip, Some(t.to_string()));
    assert!(out.not_replayed.is_empty() && out.view.is_none() && out.replaced.is_none());
    assert_eq!(out.left_canon, [l.to_string()]);
    assert!(!out.no_sync_state);
    // the published state reads the whole second batch
    assert_eq!(
        w.local.read().canon_head(),
        Some(h(&out.replayed[0].landing))
    );
    assert!(w.local.store().write_count() > before);
    let [r] = out.replayed.as_slice() else {
        panic!("{out:?}")
    };
    let l2 = h(&r.landing);
    assert_eq!(r.source, l.to_string());
    assert_eq!(w.canon(), Some(l2));
    assert_eq!(w.applied_tip(), Some(t));
    let (src, new) = (w.landing(&l), w.landing(&l2));
    // the closed field table
    assert_eq!(new.proposal, src.proposal);
    assert_eq!(new.approved_version, src.approved_version);
    assert_eq!(new.approved_by, src.approved_by);
    assert_eq!(new.assurance, src.assurance);
    assert_eq!(new.relayed_by, src.relayed_by);
    assert!(new.relay_evidence.is_some());
    assert_eq!(
        new.relay_evidence, src.relay_evidence,
        "relay evidence is copied"
    );
    assert_eq!(new.evidence, src.evidence);
    assert_eq!(new.chosen, src.chosen);
    assert_eq!(new.checks, src.checks);
    assert_eq!(new.prev, Some(t));
    assert_eq!(new.rebased_from, [l]);
    assert_ne!(new.state, src.state);
    // L names its assessment, so L′ names the fresh one (a landing that names none, such as a
    // re-affirmation's, gives an L′ that names none: `prepare_replay_landing`)
    assert!(src.assessment.is_some());
    assert_eq!(new.assessment, Some(h(&r.assessment)));
    assert_ne!(new.assessment, src.assessment);
    assert_eq!(new.policy, None);
    // the fresh assessment: L's approved version, at L′'s base
    let a = w
        .local
        .store()
        .reader()
        .assessment(&h(&r.assessment))
        .unwrap();
    assert_eq!(a.proposal, src.approved_version.unwrap_or(src.proposal));
    assert_eq!(a.base, Some(t));
    // the changes: one per change of L, in L's order, with the source's author and token
    assert_eq!(new.changes.len(), src.changes.len());
    for (k, (s, n)) in src.changes.iter().zip(&new.changes).enumerate() {
        assert_eq!(r.changes[k].source, s.to_string());
        assert_eq!(r.changes[k].change, n.to_string());
        let (s, n) = (w.change(s), w.change(n));
        assert_eq!(n.provenance, s.provenance, "author");
        assert_eq!(n.justification, s.justification);
        assert_eq!(n.message, s.message);
        assert_eq!(n.ops, s.ops);
        assert_eq!(n.links.briefing, s.links.briefing, "briefing token");
        assert_eq!(n.links.replayed_from, Some(h(&r.changes[k].source)));
    }
    // L stays readable by L′'s rebased_from; the store is whole
    w.local.store().check_objects().unwrap();
}

/// D-QCE8M: the unpushed landings replay oldest first, each onto the one before; the pushed
/// prefix and the hub's own landings never replay.
#[test]
fn scc3_replay_order_and_sources_are_exact() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let pushed = land_doc(&mut w.local, "pushed");
    w.applied(pushed);
    // the hub holds the pushed landing too: it lands on top of it
    // Windows refuses to copy a project that is open
    w.close_local();
    drop(w.hub);
    let hub_dir = w.dir.path().join("hub");
    std::fs::remove_dir_all(&hub_dir).unwrap();
    copy_dir(&w.dir.path().join("local"), &hub_dir);
    w.local = Rdy::open(&w.dir.path().join("local")).unwrap();
    w.hub = Rdy::open(&hub_dir).unwrap();
    let ls: Vec<Hash> = ["one", "two", "three"]
        .iter()
        .map(|n| land_doc(&mut w.local, n))
        .collect();
    let t1 = land_doc(&mut w.hub, "h1");
    let t2 = land_doc(&mut w.hub, "h2");
    let out = w.pull();
    assert_eq!(out.status, PULLED);
    let sources: Vec<String> = out.replayed.iter().map(|r| r.source.clone()).collect();
    assert_eq!(
        sources,
        ls.iter().map(Hash::to_string).collect::<Vec<_>>(),
        "oldest first, the pushed landing never"
    );
    let new: Vec<Hash> = out.replayed.iter().map(|r| h(&r.landing)).collect();
    assert_eq!(
        chain(&w.local),
        [vec![w.base, pushed, t1, t2], new.clone()].concat()
    );
    for (k, l) in new.iter().enumerate() {
        let rec = w.landing(l);
        assert_eq!(rec.rebased_from, [ls[k]]);
        assert_eq!(rec.prev, Some(if k == 0 { t2 } else { new[k - 1] }));
    }
    assert_eq!(
        out.left_canon,
        ls.iter().map(Hash::to_string).collect::<Vec<_>>()
    );
    assert_eq!(w.applied_tip(), Some(t2));
}

// ---- FAC-1317: a dependency names the replayed change that canon carries ----

/// Runs `run` on a new world until the source of a replay had both the smaller hash and the
/// larger one; `run` asserts its case and answers whether the source's hash was the smaller.
/// The index lists a version's producers by hash, and each run's hashes differ with `i`.
fn both_hash_orders(mut run: impl FnMut(u32) -> bool) {
    let mut seen = [false; 2];
    for i in 0..64 {
        seen[usize::from(run(i))] = true;
        if seen == [true; 2] {
            return;
        }
    }
    panic!(
        "64 tries never gave both hash orders: source smaller {}, source larger {}",
        seen[1], seen[0]
    );
}

/// Writes `ops` in `view` and lands it; returns the one landed change.
fn land_one(r: &mut Rdy, view: &str, ops: Value, message: &str) -> Hash {
    write_in(r, view, ops, message);
    let l = land_view(r, view, message, LandOptions::default());
    let changes = r.store().reader().landing(&l).unwrap().changes;
    let [c] = changes.as_slice() else {
        panic!("{changes:?}")
    };
    *c
}

/// The local project lands `ops` on the shared base, the hub lands something else, and a pull
/// replays the local landing. Returns the world, the landed change and its replay.
fn replayed_world(ops: impl FnOnce(&World) -> Value, message: &str) -> (World, Hash, Hash) {
    let mut w = world();
    w.applied(w.base);
    let ops = ops(&w);
    let source = land_one(&mut w.local, "work", ops, message);
    land_doc(&mut w.hub, "hub");
    let out = w.pull();
    assert_eq!(out.status, PULLED, "{out:?}");
    let replay = h(&out.replayed[0].changes[0].change);
    (w, source, replay)
}

fn reword(id: &str, body: &str) -> Value {
    json!([{"op": "update", "id": id, "body": body}])
}

/// The chain rules of a holder over canon's whole chain.
fn canon_chain_rules(r: &Rdy) -> Result<(), rdy_store::StoreError> {
    let reader = r.store().reader();
    let head = reader.canon_head().unwrap().unwrap();
    let chain: Vec<_> = reader
        .tag_chain(&head)?
        .into_iter()
        .map(|(h, l)| (h, std::sync::Arc::new(l)))
        .collect();
    rdy_store::check_holder::chain_rules("canon", &chain, &mut |_, c| {
        reader.change(c).map(|c| Some(std::sync::Arc::new(c)))
    })
}

#[test]
fn fac1317_a_write_after_a_replay_depends_on_the_replayed_change() {
    let _clock = pin_clock(1_000_000);
    // the next write in a fresh view, then in the view the first write used
    for view in ["after", "work"] {
        both_hash_orders(|i| {
            let (mut w, source, replay) = replayed_world(
                |w| reword(&w.prose, &format!("local {i}")),
                "local rewording",
            );
            let prose = w.prose.clone();
            let next = land_one(
                &mut w.local,
                view,
                reword(&prose, "reworded again"),
                "again",
            );
            canon_chain_rules(&w.local)
                .unwrap_or_else(|e| panic!("view {view}, source {source}, replay {replay}: {e}"));
            assert_eq!(w.change(&next).deps, [replay], "view {view}");
            source < replay
        });
    }
}

#[test]
fn fac1317_a_re_create_after_a_replayed_delete_depends_on_the_replayed_delete() {
    let _clock = pin_clock(1_000_000);
    both_hash_orders(|i| {
        let (mut w, source, replay) = replayed_world(
            |w| json!([{"op": "delete", "id": w.prose}]),
            &format!("local delete {i}"),
        );
        let ops = json!([{"op": "create", "type": "prose", "id": w.prose, "parent": w.doc, "body": "back"}]);
        let next = land_one(&mut w.local, "work", ops, "create again");
        canon_chain_rules(&w.local)
            .unwrap_or_else(|e| panic!("source {source}, replay {replay}: {e}"));
        assert_eq!(w.change(&next).deps, [replay]);
        source < replay
    });
}

#[test]
fn fac1317_a_write_after_two_replays_depends_on_the_last_replay() {
    let _clock = pin_clock(1_000_000);
    both_hash_orders(|i| {
        let (mut w, source, first) = replayed_world(
            |w| reword(&w.prose, &format!("local {i}")),
            "local rewording",
        );
        land_doc(&mut w.hub, "hub-again");
        let out = w.pull();
        assert_eq!(out.status, PULLED, "{out:?}");
        let second = h(&out.replayed[0].changes[0].change);
        let prose = w.prose.clone();
        let next = land_one(
            &mut w.local,
            "work",
            reword(&prose, "reworded again"),
            "again",
        );
        canon_chain_rules(&w.local)
            .unwrap_or_else(|e| panic!("source {source}, replays {first} then {second}: {e}"));
        assert_eq!(w.change(&next).deps, [second]);
        source.min(first) < second
    });
}

/// D-QCE8M: a conflict stops the replay; the prefix stays, the rest goes into `pull-1`, which
/// the caller owns and which holds the source changes by the view replay (caller authorship),
/// and `replaced/<old tip>` keeps the old chain readable.
#[test]
fn scc3_stop_keeps_prefix_and_moves_remainder_to_owned_view() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l1 = land_doc(&mut w.local, "first");
    let doc = w.doc.clone();
    let l2 = land_title(&mut w.local, &doc, "Local title");
    let l3 = land_doc(&mut w.local, "third");
    let t = land_title(&mut w.hub, &doc, "Hub title");
    let out = w.pull();
    assert_eq!(out.status, PULLED_WITH_CONFLICTS);
    assert_eq!(out.status, "pulled with conflicts");
    let [r1] = out.replayed.as_slice() else {
        panic!("{out:?}")
    };
    assert_eq!(r1.source, l1.to_string());
    assert_eq!(w.canon(), Some(h(&r1.landing)));
    assert_eq!(w.landing(&h(&r1.landing)).prev, Some(t));
    let reasons: Vec<(String, StopReason)> = out
        .not_replayed
        .iter()
        .map(|n| (n.landing.clone(), n.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            (l2.to_string(), StopReason::Conflict),
            (l3.to_string(), StopReason::AfterStop)
        ]
    );
    assert_eq!(out.view.as_deref(), Some("pull-1"));
    let reader = w.local.store().reader();
    let head = reader.view_head("pull-1").unwrap().unwrap();
    assert_eq!(
        head.owner.as_ref().map(|o| o.actor.as_str()),
        Some("human:puller")
    );
    assert_eq!(head.base, w.canon());
    let held = w.local.store().included("pull-1").unwrap();
    let from: Vec<Hash> = held
        .iter()
        .map(|c| w.change(c).links.replayed_from.unwrap())
        .collect();
    let want: Vec<Hash> = [l2, l3].iter().flat_map(|l| w.landing(l).changes).collect();
    // the view replay's own order (deps, then hash): the same set of sources
    assert_eq!(sorted(from.clone()), sorted(want));
    for c in held.iter() {
        assert_eq!(
            w.change(c).provenance.actor,
            "human:puller",
            "caller authorship"
        );
    }
    // the old tip and its chain stay readable
    let mark = w.replaced(&l3).expect("replaced mark");
    assert_eq!(mark.by, w.canon().unwrap());
    assert_eq!(out.replaced, Some(l3.to_string()));
    assert_eq!(w.landing(&l3).prev, Some(l2));
    assert_eq!(w.applied_tip(), Some(t));
    w.local.store().check_objects().unwrap();
}

/// D-QCE8M: when the hub chain does not hold `applied`, the hub replaced its canon. The landings
/// up to `applied` leave canon and never replay; only the later ones do.
#[test]
fn scc3_hub_force_never_replays_pushed_prefix() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let pushed = land_doc(&mut w.local, "pushed");
    w.applied(pushed);
    let later = land_doc(&mut w.local, "later");
    // the hub was forced back to `base` and moved on without `pushed`
    let t = land_doc(&mut w.hub, "forced");
    let out = w.pull();
    assert_eq!(out.status, PULLED);
    let sources: Vec<String> = out.replayed.iter().map(|r| r.source.clone()).collect();
    assert_eq!(sources, [later.to_string()]);
    let tip = w.canon().unwrap();
    assert_eq!(chain(&w.local), [w.base, t, tip]);
    assert!(
        chain(&w.local)
            .iter()
            .all(|l| !w.landing(l).rebased_from.contains(&pushed))
    );
    assert_eq!(out.replaced, Some(later.to_string()));
    assert_eq!(w.replaced(&later).unwrap().by, tip);
    assert_eq!(out.left_canon, [pushed.to_string(), later.to_string()]);
    assert_eq!(w.landing(&later).prev, Some(pushed), "readable");
}

/// D-QCE8M: a take moves canon to the hub tip with no replay; the old tip stays readable.
#[test]
fn scc3_take_keeps_old_tip_readable() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l = land_doc(&mut w.local, "mine");
    let t = land_doc(&mut w.hub, "theirs");
    let out = w.pull_with(true, false).unwrap();
    assert_eq!(out.status, PULLED);
    assert!(out.replayed.is_empty() && out.view.is_none());
    assert_eq!(w.canon(), Some(t));
    assert_eq!(out.replaced, Some(l.to_string()));
    assert_eq!(w.replaced(&l).unwrap().by, t);
    assert_eq!(w.landing(&l).prev, Some(w.base));
    assert_eq!(w.applied_tip(), Some(t));
    assert!(
        w.local
            .store()
            .reader()
            .view_head("pull-1")
            .unwrap()
            .is_none()
    );
}

/// D-QCE8M, D-47HVF (fix round 1): a take of a hub tip that local canon holds below its tip moves
/// canon back to the hub tip. The local landings after it leave canon, and `replaced/` keeps the
/// old tip readable.
#[test]
fn scc3_take_of_ancestor_hub_tip_moves_canon_back() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l = land_doc(&mut w.local, "mine");
    // the hub tip is `base`, which local canon holds below `l`
    let out = w.pull_with(true, false).unwrap();
    assert_eq!(out.status, PULLED);
    assert!(out.replayed.is_empty() && out.view.is_none());
    assert_eq!(w.canon(), Some(w.base));
    assert_eq!(out.canon, Some(w.base.to_string()));
    assert_eq!(out.left_canon, [l.to_string()]);
    assert_eq!(out.replaced, Some(l.to_string()));
    assert_eq!(w.replaced(&l).expect("replaced mark").by, w.base);
    assert_eq!(w.landing(&l).prev, Some(w.base), "readable");
    assert_eq!(w.applied_tip(), Some(w.base));
    w.local.store().check_objects().unwrap();
}

/// D-QCE8M (fix round 1): a hub forced back to a landing that local canon holds below `applied`
/// replaced its canon. The landings up to `applied` leave canon and never replay; only the later
/// ones replay onto the hub tip.
#[test]
fn scc3_hub_force_rewind_to_ancestor_drops_pushed_prefix() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let pushed = land_doc(&mut w.local, "pushed");
    w.applied(pushed);
    let later = land_doc(&mut w.local, "later");
    // the hub was forced back to `base`, which local canon holds below `pushed`
    let out = w.pull();
    assert_eq!(out.status, PULLED);
    let sources: Vec<String> = out.replayed.iter().map(|r| r.source.clone()).collect();
    assert_eq!(sources, [later.to_string()]);
    let tip = w.canon().unwrap();
    assert_eq!(chain(&w.local), [w.base, tip]);
    assert_eq!(w.landing(&tip).rebased_from, [later]);
    assert_eq!(out.left_canon, [pushed.to_string(), later.to_string()]);
    assert_eq!(out.replaced, Some(later.to_string()));
    assert_eq!(w.replaced(&later).expect("replaced mark").by, tip);
    assert_eq!(w.landing(&later).prev, Some(pushed), "readable");
    assert_eq!(w.applied_tip(), Some(w.base));
    w.local.store().check_objects().unwrap();
}

/// Lands and signs L on `base`, then pulls `n` times before any push, the hub moving on each
/// time. Returns the world, L and the last replay of L.
fn pulls_before_push(n: usize) -> (World, Hash, Hash) {
    let mut w = world();
    w.applied(w.base);
    let l = land_doc(&mut w.local, "signed");
    let rec = w.landing(&l);
    let repo = w.repo();
    put_signature(
        &mut w.local,
        &signed(l, StatementSource::Approval(&rec), repo),
    );
    let mut last = l;
    for k in 0..n {
        land_doc(&mut w.hub, &format!("hub{k}"));
        let out = w.pull();
        assert_eq!(out.status, PULLED, "{out:?}");
        let [r] = out.replayed.as_slice() else {
            panic!("{out:?}")
        };
        assert_eq!(r.source, last.to_string());
        assert_eq!(r.signatures, 1);
        last = h(&r.landing);
        // each replay names only its direct source
        assert_eq!(w.landing(&last).rebased_from, [h(&r.source)]);
    }
    (w, l, last)
}

/// Asserts that the one signature on `subject` is valid, matches and is carried from `from`, and
/// that fsck finds the store whole.
fn assert_carried(w: &mut World, subject: &Hash, from: &Hash) {
    let got = checks(&w.local, subject);
    let [c] = got.as_slice() else {
        panic!("{got:?}")
    };
    assert_eq!(c.signed, "valid");
    assert_eq!(c.statement, "match", "{c:?}");
    assert_eq!(c.code, None);
    assert_eq!(c.carried_from, Some(from.to_string()));
    w.local.fsck().unwrap();
}

/// D-8ZEHP, D-9YAQS (D-6Z9BR): two pulls before a push replay L to L1, then L1 to L2. L2's
/// carried signature follows the replay chain to L, whose base the statement names.
#[test]
fn scc3_twice_carried_signature_follows_the_replay_chain() {
    let _clock = pin_clock(1_000_000);
    let (mut w, l, last) = pulls_before_push(2);
    assert_carried(&mut w, &last, &l);
}

/// D-6Z9BR: three pulls before a push; the carried signature still names L.
#[test]
fn scc3_thrice_carried_signature_follows_the_replay_chain() {
    let _clock = pin_clock(1_000_000);
    let (mut w, l, last) = pulls_before_push(3);
    assert_carried(&mut w, &last, &l);
}

/// D-6Z9BR: following the chain widens nothing else. On L2, a statement whose base is no
/// chain landing's `prev` stays a mismatch with no `carried_from`, beside the carried match.
#[test]
fn scc3_chain_carry_rejects_base_of_no_chain_landing() {
    let _clock = pin_clock(1_000_000);
    let (mut w, l, last) = pulls_before_push(2);
    let rec = w.landing(&last);
    let repo = w.repo();
    // L is the `prev` of no landing on L2's chain (L2, L1, L)
    let other = LandingRecord {
        prev: Some(l),
        ..rec.clone()
    };
    let mut odd = signed(last, StatementSource::Approval(&other), repo);
    odd.signed_by.at_ms = 2_000;
    put_signature(&mut w.local, &odd);
    let mut got: Vec<(i64, String, Option<String>, Option<String>)> = checks(&w.local, &last)
        .into_iter()
        .map(|c| (c.at_ms, c.statement, c.code, c.carried_from))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            (1_000, "match".into(), None, Some(l.to_string())),
            (
                2_000,
                "mismatch".into(),
                Some("E_SIG_OBJECT_MISMATCH".into()),
                None
            ),
        ]
    );
}

/// D-8ZEHP: L's signature is carried to L′ with the same statement and signature bytes: no key
/// and no agent. It reads as a match, carried from L.
#[test]
fn scc3_replay_carried_signatures_need_no_agent() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l = land_doc(&mut w.local, "signed");
    let repo = w.repo();
    let rec = w.landing(&l);
    let g = signed(l, StatementSource::Approval(&rec), repo);
    put_signature(&mut w.local, &g);
    let before = checks(&w.local, &l);
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].statement, "match");
    assert_eq!(before[0].carried_from, None);
    land_doc(&mut w.hub, "hub");
    let out = w.pull();
    let [r] = out.replayed.as_slice() else {
        panic!("{out:?}")
    };
    assert_eq!(r.signatures, 1);
    let l2 = h(&r.landing);
    let ids = w.local.store().reader().signatures_of(&l2).unwrap();
    let [id] = ids.as_slice() else {
        panic!("{ids:?}")
    };
    let carried = w.local.store().reader().signature(id).unwrap();
    assert_eq!(carried.subject, l2);
    assert_eq!(carried.statement, g.statement, "the statement is unchanged");
    assert_eq!(carried.sig, g.sig, "the signature bytes are unchanged");
    assert_eq!(carried.namespace, g.namespace);
    assert_eq!(carried.signed_by, g.signed_by);
    let after = checks(&w.local, &l2);
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].signed, "valid");
    assert_eq!(after[0].statement, "match");
    assert_eq!(after[0].code, None);
    assert_eq!(after[0].carried_from, Some(l.to_string()));
    // fsck counts it as matched
    w.local.fsck().unwrap();
}

/// D-9YAQS: a carried signature reports `carried_from` (the full hash) and the CLI line names
/// its first 12 characters; an ordinary one has no such member.
#[test]
fn scc3_carried_signature_reports_carried_from() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l = land_doc(&mut w.local, "signed");
    let rec = w.landing(&l);
    let repo = w.repo();
    put_signature(
        &mut w.local,
        &signed(l, StatementSource::Approval(&rec), repo),
    );
    land_doc(&mut w.hub, "hub");
    let out = w.pull();
    let l2 = h(&out.replayed[0].landing);
    let ordinary = serde_json::to_value(&checks(&w.local, &l)[0]).unwrap();
    assert!(ordinary.get("carried_from").is_none(), "{ordinary:#}");
    assert!(!signature_line(&ordinary).contains("carried from"));
    let carried = serde_json::to_value(&checks(&w.local, &l2)[0]).unwrap();
    assert_eq!(carried["carried_from"], json!(l.to_string()));
    assert_eq!(carried["statement"], json!("match"));
    let line = signature_line(&carried);
    assert!(
        line.ends_with(&format!(", carried from {}", &l.to_string()[..12])),
        "{line}"
    );
    assert!(!line.contains("statement mismatch"), "{line}");
}

/// D-9YAQS: a signature on L′ whose statement names a base that no landing in L′'s
/// `rebased_from` had, or whose relay evidence differs from L′'s, is a mismatch.
#[test]
fn scc3_carried_signature_rejects_unrelated_base_or_evidence() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    write_in(
        &mut w.local,
        "work",
        json!([{"op": "create", "type": "doc", "fields": {"name": "relayed", "title": "R", "doc_type": "page"}}]),
        "relayed",
    );
    let l = land_view(&mut w.local, "work", "relayed", relayed());
    land_doc(&mut w.hub, "hub");
    let out = w.pull();
    let l2 = h(&out.replayed[0].landing);
    let rec = w.landing(&l2);
    let repo = w.repo();
    // an unrelated base: the source itself is no base a source landing had
    let other = LandingRecord {
        prev: Some(l),
        ..rec.clone()
    };
    let mut odd = signed(l2, StatementSource::Approval(&other), repo);
    odd.signed_by.at_ms = 2_000;
    put_signature(&mut w.local, &odd);
    // a relay statement at the source's base whose evidence is not L′'s
    let mut changed = LandingRecord {
        prev: Some(w.base),
        ..rec.clone()
    };
    changed.relay_evidence.as_mut().unwrap().quoted = "No.".into();
    let mut bad = signed(l2, StatementSource::RelayApproval(&changed), repo);
    bad.signed_by.at_ms = 3_000;
    put_signature(&mut w.local, &bad);
    // the good relay statement at the source's base matches, carried from L
    let good_rec = LandingRecord {
        prev: Some(w.base),
        ..rec.clone()
    };
    let mut good = signed(l2, StatementSource::RelayApproval(&good_rec), repo);
    good.signed_by.at_ms = 4_000;
    put_signature(&mut w.local, &good);
    let mut got: Vec<(i64, String, Option<String>, Option<String>)> = checks(&w.local, &l2)
        .into_iter()
        .map(|c| (c.at_ms, c.statement, c.code, c.carried_from))
        .collect();
    got.sort();
    assert_eq!(
        got,
        [
            (
                2_000,
                "mismatch".into(),
                Some("E_SIG_OBJECT_MISMATCH".into()),
                None
            ),
            (
                3_000,
                "mismatch".into(),
                Some("E_SIG_OBJECT_MISMATCH".into()),
                None
            ),
            (4_000, "match".into(), None, Some(l.to_string())),
        ]
    );
}

/// D-QCE8M: the second batch is one batch. A failure inside it leaves canon, `applied`, the
/// views and the marks as the fetch left them, and the fetched records stay; the pull again
/// writes the same result.
#[test]
fn scc3_second_batch_recovery_is_atomic() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l1 = land_doc(&mut w.local, "one");
    let doc = w.doc.clone();
    let l2 = land_title(&mut w.local, &doc, "Local title");
    let t = land_title(&mut w.hub, &doc, "Hub title");
    let hub = w.fetch();
    let views = |w: &World| w.local.store().reader().view_head("pull-1").unwrap();
    let state = |w: &World| w.local.store().reader().sync_canon("origin").unwrap();
    let before = (w.canon(), state(&w), views(&w));
    assert_eq!(before.0, Some(l2));
    // a failure after the first replay: nothing of the batch stays
    sync_replay::fail_pull_after_for_tests(Some(1));
    let err = w.pull_only(hub, false, false).unwrap_err();
    sync_replay::fail_pull_after_for_tests(None);
    assert_eq!(err.message, "injected pull failure");
    w.reopen();
    assert_eq!((w.canon(), state(&w), views(&w)), before);
    assert!(w.replaced(&l2).is_none());
    assert!(
        w.local
            .store()
            .reader()
            .has_kind(kinds::LANDING, &t)
            .unwrap(),
        "the fetch stays"
    );
    // a store failure inside the batch: the same
    w.local.store_mut().fail_index_apply_after(2);
    assert!(w.pull_only(hub, false, false).is_err());
    w.reopen();
    assert_eq!((w.canon(), state(&w), views(&w)), before);
    // the pull again: the whole result
    let out = w.pull_only(hub, false, false).unwrap();
    assert_eq!(out.status, PULLED_WITH_CONFLICTS);
    assert_eq!(out.replayed[0].source, l1.to_string());
    assert_eq!(out.view.as_deref(), Some("pull-1"));
    assert_eq!(w.applied_tip(), Some(t));
    assert!(w.replaced(&l2).is_some());
    // reopened, it reads the same
    let canon = w.canon();
    w.reopen();
    assert_eq!(w.canon(), canon);
    assert!(views(&w).is_some());
    w.local.store().check_objects().unwrap();
}

/// D-3RSCW: with no usable sync state a pull counts nothing as unpushed. Canon takes the hub
/// tip; the local landings after the newest common landing go into `pull-1`, stay readable
/// under `replaced/`, and the reply says the remote had no sync state.
#[test]
fn scc3_no_state_pull_takes_hub_and_preserves_local_suffix() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    // no applied tip: the fetch writes the state with none
    let a = land_doc(&mut w.local, "a-local");
    let b = land_doc(&mut w.local, "b-local");
    let t = land_doc(&mut w.hub, "hub");
    let out = w.pull();
    assert!(out.no_sync_state);
    assert_eq!(out.status, PULLED_WITH_CONFLICTS);
    assert_eq!(NO_SYNC_STATE, "the remote had no sync state");
    assert!(out.replayed.is_empty(), "no replay");
    assert_eq!(w.canon(), Some(t));
    assert_eq!(
        chain(&w.local),
        [w.base, t],
        "the newest common landing is base"
    );
    assert_eq!(out.left_canon, [a.to_string(), b.to_string()]);
    assert!(
        out.not_replayed
            .iter()
            .all(|n| n.reason == StopReason::NoSyncState)
    );
    assert_eq!(out.view.as_deref(), Some("pull-1"));
    let held = w.local.store().included("pull-1").unwrap();
    let from: Vec<Hash> = held
        .iter()
        .map(|c| w.change(c).links.replayed_from.unwrap())
        .collect();
    let want: Vec<Hash> = [a, b].iter().flat_map(|l| w.landing(l).changes).collect();
    // the view replay's own order (deps, then hash): the same set of sources
    assert_eq!(sorted(from.clone()), sorted(want));
    assert_eq!(w.replaced(&b).unwrap().by, t);
    assert_eq!(w.landing(&b).prev, Some(a));
    assert_eq!(w.applied_tip(), Some(t));
}

/// D-HVZC9: a landing whose `checks` name a removal request stops the replay. The prefix stays,
/// L leaves canon with the later landings, the apply stays, and `pull-1` gets L's other changes
/// and the later changes but never L's carrier change.
#[test]
fn scc3_removal_landing_stops_replay_and_excludes_carrier() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l1 = land_doc(&mut w.local, "before");
    // L: an ordinary change and the removal of the base's prose
    write_in(
        &mut w.local,
        "redact",
        json!([{"op": "create", "type": "doc", "fields": {"name": "beside", "title": "Beside", "doc_type": "page"}}]),
        "beside",
    );
    let prose = w.prose.clone();
    w.local
        .redact_in(
            &session(Role::Writer),
            "redact",
            RedactInput {
                targets: vec![prose],
                reason_class: "secret".into(),
                reason: "a leaked token".into(),
                dry_run: false,
            },
        )
        .unwrap();
    let l = land_view(&mut w.local, "redact", "remove", LandOptions::default());
    let rec = w.landing(&l);
    assert!(!rec.checks.is_empty(), "a removal landing");
    let l3 = land_doc(&mut w.local, "after");
    land_doc(&mut w.hub, "hub");
    let out = w.pull();
    assert_eq!(out.status, "pulled with conflicts");
    assert_eq!(out.replayed.len(), 1);
    assert_eq!(out.replayed[0].source, l1.to_string());
    assert_eq!(w.canon(), Some(h(&out.replayed[0].landing)));
    let stop = &out.not_replayed[0];
    assert_eq!(stop.landing, l.to_string());
    assert_eq!(stop.reason, StopReason::Removal);
    assert_eq!(
        stop.removals,
        rec.checks.iter().map(Hash::to_string).collect::<Vec<_>>()
    );
    assert_eq!(out.not_replayed[1].landing, l3.to_string());
    // the apply stays: the carrier is still the removal's
    let reader = w.local.store().reader();
    let carriers: Vec<Hash> = rec
        .changes
        .iter()
        .copied()
        .filter(|c| reader.redaction_for_carrier(c).unwrap().is_some())
        .collect();
    assert_eq!(carriers.len(), 1);
    // pull-1: L's other change and the later one, never the carrier
    let held = w.local.store().included("pull-1").unwrap();
    let from: Vec<Hash> = held
        .iter()
        .map(|c| w.change(c).links.replayed_from.unwrap())
        .collect();
    let want: Vec<Hash> = [l, l3]
        .iter()
        .flat_map(|x| w.landing(x).changes)
        .filter(|c| !carriers.contains(c))
        .collect();
    // the view replay's own order (deps, then hash): the same set of sources
    assert_eq!(sorted(from.clone()), sorted(want));
    assert!(!from.contains(&carriers[0]));
    assert!(w.replaced(&l3).is_some());
}

fn agent() -> Session {
    Session::agent("agent:a1".into(), Some("r1".into()), Role::Writer).unwrap()
}

fn policy_fields(actors: Value) -> Value {
    json!({
        "key": "authority-policy",
        "agent_may_accept": [{
            "name": "edits",
            "actors": actors,
            "lifecycle": "any",
            "justifications": ["editorial"],
            "decisions": "none",
            "max_blocks": 20,
            "max_items": 20
        }],
        "roles": {"approvers": ["human:founder"]},
        "require": [],
        "owners": []
    })
}

/// The world with an authority policy in its shared base: agents `agent:a*` may land
/// editorial changes. Returns the world and the policy block's id and decision.
fn policed_world() -> (World, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("hub");
    let mut hub = Rdy::init(&a, "rdy-standard").unwrap();
    let w = write_in(
        &mut hub,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "a", "title": "A", "doc_type": "page"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "scc3-policy-prose"},
            {"op": "create", "type": "doc", "id": "$r", "fields": {"name": "rules", "title": "Rules", "doc_type": "page"}},
            {"op": "create", "type": "decision", "id": "$dec", "parent": "$r", "fields": {"statement": "Adopt the policy", "status": "proposed", "needs_content": false}}
        ]),
        "seed",
    );
    let decision = w.created["$dec"].clone();
    let pol = hub
        .write(
            &session(Role::Writer),
            WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(json!([
                    {"op": "create", "type": "authority_policy", "id": "$pol", "parent": w.created["$r"], "fields": policy_fields(json!(["agent:a*"]))}
                ]))
                .unwrap(),
                justification: Some(Justification::Implements(vec![
                    BlockId::parse(&decision).unwrap(),
                ])),
                message: "the policy".into(),
            },
        )
        .unwrap();
    let base = land_view(&mut hub, "work", "seed", LandOptions::default());
    drop(hub);
    let b = dir.path().join("local");
    copy_dir(&a, &b);
    let world = World {
        hub: Rdy::open(&a).unwrap(),
        local: Rdy::open(&b).unwrap(),
        base,
        doc: w.created["$d"].clone(),
        prose: w.created["$p"].clone(),
        dir,
    };
    (world, pol.created["$pol"].clone(), decision)
}

/// An editorial change to doc `a`'s prose by the agent, landed under the policy.
fn policy_land(r: &mut Rdy, prose: &str, body: &str) -> Hash {
    let view = "agent-edits";
    r.write(
        &agent(),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(json!([{"op": "update", "id": prose, "body": body}]))
                .unwrap(),
            justification: Some(Justification::Editorial {
                class: EditorialClass::Clarify,
                reason: "clearer".into(),
            }),
            message: body.into(),
        },
    )
    .unwrap();
    let p = r
        .propose(&agent(), view, body, Some(common::TEST_SUMMARY))
        .unwrap();
    r.land_by_policy(&agent(), &p.id)
        .unwrap()
        .landing
        .parse()
        .unwrap()
}

/// D-NME32: a policy landing replays when the policy accepts L′ at its base, and L′ names that
/// policy version and its fresh assessment. When the hub changed the policy so that it refuses
/// L′, the replay stops at L, as a gate failure does, and L goes into `pull-1`.
#[test]
fn scc3_policy_refusal_stops_at_source_landing() {
    let _clock = pin_clock(1_000_000);
    // accepted: the hub's landing leaves the policy alone
    let (mut w, _, _) = policed_world();
    w.applied(w.base);
    let prose = w.prose.clone();
    let l = policy_land(&mut w.local, &prose, "Clearer prose.");
    let src = w.landing(&l);
    assert_eq!(src.assurance, Assurance::Policy);
    assert!(src.policy.is_some() && src.assessment.is_some());
    land_doc(&mut w.hub, "hub");
    let out = w.pull();
    assert_eq!(out.status, PULLED, "{out:?}");
    let new = w.landing(&h(&out.replayed[0].landing));
    assert_eq!(new.assurance, Assurance::Policy);
    assert_eq!(
        new.policy, src.policy,
        "the accepting policy version at the base"
    );
    assert_eq!(new.assessment, Some(h(&out.replayed[0].assessment)));

    // refused: the hub's policy no longer names the agent
    let (mut w, pol, decision) = policed_world();
    w.applied(w.base);
    let prose = w.prose.clone();
    let l1 = land_doc(&mut w.local, "plain");
    let l = policy_land(&mut w.local, &prose, "Clearer prose.");
    w.hub
        .write(
            &session(Role::Writer),
            WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(json!([
                    {"op": "update", "id": pol, "fields": policy_fields(json!(["agent:nobody"]))}
                ]))
                .unwrap(),
                justification: Some(Justification::Implements(vec![
                    BlockId::parse(&decision).unwrap(),
                ])),
                message: "narrow the policy".into(),
            },
        )
        .unwrap();
    let t = land_view(&mut w.hub, "work", "narrow", LandOptions::default());
    let out = w.pull();
    assert_eq!(out.status, PULLED_WITH_CONFLICTS);
    assert_eq!(out.replayed.len(), 1);
    assert_eq!(out.replayed[0].source, l1.to_string());
    assert_eq!(out.not_replayed[0].landing, l.to_string());
    assert_eq!(out.not_replayed[0].reason, StopReason::Policy);
    assert_eq!(w.landing(&w.canon().unwrap()).prev, Some(t));
    assert_eq!(out.view.as_deref(), Some("pull-1"));
}

/// Final review fix round 1 (finding 1): a tag on an unpushed local landing stays on that
/// landing through a divergent pull (it never moves to a replayed landing). The store stays
/// whole: fsck accepts the retained local history (the replay's `rebased_from` sources, or the
/// chain that `replaced/` marks), and a dump of it loads.
fn tagged_divergent_pull(take: bool) {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    w.applied(w.base);
    let l = land_doc(&mut w.local, "mine");
    w.local
        .tag(&session(Role::Approver), "v1.0.0", None, None)
        .unwrap();
    let t = land_doc(&mut w.hub, "theirs");
    let out = w.pull_with(take, false).unwrap();
    assert_eq!(out.status, PULLED, "{out:?}");
    if take {
        assert!(out.replayed.is_empty());
        assert_eq!(w.canon(), Some(t));
        assert_eq!(out.replaced, Some(l.to_string()));
    } else {
        assert_eq!(out.replayed.len(), 1);
        assert!(out.replaced.is_none());
        assert_eq!(w.landing(&w.canon().unwrap()).rebased_from, [l]);
    }
    let versions = w.local.read().versions().unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].landing, l.to_string(), "the tag never moves");
    assert_eq!(w.local.fsck().unwrap().versions, 1);
    w.reopen();
    assert_eq!(w.local.fsck().unwrap().versions, 1);
    // a dump of the store loads: load runs fsck
    let file = w.dir.path().join("tagged.rdydump");
    w.local.read().dump(&file).unwrap();
    let to = w.dir.path().join("loaded");
    rdy_engine::load::load(&file, &to).unwrap();
    let loaded = Rdy::open(&to).unwrap();
    assert_eq!(loaded.fsck().unwrap().versions, 1);
    assert_eq!(loaded.read().versions().unwrap()[0].landing, l.to_string());
}

#[test]
fn scc3_tagged_local_landing_survives_clean_replay_and_dump() {
    tagged_divergent_pull(false);
}

#[test]
fn scc3_tagged_local_landing_survives_take_and_dump() {
    tagged_divergent_pull(true);
}

// ---- hfp3 (D-99CWC): a remainder's sources come from the state before the pull ----

const URL_X: &str = "https://127.0.0.1:9/r/x";

/// A copy of the hub as it stands, open, at `x`.
fn copy_hub(w: &mut World) -> Rdy {
    let spare = w.dir.path().join("spare-hub");
    if !spare.exists() {
        drop(Rdy::init(&spare, "rdy-standard").unwrap());
    }
    drop(std::mem::replace(&mut w.hub, Rdy::open(&spare).unwrap()));
    let a = w.dir.path().join("hub");
    let x = w.dir.path().join("x");
    copy_dir(&a, &x);
    w.hub = Rdy::open(&a).unwrap();
    Rdy::open(&x).unwrap()
}

/// Lands `landings` (each a doc name, or a title for the shared doc when it starts with `=`)
/// in a copy of the hub, then takes them into local canon by a fetch and a fast-forward pull of
/// remote `x`. Local canon then holds landings that no local view wrote, untagged. Returns them.
fn local_without_views(w: &mut World, landings: &[&str]) -> Vec<Hash> {
    let mut x = copy_hub(w);
    let doc = w.doc.clone();
    let mut out = vec![];
    for l in landings {
        out.push(match l.strip_prefix('=') {
            Some(title) => land_title(&mut x, &doc, title),
            None => land_doc(&mut x, l),
        });
    }
    let state = SyncCanon {
        repo_id: w.repo(),
        url: URL_X.into(),
        fetched: Some(w.base),
        applied: Some(w.base),
        held: None,
    };
    w.local
        .store_mut()
        .write_sync("x", vec![SyncStep::Canon(state)])
        .unwrap();
    let tip = *out.last().unwrap();
    let mut bytes = Vec::new();
    stream_export::write_history(
        &x.read(),
        StreamPurpose::CanonHistory,
        tip,
        Some(w.base),
        &BTreeSet::new(),
        &mut bytes,
    )
    .unwrap();
    let path = w.dir.path().join("x-batch");
    std::fs::write(&path, bytes).unwrap();
    let target = FetchTarget {
        remote: "x".into(),
        url: URL_X.into(),
        purpose: StreamPurpose::CanonHistory,
        root: tip,
        view: None,
    };
    sync_fetch::fetch(&mut w.local, &[File::open(&path).unwrap()], &target).unwrap();
    let repo = w.repo();
    let out_x = sync_replay::pull(
        &mut w.local,
        &puller(),
        &PullRequest {
            remote: "x".into(),
            hub: HubState {
                repo_id: Some(repo),
                canon: Some(tip),
            },
            take: false,
            strict: false,
        },
    )
    .unwrap();
    assert!(out_x.replayed.is_empty() && out_x.view.is_none() && out_x.replaced.is_none());
    assert_eq!(chain(&w.local)[1..], out[..]);
    out
}

/// The changes of `landings` in `w`'s local project.
fn changes_of(w: &World, landings: &[Hash]) -> Vec<Hash> {
    landings.iter().flat_map(|l| w.landing(l).changes).collect()
}

/// Every root but canon misses `changes`: no tag, and no view's chain holds one.
fn only_canon_reaches(w: &World, changes: &[Hash]) {
    let reader = w.local.store().reader();
    assert!(reader.refs_with_prefix("tag/").unwrap().is_empty());
    assert!(reader.refs_with_prefix("replaced/").unwrap().is_empty());
    for (name, _) in reader.refs_with_prefix("view/").unwrap() {
        let view = name.strip_prefix("view/").unwrap();
        let head = reader.view_head(view).unwrap().unwrap();
        for (_, op) in reader.view_chain(view, &head.head).unwrap() {
            let held: Vec<Hash> = match op.op {
                rdy_store::view::ViewOpKind::Commit { change } => vec![change],
                rdy_store::view::ViewOpKind::Include { changes }
                | rdy_store::view::ViewOpKind::Exclude { changes }
                | rdy_store::view::ViewOpKind::Fork { changes, .. } => changes,
                rdy_store::view::ViewOpKind::Rebase {
                    dropped, remaining, ..
                } => dropped.into_iter().chain(remaining).collect(),
                _ => vec![],
            };
            assert!(held.iter().all(|c| !changes.contains(c)), "{view}");
        }
    }
}

/// The remainder `pull-1` of `out`: owned by the caller, on canon now, and holding one replay
/// of each of `sources`, linked to it.
fn assert_remainder(w: &World, out: &PullOutcome, sources: &[Hash]) {
    assert_eq!(out.view.as_deref(), Some("pull-1"));
    let reader = w.local.store().reader();
    let head = reader.view_head("pull-1").unwrap().unwrap();
    assert_eq!(
        head.owner.as_ref().map(|o| o.actor.as_str()),
        Some("human:puller")
    );
    assert_eq!(head.base, w.canon());
    let held = w.local.store().included("pull-1").unwrap();
    let from: Vec<Hash> = held
        .iter()
        .map(|c| w.change(c).links.replayed_from.unwrap())
        .collect();
    assert_eq!(sorted(from), sorted(sources.to_vec()));
    for c in held.iter() {
        assert_eq!(w.change(c).provenance.actor, "human:puller");
    }
}

/// D-99CWC, D-QCE8M: a stopped pull replays its remainder from the sources that the state
/// before the pull reached. The local landings are untagged and in no view's history, so only
/// the old canon reaches them; the new canon and the `replaced/` mark written after the replay
/// do not. The prefix stays, `pull-1` holds the rest, and the old tip is marked.
#[test]
fn hfp3_stopped_pull_keeps_untagged_sources() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let local = local_without_views(&mut w, &["first", "=Local title", "third"]);
    let [l1, l2, l3] = local[..] else {
        unreachable!()
    };
    only_canon_reaches(&w, &changes_of(&w, &local));
    w.applied(w.base);
    let doc = w.doc.clone();
    let t = land_title(&mut w.hub, &doc, "Hub title");
    let out = w.pull();
    assert_eq!(out.status, PULLED_WITH_CONFLICTS);
    let [r1] = out.replayed.as_slice() else {
        panic!("{out:?}")
    };
    assert_eq!(r1.source, l1.to_string());
    assert_eq!(w.landing(&h(&r1.landing)).prev, Some(t));
    let reasons: Vec<(String, StopReason)> = out
        .not_replayed
        .iter()
        .map(|n| (n.landing.clone(), n.reason))
        .collect();
    assert_eq!(
        reasons,
        [
            (l2.to_string(), StopReason::Conflict),
            (l3.to_string(), StopReason::AfterStop)
        ]
    );
    assert_remainder(&w, &out, &changes_of(&w, &[l2, l3]));
    let mark = w.replaced(&l3).expect("replaced mark");
    assert_eq!(mark.by, w.canon().unwrap());
    assert_eq!(out.replaced, Some(l3.to_string()));
    assert_eq!(w.applied_tip(), Some(t));
    w.reopen();
    assert_remainder(&w, &out, &changes_of(&w, &[l2, l3]));
}

/// D-99CWC, D-3RSCW: a pull with no sync state puts the local suffix into `pull-1` from the
/// sources that the state before the pull reached, though no tag or view reaches them.
#[test]
fn hfp3_no_sync_state_keeps_untagged_sources() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let local = local_without_views(&mut w, &["a-local", "b-local"]);
    let [a, b] = local[..] else { unreachable!() };
    only_canon_reaches(&w, &changes_of(&w, &local));
    let t = land_doc(&mut w.hub, "hub");
    let out = w.pull();
    assert!(out.no_sync_state);
    assert_eq!(out.status, PULLED_WITH_CONFLICTS);
    assert!(out.replayed.is_empty());
    assert_eq!(chain(&w.local), [w.base, t]);
    assert_eq!(out.left_canon, [a.to_string(), b.to_string()]);
    assert!(
        out.not_replayed
            .iter()
            .all(|n| n.reason == StopReason::NoSyncState)
    );
    assert_remainder(&w, &out, &changes_of(&w, &local));
    assert_eq!(w.replaced(&b).unwrap().by, t);
    assert_eq!(out.replaced, Some(b.to_string()));
    assert_eq!(w.applied_tip(), Some(t));
}

/// Replays `sources` into a new view `name` that `puller` owns; returns the replay's sources.
fn replay_into(r: &mut Rdy, name: &str, sources: &[Hash]) -> Result<Vec<String>, RdyError> {
    if !r.read().has_view(name) {
        r.view_create(&puller(), name, None, false).unwrap();
    }
    let input: Vec<String> = sources.iter().map(Hash::to_string).collect();
    r.view_replay(&puller(), name, &input)
        .map(|out| out.replayed.into_iter().map(|r| r.source).collect())
}

/// D-99CWC, D-QCE8M, D-4E32E: a `replaced/` mark keeps its chain's changes sources, by the
/// mark's kind. A landing mark: a take leaves local landings off canon, untagged and in no
/// view. A view-op mark: a view moved back to its first op leaves its commit off every chain.
/// Each replays after a reopen, after a reindex, and in a dump's load.
#[test]
fn hfp3_replay_keeps_replaced_histories() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    // the landing mark
    let local = local_without_views(&mut w, &["mine"]);
    w.applied(w.base);
    let t = land_doc(&mut w.hub, "theirs");
    let out = w.pull_with(true, false).unwrap();
    assert_eq!(out.replaced, Some(local[0].to_string()));
    assert_eq!(chain(&w.local), [w.base, t]);
    let landed = changes_of(&w, &local);
    assert!(
        landed
            .iter()
            .all(|c| w.local.store().reader().landing_of(c).unwrap().is_none())
    );
    // the view-op mark: `v` commits `cv`, then its ref goes back to its first op
    let cv: Hash = write_in(
        &mut w.local,
        "v",
        json!([{"op": "create", "type": "doc", "fields": {"name": "kept", "title": "Kept", "doc_type": "page"}}]),
        "kept",
    )
    .change
    .parse()
    .unwrap();
    let reader = w.local.store().reader();
    let head = reader.view_head("v").unwrap().unwrap();
    let ops = reader.view_chain("v", &head.head).unwrap();
    let (root, _) = ops.last().unwrap().clone();
    drop(reader);
    let back = rdy_store::view::ViewHead {
        head: root,
        len: 0,
        ..head.clone()
    };
    w.local.store_mut().view_set_head("v", &back).unwrap();
    let canon = w
        .local
        .store()
        .reader()
        .sync_canon("origin")
        .unwrap()
        .unwrap();
    let mark = Replaced {
        kind: rdy_store::hub_canon::ReplacedKind::ViewOp,
        by: root,
        at_ms: 1_000_000,
    };
    w.local
        .store_mut()
        .write_pull_refs(
            "origin",
            canon,
            vec![(replaced_ref(&head.head), mark.encode())],
        )
        .unwrap();
    w.reopen();
    assert!(w.local.read().included("v").is_empty());
    // each source replays: after the reopen, after a reindex, and in a dump's load
    let check = |r: &mut Rdy, n: usize| {
        let a = replay_into(r, &format!("lands-{n}"), &landed).unwrap();
        assert_eq!(
            sorted(a.iter().map(|s| h(s)).collect()),
            sorted(landed.clone())
        );
        let b = replay_into(r, &format!("ops-{n}"), &[cv]).unwrap();
        assert_eq!(b, [cv.to_string()]);
    };
    check(&mut w.local, 1);
    w.local.reindex().unwrap();
    check(&mut w.local, 2);
    let file = w.dir.path().join("replaced.rdydump");
    w.local.read().dump(&file).unwrap();
    let to = w.dir.path().join("loaded");
    rdy_engine::load::load(&file, &to).unwrap();
    let mut loaded = Rdy::open(&to).unwrap();
    check(&mut loaded, 3);
}

// ---- r7855 (FAC-1231): rdy's own acceptance change needs no stored briefing ----

/// [`world`] with stable content: the shared canon holds a stable doc (section `s`, claim `c`), a
/// draft doc (section `notes`), two folders with long names, and one change that records a
/// briefing, so the briefing check is on.
struct Stable {
    w: World,
    s: String,
    c: String,
    notes: String,
    folders: [String; 2],
}

/// Writes `ops` into `view` with an editorial justification, citing a briefing of `briefed` in
/// canon when it names any block.
fn write_cited(r: &mut Rdy, view: &str, briefed: &[&str], ops: Value) -> WriteResult {
    let token = (!briefed.is_empty()).then(|| {
        let b = r
            .read()
            .brief(
                &Scope::Canon,
                &Coverage {
                    ids: briefed.iter().map(|s| s.to_string()).collect(),
                    path: None,
                },
                None,
            )
            .unwrap();
        b.register(&r.briefs());
        b.base.token.clone()
    });
    r.write_briefed(
        &session(Role::Writer),
        WriteRequest {
            view: view.into(),
            ops: parse_ops(serde_json::from_value(ops).unwrap()).unwrap(),
            justification: Some(Justification::Editorial {
                class: EditorialClass::Clarify,
                reason: "r7855".into(),
            }),
            message: view.into(),
        },
        token,
    )
    .unwrap()
}

fn stable_world() -> Stable {
    stable_world_with(|_, _| {})
}

/// [`stable_world`], where `more` lands on the hub, given the stable section, before the local
/// project is copied from it.
fn stable_world_with(more: impl FnOnce(&mut Rdy, &str)) -> Stable {
    let mut ids = BTreeMap::new();
    let mut w = world_after(|hub, _| {
        ids = write_cited(
            hub,
            "seed2",
            &[],
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "overview", "lifecycle": "stable"}},
                {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Refunds"}},
                {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "body": "Refunds take five days."},
                {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
                {"op": "create", "type": "section", "id": "$ns", "parent": "$n", "fields": {"title": "Loose"}},
                {"op": "create", "type": "folder", "id": "$f1", "fields": {"name": "handbook-for-every-team-in-the-company", "title": "Handbook"}},
                {"op": "create", "type": "folder", "id": "$f2", "fields": {"name": "guidance-for-every-team-in-the-company", "title": "Guidance"}}
            ]),
        )
        .created
        .into_iter()
        .collect();
        land_view(hub, "seed2", "seed2", LandOptions::default());
        // the first change that records a briefing: the check is on from here
        let claim: &String = &ids["$c"];
        write_cited(
            hub,
            "edit",
            &[claim],
            json!([{"op": "update", "id": claim, "body": "Refunds take four days."}]),
        );
        land_view(hub, "edit", "edit", LandOptions::default());
        more(hub, &ids["$s"]);
        hub.store().reader().canon_head().unwrap().unwrap()
    });
    let base = w.base;
    w.applied(base);
    let id = |k: &str| ids[k].clone();
    Stable {
        s: id("$s"),
        c: id("$c"),
        notes: id("$ns"),
        folders: [id("$f1"), id("$f2")],
        w,
    }
}

/// Answers each open change-plan item of `view` that readiness gates.
fn answer_items(r: &mut Rdy, view: &str) {
    let Ok(reply) = r.read().view_plan(view) else {
        return;
    };
    let inputs: Vec<PlanAnswerInput> = reply
        .items
        .iter()
        .filter_map(|row| {
            let PlanRow::Live(i) = row else { return None };
            if i.state != ItemState::Open || i.kind == PlanKind::UpdateImplementation || !i.stable {
                return None;
            }
            Some(PlanAnswerInput {
                item: i.id.clone(),
                act: *allowed_acts(i.kind).first()?,
                reason: Some("r7855: checked".into()),
            })
        })
        .collect();
    if !inputs.is_empty() {
        r.answer_plan(&session(Role::Writer), view, &inputs)
            .unwrap();
    }
}

/// Answers `view`'s change plan, then proposes and lands it.
fn land_stable(r: &mut Rdy, view: &str) -> Hash {
    answer_items(r, view);
    land_view(r, view, view, LandOptions::default())
}

/// Writes a proposed decision under section `parent` into `view`; returns its id.
fn write_decision(r: &mut Rdy, view: &str, briefed: &[&str], parent: &str) -> String {
    write_cited(
        r,
        view,
        briefed,
        json!([{"op": "create", "type": "decision", "id": "$x", "parent": parent,
            "fields": {"statement": "Finance approves refunds", "status": "proposed"}}]),
    )
    .created["$x"]
        .clone()
}

/// Lands a decision under the stable section in local; returns its id and landing.
fn local_stable_decision(t: &mut Stable) -> (String, Hash) {
    let s = t.s.clone();
    let x = write_decision(&mut t.w.local, "dec", &[&s], &s);
    let l = land_stable(&mut t.w.local, "dec");
    (x, l)
}

/// The hub lands another doc, then local pulls: every local landing replays.
fn pull_clean(w: &mut World, hub_doc: &str) -> PullOutcome {
    land_doc(&mut w.hub, hub_doc);
    let out = w.pull();
    assert_eq!(
        (out.status.as_str(), &out.not_replayed, &out.view),
        (PULLED, &vec![], &None),
        "{out:?}"
    );
    out
}

fn status_of(r: &Rdy, id: &str) -> String {
    let block = r
        .read()
        .block(&Scope::Canon, &BlockId::parse(id).unwrap())
        .unwrap();
    block.field_str("status").unwrap().to_string()
}

#[test]
fn r7855_a_paragraph_in_a_stable_doc_replays() {
    let mut t = stable_world();
    let s = t.s.clone();
    write_cited(
        &mut t.w.local,
        "para",
        &[&s],
        json!([{"op": "create", "type": "prose", "parent": s, "body": "Ask Finance."}]),
    );
    land_stable(&mut t.w.local, "para");
    assert_eq!(pull_clean(&mut t.w, "hub-doc").replayed.len(), 1);
}

#[test]
fn r7855_a_decision_in_a_draft_doc_replays() {
    let mut t = stable_world();
    let notes = t.notes.clone();
    let x = write_decision(&mut t.w.local, "dec", &[], &notes);
    land_view(&mut t.w.local, "dec", "dec", LandOptions::default());
    assert_eq!(pull_clean(&mut t.w, "hub-doc").replayed.len(), 1);
    assert_eq!(status_of(&t.w.local, &x), "accepted");
}

#[test]
fn r7855_a_decision_in_a_stable_doc_replays() {
    let mut t = stable_world();
    local_stable_decision(&mut t);
    assert_eq!(pull_clean(&mut t.w, "hub-doc").replayed.len(), 1);
}

#[test]
fn r7855_a_replayed_decision_landing_replays_again() {
    let mut t = stable_world();
    let (x, l) = local_stable_decision(&mut t);
    let sources = t.w.landing(&l).changes;
    assert_eq!(sources.len(), 2, "the author's change and the acceptance");

    pull_clean(&mut t.w, "hub-doc");
    let l1 = t.w.canon().unwrap();
    let first = t.w.landing(&l1);
    assert_eq!(first.rebased_from, [l]);
    assert_eq!(first.changes.len(), 2);
    for (source, replay) in sources.iter().zip(&first.changes) {
        let (source_change, replayed) = (t.w.change(source), t.w.change(replay));
        assert_eq!(replayed.links.replayed_from, Some(*source));
        assert_eq!(replayed.provenance, source_change.provenance);
        assert_eq!(replayed.links.briefing, source_change.links.briefing);
    }
    assert!(t.w.change(&sources[0]).links.briefing.is_some());
    assert_eq!(t.w.change(&sources[1]).links.briefing, None);
    assert_eq!(status_of(&t.w.local, &x), "accepted");

    pull_clean(&mut t.w, "hub-doc-2");
    let l2 = t.w.canon().unwrap();
    let second = t.w.landing(&l2);
    assert_eq!(second.rebased_from, [l1]);
    assert_eq!(
        t.w.change(&second.changes[1]).links.replayed_from,
        Some(first.changes[1])
    );
    assert_eq!(status_of(&t.w.local, &x), "accepted");
    // the evaluator passes each landing on its own base
    let st = t.w.local.read();
    for h in [l, l1, l2] {
        let record = st.reader().landing(&h).unwrap();
        let check = check_landing(&st, &record, &CheckInputs::of_state(&st)).unwrap();
        assert!(check.pass, "{check:#?}");
    }
}

/// Checks that landing `l` holds the author's change and an acceptance change that says
/// `message`, with no briefing; then both local landings replay.
fn replays_with_acceptance(t: &mut Stable, l: Hash, message: &str) {
    let changes = t.w.landing(&l).changes;
    let acceptance = t.w.change(changes.last().unwrap());
    assert_eq!(
        (changes.len(), acceptance.message.as_str()),
        (2, message),
        "{acceptance:?}"
    );
    assert_eq!(acceptance.links.briefing, None);
    assert_eq!(pull_clean(&mut t.w, "hub-doc").replayed.len(), 2);
}

#[test]
fn r7855_a_new_key_in_a_stable_doc_replays() {
    let mut t = stable_world();
    // both docs derive the key `guide`: their long paths keep only the leaf
    let guide = |folder: &str| {
        json!([{"op": "create", "type": "doc", "parent": folder, "fields": {
            "name": "guide", "title": "Guide", "doc_type": "overview", "lifecycle": "stable"}}])
    };
    let [f1, f2] = t.folders.clone();
    write_cited(&mut t.w.local, "a", &[], guide(&f1));
    write_cited(&mut t.w.local, "b", &[], guide(&f2));
    // `b` is proposed before `a` lands, so its key clashes only at its landing
    answer_items(&mut t.w.local, "b");
    let pb =
        t.w.local
            .propose(&session(Role::Writer), "b", "b", Some(common::TEST_SUMMARY))
            .unwrap();
    land_stable(&mut t.w.local, "a");
    let approver = session(Role::Approver);
    let moved = t.w.local.land(&approver, &pb.id).unwrap_err();
    assert_eq!(moved.code, E_PROPOSAL_MOVED, "{moved:#?}");
    let l = h(&t.w.local.land(&approver, &pb.id).unwrap());
    replays_with_acceptance(&mut t, l, "give new keys in b");
}

#[test]
fn r7855_a_new_order_key_in_a_stable_doc_replays() {
    let mut t = stable_world();
    let s = t.s.clone();
    // both append under the section from one canon, so they take one order key
    for (view, body) in [("a", "From a."), ("b", "From b.")] {
        write_cited(
            &mut t.w.local,
            view,
            &[&s],
            json!([{"op": "create", "type": "prose", "parent": s, "body": body}]),
        );
    }
    land_stable(&mut t.w.local, "a");
    let l = land_stable(&mut t.w.local, "b");
    replays_with_acceptance(&mut t, l, "give new order keys in b");
}

#[test]
fn r7855_a_parked_decision_view_proposes_and_lands() {
    let clock = pin_clock(1_000_000_000);
    let mut t = stable_world();
    let (x, l) = local_stable_decision(&mut t);
    let original = t.w.landing(&l);
    drop(clock);
    let _clock = pin_clock(2_000_000_000);
    let out = park(&mut t.w);
    assert_eq!(out.not_replayed[0].reason, StopReason::Strict);
    let st = t.w.local.read();
    let id = BlockId::parse(&x).unwrap();
    assert!(st.conflict_info(&pull_scope(), &id).unwrap().is_none());
    drop(st);
    // the view holds the author's change alone, so the decision is proposed again
    assert_eq!(parked_sources(&t.w), original.changes[..1]);
    assert_eq!(view_field(&t.w.local, &x, "status"), "proposed");

    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(card.contains(&format!("1 new: {x}")), "{card}");
    let landed = land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &x), "accepted");
    assert_fsck(&t.w.local);
    // the view's landing has its own acceptance, decided now
    let acceptance = acceptance_of(&t.w, landed);
    assert!(!original.changes.contains(&acceptance));
    let decided = |c: &Hash| match &t.w.change(c).ops[..] {
        [Op::Update { block, .. }] => {
            assert_eq!(block.id.to_string(), x);
            assert_eq!(block.field_str("status"), Some("accepted"));
            block.field_str("decided_at").unwrap().to_string()
        }
        other => panic!("{other:?}"),
    };
    assert_ne!(decided(&acceptance), decided(&original.changes[1]));
    // the view's landing replays on the next pull
    assert_eq!(pull_clean(&mut t.w, "hub-doc-2").replayed.len(), 1);
}

// ---- r7870 (FAC-1265, D-HE3DQ): a pull view gets no acceptance change ----

/// The hub lands another doc, then local pulls with `--strict`: each unpushed landing parks in
/// `pull-1`.
fn park(w: &mut World) -> PullOutcome {
    land_doc(&mut w.hub, "hub-doc");
    let out = w.pull_with(false, true).unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
    out
}

fn pull_scope() -> Scope {
    Scope::View("pull-1".into())
}

/// The sources of the changes of `pull-1`, in the view's order; a resolve's change has none.
fn parked_sources(w: &World) -> Vec<Hash> {
    w.local
        .read()
        .included("pull-1")
        .iter()
        .filter_map(|c| w.change(c).links.replayed_from)
        .collect()
}

fn view_field(r: &Rdy, id: &str, field: &str) -> String {
    let block = r
        .read()
        .block(&pull_scope(), &BlockId::parse(id).unwrap())
        .unwrap();
    block.field_str(field).unwrap().to_string()
}

fn propose_pull(r: &mut Rdy) -> ProposalInfo {
    answer_items(r, "pull-1");
    r.propose(&puller(), "pull-1", "pull", Some(common::TEST_SUMMARY))
        .unwrap()
}

fn approve_card(r: &Rdy, p: &ProposalInfo) -> String {
    let queue = r
        .read()
        .pending(&PendingQuery {
            person: session(Role::Approver).actor,
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .unwrap();
    queue
        .items
        .iter()
        .find(|i| i.kind == ItemKind::Approve && i.r#ref == p.r#ref)
        .unwrap_or_else(|| panic!("no approve card of {}", p.r#ref))
        .card
        .clone()
}

/// Confirms the cards of `p` and lands it; the landing passes the check on its own base.
fn land_pull(r: &mut Rdy, p: &ProposalInfo) -> Hash {
    common::confirm_exceptions(r, &session(Role::Approver), p);
    let l: Hash = r
        .land_with(&session(Role::Approver), &p.id, LandOptions::default())
        .unwrap_or_else(|e| panic!("land pull-1: {e:#?}"))
        .landing
        .parse()
        .unwrap();
    let check = check_of(r, l);
    assert!(check.pass, "{check:#?}");
    l
}

/// The acceptance change that the record of landing `l` names: its version is the approved
/// version's changes and that one.
fn acceptance_of(w: &World, l: Hash) -> Hash {
    let record = w.landing(&l);
    let approved = record
        .approved_version
        .expect("a separate approved version");
    assert_ne!(approved, record.proposal);
    let reader = w.local.store().reader();
    let approved = reader.proposal(&approved).unwrap().changes;
    let fin = reader.proposal(&record.proposal).unwrap().changes;
    let (last, rest) = fin.split_last().unwrap();
    assert_eq!(rest, approved);
    *last
}

#[test]
fn r7870_a_replayed_landing_parks_without_its_acceptance() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (x, _) = local_stable_decision(&mut t);
    pull_clean(&mut t.w, "hub-doc-0");
    let replayed = t.w.landing(&t.w.canon().unwrap()).changes;
    assert_eq!(replayed.len(), 2, "the author's change and the acceptance");
    park(&mut t.w);
    assert_eq!(parked_sources(&t.w), replayed[..1]);
    assert_eq!(view_field(&t.w.local, &x, "status"), "proposed");
    let p = propose_pull(&mut t.w.local);
    land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &x), "accepted");
}

#[test]
fn r7870_each_stop_cause_leaves_the_acceptance_out() {
    let _clock = pin_clock(1_000_000);
    #[derive(Clone, Copy, Debug)]
    enum Cause {
        Conflict,
        AfterStop,
        RequireUpToDate,
        NoSyncState,
    }
    for cause in [
        Cause::Conflict,
        Cause::AfterStop,
        Cause::RequireUpToDate,
        Cause::NoSyncState,
    ] {
        let mut t = stable_world();
        let doc = t.w.doc.clone();
        let retitle = json!([{"op": "update", "id": doc, "fields": {"title": "Local title"}}]);
        if let Cause::AfterStop = cause {
            land_title(&mut t.w.local, &doc, "Local title");
        }
        let s = t.s.clone();
        let x = write_decision(&mut t.w.local, "dec", &[&s], &s);
        if let Cause::Conflict = cause {
            write_cited(&mut t.w.local, "dec", &[], retitle);
        }
        let l = land_stable(&mut t.w.local, "dec");
        let changes = t.w.landing(&l).changes;
        let authored = &changes[..changes.len() - 1];
        match cause {
            Cause::Conflict | Cause::AfterStop => {
                land_title(&mut t.w.hub, &doc, "Hub title");
            }
            Cause::RequireUpToDate => {
                t.w.close_local();
                let config = t.w.dir.path().join("local/.rdy.yaml");
                let mut text = std::fs::read_to_string(&config).unwrap_or_default();
                text.push_str("reviews:\n  require_up_to_date: true\n");
                std::fs::write(&config, text).unwrap();
                t.w.local = Rdy::open(&t.w.dir.path().join("local")).unwrap();
                assert!(t.w.local.read().require_up_to_date());
                land_doc(&mut t.w.hub, "hub-doc");
            }
            Cause::NoSyncState => {
                t.w.forget_applied();
                land_doc(&mut t.w.hub, "hub-doc");
            }
        }
        let out = t.w.pull();
        assert_eq!(out.view.as_deref(), Some("pull-1"), "{cause:?}: {out:?}");
        let reason = out
            .not_replayed
            .iter()
            .find(|n| n.landing == l.to_string())
            .unwrap()
            .reason;
        let want = match cause {
            Cause::Conflict => StopReason::Conflict,
            Cause::AfterStop => StopReason::AfterStop,
            Cause::RequireUpToDate => StopReason::Strict,
            Cause::NoSyncState => StopReason::NoSyncState,
        };
        assert_eq!(reason, want, "{cause:?}");
        let held = parked_sources(&t.w);
        assert!(authored.iter().all(|c| held.contains(c)), "{cause:?}");
        assert!(!held.contains(changes.last().unwrap()), "{cause:?}");
        assert_eq!(
            view_field(&t.w.local, &x, "status"),
            "proposed",
            "{cause:?}"
        );
    }
}

/// Lands, on `r`, a decision under `parent` that supersedes decision `old`; returns its id and
/// the landing.
fn land_superseding(r: &mut Rdy, parent: &str, old: &str) -> (String, Hash) {
    let y = write_cited(
        r,
        "sup",
        &[parent],
        json!([{"op": "create", "type": "decision", "id": "$y", "parent": parent,
            "fields": {"statement": "Support approves refunds", "status": "proposed"},
            "links": {"supersedes": [{"target": old}]}}]),
    )
    .created["$y"]
        .clone();
    let l = land_stable(r, "sup");
    (y, l)
}

fn derived(r: &Rdy, id: &str) -> String {
    let st = r.read();
    let graph = st.graph(&Scope::Canon).unwrap();
    graph
        .status(&BlockId::parse(id).unwrap())
        .unwrap()
        .tag()
        .to_string()
}

#[test]
fn r7870_a_parked_superseding_decision_names_the_old_one() {
    let _clock = pin_clock(1_000_000);
    let mut old = String::new();
    let mut t = stable_world_with(|hub, s| {
        old = write_decision(hub, "old", &[s], s);
        land_stable(hub, "old");
    });
    let s = t.s.clone();
    let (y, _) = land_superseding(&mut t.w.local, &s, &old);
    let ordinary = derived(&t.w.local, &old);
    assert_eq!(ordinary, "superseded");
    park(&mut t.w);
    assert_eq!(derived(&t.w.local, &old), "live");
    assert_eq!(view_field(&t.w.local, &y, "status"), "proposed");

    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    let line = |name: &str| {
        card.lines()
            .find(|l| l.trim_start().starts_with(name))
            .unwrap_or_else(|| panic!("no {name}: {card}"))
            .to_string()
    };
    assert!(line("Decisions").contains(&y), "{card}");
    assert!(line("Supersedes").contains(&old), "{card}");
    assert!(line("Exceptions").contains(&y), "{card}");
    land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &y), "accepted");
    assert_eq!(derived(&t.w.local, &old), ordinary);
}

/// A decision and the decision that supersedes it, both landed locally and both parked.
#[test]
fn r7870_a_parked_pair_that_supersedes_lands() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (x, _) = local_stable_decision(&mut t);
    let s = t.s.clone();
    let (y, _) = land_superseding(&mut t.w.local, &s, &x);
    park(&mut t.w);
    assert_eq!(view_field(&t.w.local, &x, "status"), "proposed");
    assert_eq!(view_field(&t.w.local, &y, "status"), "proposed");
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(card.contains("2 new: "), "{card}");
    land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &x), "accepted");
    assert_eq!(derived(&t.w.local, &x), "superseded");
    assert_eq!(status_of(&t.w.local, &y), "accepted");
    assert_eq!(derived(&t.w.local, &y), "live");
    assert_fsck(&t.w.local);
}

/// A local decision landing, then a landing that sets its tracking field `built`, both parked.
struct Edited {
    t: Stable,
    x: String,
    created: Hash,
    edit: Hash,
}

fn parked_edit(built: &str) -> Edited {
    let mut t = stable_world();
    let (x, l1) = local_stable_decision(&mut t);
    write_cited(
        &mut t.w.local,
        "built",
        &[&x],
        json!([{"op": "update", "id": x, "fields": {"built": built}}]),
    );
    let l2 = land_stable(&mut t.w.local, "built");
    let created = t.w.landing(&l1).changes[0];
    let edit = t.w.landing(&l2).changes[0];
    park(&mut t.w);
    Edited {
        t,
        x,
        created,
        edit,
    }
}

/// Excludes from `pull-1` the change that replayed `source`.
fn exclude_source(t: &mut Stable, source: Hash) {
    let held: Vec<String> =
        t.w.local
            .read()
            .included("pull-1")
            .iter()
            .filter(|c| t.w.change(c).links.replayed_from == Some(source))
            .map(Hash::to_string)
            .collect();
    t.w.local
        .view_exclude(&puller(), "pull-1", &held, false)
        .unwrap_or_else(|e| panic!("exclude the edit: {e:#?}"));
}

/// The view orders its changes by their deps, then by source hash. The edit depends on the
/// left-out acceptance alone, so it must take that change's dep on the creation: else it comes
/// first whenever its hash sorts first. The loop runs until three variants had that hash order.
#[test]
fn r7870_an_edit_of_a_parked_decision_follows_its_creation() {
    let _clock = pin_clock(1_000_000);
    let mut edit_sorts_first = 0;
    for n in 0..48 {
        let mut e = parked_edit(&format!("{n}.0.0"));
        assert_eq!(parked_sources(&e.t.w), [e.created, e.edit], "variant {n}");
        exclude_source(&mut e.t, e.edit);
        assert_eq!(parked_sources(&e.t.w), [e.created], "variant {n}");
        edit_sorts_first += usize::from(e.edit < e.created);
        if edit_sorts_first == 3 {
            return;
        }
    }
    panic!("48 variants gave {edit_sorts_first} with the edit's hash first");
}

#[test]
fn r7870_an_edit_of_a_parked_decision_is_a_conflict() {
    let _clock = pin_clock(1_000_000);
    let Edited {
        mut t,
        x,
        created,
        edit,
    } = parked_edit("1.0.0");
    assert_eq!(parked_sources(&t.w), [created, edit], "nothing is dropped");
    let conflicts = t.w.local.read().conflicts(&pull_scope()).unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    assert_eq!(conflicts[0].block.to_string(), x);
    let p = propose_pull(&mut t.w.local);
    assert!(!p.ready, "{p:#?}");
    assert!(
        p.issues.iter().any(|i| i.code == E_CONFLICT_UNRESOLVED),
        "{:#?}",
        p.issues
    );
    let refused =
        t.w.local
            .view_resolve_landed(&puller(), "pull-1", &x)
            .unwrap_err();
    assert_eq!(refused.code, E_FROZEN, "{refused:#?}");

    exclude_source(&mut t, edit);
    assert!(
        t.w.local
            .read()
            .conflicts(&pull_scope())
            .unwrap()
            .is_empty()
    );
    assert_eq!(view_field(&t.w.local, &x, "status"), "proposed");
    let id = BlockId::parse(&x).unwrap();
    assert!(t.w.local.read().block(&Scope::Canon, &id).is_err());
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(card.contains(&format!("1 new: {x}")), "{card}");
    land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &x), "accepted");
    assert_fsck(&t.w.local);
    // the person writes the tracking field again, on canon
    write_cited(
        &mut t.w.local,
        "again",
        &[&x],
        json!([{"op": "update", "id": x, "fields": {"built": "1.0.0"}}]),
    );
    land_stable(&mut t.w.local, "again");
    let block = t.w.local.read().block(&Scope::Canon, &id).unwrap();
    assert_eq!(block.field_str("built"), Some("1.0.0"));
    assert_eq!(block.field_str("status"), Some("accepted"));
}

/// An editorial write into `pull-1` by its owner, citing a briefing of block `id` in the view.
fn resolve_write(r: &mut Rdy, id: &str, ops: Value) -> Result<WriteResult, RdyError> {
    let b = r
        .read()
        .brief(
            &pull_scope(),
            &Coverage {
                ids: vec![id.to_string()],
                path: None,
            },
            None,
        )
        .unwrap();
    b.register(&r.briefs());
    let token = b.base.token.clone();
    r.write_briefed(
        &puller(),
        WriteRequest {
            view: "pull-1".into(),
            ops: parse_ops(serde_json::from_value(ops).unwrap()).unwrap(),
            justification: Some(Justification::Editorial {
                class: EditorialClass::Clarify,
                reason: "r7870".into(),
            }),
            message: "resolve".into(),
        },
        Some(token),
    )
}

/// Both `a` and `b` append under the stable section, so `b`'s landing gives a new order key;
/// `c` then edits `b`'s paragraph. All three park: the edit has the acceptance's version as
/// its base, so it is a conflict. A write from the side that made the paragraph, with the
/// edited text, resolves it.
#[test]
fn r7870_an_edit_of_a_reordered_paragraph_is_a_conflict() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let s = t.s.clone();
    let ids: Vec<String> = [("a", "From a."), ("b", "From b.")]
        .map(|(view, body)| {
            write_cited(
                &mut t.w.local,
                view,
                &[&s],
                json!([{"op": "create", "type": "prose", "id": "$p", "parent": s, "body": body}]),
            )
            .created["$p"]
                .clone()
        })
        .into();
    land_stable(&mut t.w.local, "a");
    let lb = land_stable(&mut t.w.local, "b");
    assert_eq!(t.w.landing(&lb).changes.len(), 2, "a new order key");
    write_cited(
        &mut t.w.local,
        "c",
        &[&ids[1]],
        json!([{"op": "update", "id": ids[1], "body": "From b, edited."}]),
    );
    let lc = land_stable(&mut t.w.local, "c");
    let (created, edit) = (t.w.landing(&lb).changes[0], t.w.landing(&lc).changes[0]);
    park(&mut t.w);
    let held = parked_sources(&t.w);
    let at = |c: Hash| held.iter().position(|h| *h == c).unwrap();
    assert!(at(created) < at(edit), "{held:?}");
    let conflicts = t.w.local.read().conflicts(&pull_scope()).unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    assert_eq!(conflicts[0].block.to_string(), ids[1]);
    // the side that made the paragraph holds the order key the view holds
    let side = conflicts[0]
        .sides
        .iter()
        .find(|s| s.change.is_some_and(|c| t.w.change(&c).message == "b"))
        .and_then(|s| s.version)
        .unwrap();
    resolve_write(
        &mut t.w.local,
        &ids[1],
        json!([{"op": "update", "id": ids[1], "base": side.to_string(), "body": "From b, edited."}]),
    )
    .unwrap_or_else(|e| panic!("resolve: {e:#?}"));
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    assert_fsck(&t.w.local);
    let id = BlockId::parse(&ids[1]).unwrap();
    let block = t.w.local.read().block(&Scope::Canon, &id).unwrap();
    assert_eq!(block.body, "From b, edited.");
}

#[test]
fn r7870_the_parked_landing_and_its_acceptance_stay_readable() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (_, l) = local_stable_decision(&mut t);
    let record = t.w.landing(&l);
    let acceptance = acceptance_of(&t.w, l);
    let change = t.w.change(&acceptance);
    let out = park(&mut t.w);
    let tip = t.w.canon().unwrap();
    assert_eq!(out.replaced, Some(l.to_string()));
    let p = propose_pull(&mut t.w.local);
    land_pull(&mut t.w.local, &p);
    t.w.reopen();
    assert_eq!(t.w.replaced(&l).unwrap().by, tip);
    assert_eq!(t.w.landing(&l), record);
    assert_eq!(t.w.change(&acceptance), change);
}

#[test]
fn r7870_a_replay_by_hand_takes_the_named_acceptance() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (x, l) = local_stable_decision(&mut t);
    let changes = t.w.landing(&l).changes;
    land_doc(&mut t.w.hub, "hub-doc");
    t.w.pull_with(true, false).unwrap();
    let replayed = replay_into(&mut t.w.local, "again", &changes).unwrap();
    assert_eq!(
        sorted(replayed.iter().map(|s| h(s)).collect()),
        sorted(changes)
    );
    let id = BlockId::parse(&x).unwrap();
    let block =
        t.w.local
            .read()
            .block(&Scope::View("again".into()), &id)
            .unwrap();
    assert_eq!(block.field_str("status"), Some("accepted"));
}

#[test]
fn r7870_a_parked_choosing_landing_view_lands() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &c.x), "accepted");
    assert_fsck(&t.w.local);
}

/// D-3M81W: an acceptance that holds removed content gives its `removed` rows as before.
#[test]
fn r7870_a_removed_decision_keeps_the_rows_of_its_acceptance() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (x, l) = local_stable_decision(&mut t);
    let changes = t.w.landing(&l).changes;
    t.w.local
        .redact_in(
            &session(Role::Writer),
            "redact",
            RedactInput {
                targets: vec![x.clone()],
                reason_class: "secret".into(),
                reason: "a leaked token".into(),
                dry_run: false,
            },
        )
        .unwrap();
    land_stable(&mut t.w.local, "redact");
    let out = park(&mut t.w);
    let rows: Vec<&str> = out.removed.iter().map(|r| r.change.as_str()).collect();
    assert_eq!(
        rows,
        changes.iter().map(Hash::to_string).collect::<Vec<_>>()
    );
    assert!(parked_sources(&t.w).iter().all(|c| !changes.contains(c)));
}

/// Creates a section, edits it, and edits it again, each landed; with `kid`, a claim lands under
/// it before the last edit. A removal takes the first edit's version, then all park. The last
/// edit follows the creation, one write clears the conflict, and the view lands. Answers
/// whether the last edit's source hash is the smaller of the two.
fn parked_edit_after_a_removed_edit(i: u32, kid: bool) -> bool {
    const SECRET: &str = "r7911-leaked-token";
    let mut t = stable_world();
    let section = BlockId::parse(&t.s).unwrap();
    let block = t.w.local.read().block(&Scope::Canon, &section).unwrap();
    let doc = block.parent.unwrap().to_string();
    let part = write_cited(
        &mut t.w.local,
        "create",
        &[&doc],
        json!([{"op": "create", "type": "section", "id": "$n", "parent": doc, "fields": {"title": "Part"}}]),
    )
    .created["$n"]
        .clone();
    let id = BlockId::parse(&part).unwrap();
    let created = land_stable(&mut t.w.local, "create");
    let edit = |r: &mut Rdy, view: &str, title: &str| {
        let ops = json!([{"op": "update", "id": part, "fields": {"title": title}}]);
        write_cited(r, view, &[&part], ops);
        land_stable(r, view)
    };
    let secret = edit(&mut t.w.local, "secret", SECRET);
    let st = t.w.local.read();
    let version = st.materialized(&Scope::Canon).unwrap().version_of(&id);
    let version = version.unwrap();
    drop(st);
    let child = kid.then(|| {
        write_cited(
            &mut t.w.local,
            "kid",
            &[&part],
            json!([{"op": "create", "type": "claim", "parent": part, "body": "Kid."}]),
        );
        land_stable(&mut t.w.local, "kid")
    });
    let last = edit(&mut t.w.local, "last", &format!("clean {i}"));
    let first_change = |l: Hash| t.w.landing(&l).changes[0];
    let (created, secret, last) = (
        first_change(created),
        first_change(secret),
        first_change(last),
    );
    let child = child.map(first_change);
    t.w.local
        .redact_in(
            &session(Role::Writer),
            "redact",
            RedactInput {
                targets: vec![format!("{part}@{version}")],
                reason_class: "secret".into(),
                reason: "a leaked token".into(),
                dry_run: false,
            },
        )
        .unwrap();
    let redact = land_stable(&mut t.w.local, "redact");
    let removal = t.w.landing(&redact).checks[0];
    let out = park(&mut t.w);

    // the removed change gives its row and its mark, and is no source
    assert_eq!(
        out.removed,
        vec![sync_replay::RemovedBlock {
            block: part.clone(),
            change: secret.to_string(),
            removal: removal.to_string(),
        }]
    );
    let held = t.w.local.read().included("pull-1").to_vec();
    let mark = format!("removed:{removal}:{version}:{part}");
    assert!(
        held.iter()
            .any(|c| t.w.change(c).links.client_nonce.as_deref() == Some(mark.as_str()))
    );
    let sources = parked_sources(&t.w);
    assert!(!sources.contains(&secret));
    let at = |source: Hash| sources.iter().position(|c| *c == source).unwrap();
    let replay = |source: Hash| {
        let found = held
            .iter()
            .find(|c| t.w.change(c).links.replayed_from == Some(source));
        *found.unwrap()
    };
    // the last edit follows the creation
    let conflict = one_conflict(&t.w.local, &part);
    assert!(
        at(created) < at(last),
        "the edit sorts before the creation: {conflict:#?}"
    );
    assert!(t.w.change(&replay(last)).deps.contains(&replay(created)));
    if let Some(child) = child {
        assert!(at(created) < at(child));
    }

    // the conflict names the removed version and holds none of its text
    assert_eq!(conflict.base, Some(version), "{conflict:#?}");
    assert!(conflict.sides.iter().all(|s| s.change.is_some()));
    let reader = t.w.local.store().reader();
    assert_eq!(
        reader.redaction_of(kinds::BLOCK, &version).unwrap(),
        Some(removal)
    );
    let st = t.w.local.read();
    let info = st.conflict_info(&pull_scope(), &id).unwrap().unwrap();
    let shown = st.block(&pull_scope(), &id).unwrap();
    let text = format!("{info:?} {shown:?}");
    assert!(!text.contains(SECRET), "{text}");
    drop(st);

    // one write clears it, from the side that made the section, with a new title
    let made = conflict.sides.iter().filter_map(|s| s.version).find(|v| {
        let side = t.w.local.store().reader().get_block(v).unwrap();
        side.field_str("title") == Some("Part")
    });
    let ops = json!([{"op": "update", "id": part, "base": made.unwrap().to_string(),
        "fields": {"title": "New title"}}]);
    resolve_write(&mut t.w.local, &part, ops).unwrap();
    let left = t.w.local.read().conflicts(&pull_scope()).unwrap();
    assert!(left.is_empty(), "{left:#?}");
    let p = propose_pull(&mut t.w.local);
    land_pull(&mut t.w.local, &p);
    let landed = t.w.local.read().block(&Scope::Canon, &id).unwrap();
    assert_eq!(landed.field_str("title"), Some("New title"));
    if kid {
        child_of(&t.w.local, &Scope::Canon, &part, "Kid.");
    }
    assert_fsck(&t.w.local);
    last < created
}

#[test]
fn r7911_a_parked_edit_follows_its_creation_past_a_removed_change() {
    let _clock = pin_clock(1_000_000);
    both_hash_orders(|i| parked_edit_after_a_removed_edit(i, false));
}

#[test]
fn r7911_a_parked_edit_with_a_child_follows_its_creation_past_a_removed_change() {
    let _clock = pin_clock(1_000_000);
    both_hash_orders(|i| parked_edit_after_a_removed_edit(i, true));
}

/// A proposed version V of a briefed decision under the stable section, and V2 = V plus one
/// change committed with no briefing and no write funnel, whose block `edit` changes from the
/// view's version of the decision (or of the claim).
struct Forged {
    t: Stable,
    v: Hash,
    v2: ProposalInfo,
}

fn forged(edit_claim: bool, edit: impl FnOnce(&mut Block)) -> Forged {
    let mut t = stable_world();
    let s = t.s.clone();
    let x = write_decision(&mut t.w.local, "g", &[&s], &s);
    let propose = |r: &mut Rdy| {
        r.propose(&session(Role::Writer), "g", "g", Some(common::TEST_SUMMARY))
            .unwrap()
    };
    let v = h(&propose(&mut t.w.local).id);
    let target = if edit_claim { &t.c } else { &x };
    let old =
        t.w.local
            .read()
            .block(&Scope::View("g".into()), &BlockId::parse(target).unwrap())
            .unwrap();
    let mut block = old.clone();
    edit(&mut block);
    t.w.local
        .store_mut()
        .commit_to_view(
            "g",
            Change {
                view: "g".into(),
                ops: vec![Op::Update {
                    base: old.version_hash(),
                    block,
                }],
                deps: vec![],
                provenance: session(Role::Writer).provenance(),
                justification: None,
                message: "accept decisions in g".into(),
                links: ChangeLinks::default(),
                read_identity: None,
            },
        )
        .unwrap();
    t.w.local.invalidate();
    let v2 = propose(&mut t.w.local);
    assert_ne!(h(&v2.id), v);
    Forged { t, v, v2 }
}

/// An acceptance's own fields.
fn accept(b: &mut Block) {
    b.fields
        .insert("status".into(), FieldValue::Str("accepted".into()));
    b.fields.insert(
        "decided_at".into(),
        FieldValue::Str("2026-01-02T03:04:05Z".into()),
    );
}

impl Forged {
    /// The check of a landing record, which the store does not hold, of V2 with the approved
    /// version `approved`; whether it refuses the unbriefed change.
    fn record_refuses(&self, approved: Option<Hash>) -> bool {
        let st = self.t.w.local.read();
        let version = h(&self.v2.id);
        let mut record = st.reader().landing(&self.t.w.base).unwrap();
        record.read_identity = None;
        record.prev = st.canon_head();
        record.proposal = version;
        record.approved_version = approved;
        record.changes = st.reader().proposal(&version).unwrap().changes;
        let check = check_landing(&st, &record, &CheckInputs::of_state(&st)).unwrap();
        check.rows.iter().any(|i| i.code == E_BRIEF_REQUIRED)
    }
}

#[test]
fn r7855_an_authors_change_shaped_as_an_acceptance_is_refused() {
    let mut f = forged(false, accept);
    let e =
        f.t.w
            .local
            .land(&session(Role::Approver), &f.v2.id)
            .unwrap_err();
    assert!(
        e.issues.iter().any(|i| i.code == E_BRIEF_REQUIRED),
        "{e:#?}"
    );
    // a landing record that names no separate approved version
    assert!(f.record_refuses(None));
    assert!(f.record_refuses(Some(h(&f.v2.id))));
}

#[test]
fn r7855_a_forged_acceptance_that_edits_more_is_refused() {
    // the control: only the shape of an acceptance, named by the record, is exempt
    let f = forged(false, accept);
    assert!(!f.record_refuses(Some(f.v)));

    let body = forged(true, |b| b.body = "Refunds take one day.".into());
    assert!(body.record_refuses(Some(body.v)));
    let statement = forged(false, |b| {
        accept(b);
        b.fields.insert(
            "statement".into(),
            FieldValue::Str("Anyone approves".into()),
        );
    });
    assert!(statement.record_refuses(Some(statement.v)));
    let text = forged(false, |b| {
        accept(b);
        b.body = "Anyone approves.".into();
    });
    assert!(text.record_refuses(Some(text.v)));
    // decided_at with no acceptance of the status
    let clock = forged(false, |b| {
        b.fields.insert(
            "decided_at".into(),
            FieldValue::Str("2026-01-02T03:04:05Z".into()),
        );
    });
    assert!(clock.record_refuses(Some(clock.v)));
}

// ---- r7869 (FAC-1245): a landing that chose an alternative replays ----

/// A landing of local that chose member `first` of a set on a question, and records `x`, the
/// decision that answers it, under `parent`.
struct Chose {
    x: String,
    set: String,
    l: Hash,
}

/// Lands a question under `parent` in local, then makes a set of the views `x` and `y` on it,
/// each with a claim of its own; returns the question and the set. `cited` is the briefing of
/// the writes (none in a draft doc).
fn choice_views(t: &mut Stable, parent: &str, cited: &[&str]) -> (String, String) {
    let r = &mut t.w.local;
    let q = write_cited(
        r,
        "q",
        cited,
        json!([{"op": "create", "type": "question", "id": "$q", "parent": parent,
            "fields": {"prompt": "Who approves refunds?"}}]),
    )
    .created["$q"]
        .clone();
    land_stable(r, "q");
    for view in ["x", "y"] {
        write_cited(
            r,
            view,
            cited,
            json!([{"op": "create", "type": "claim", "parent": parent, "body": format!("alt {view}")}]),
        );
    }
    let members = [("first", "x"), ("second", "y")].map(|(label, view)| AltMemberInput {
        label: label.into(),
        view: view.into(),
    });
    let set = r
        .alt_create(&session(Role::Writer), "Approver", Some(&q), &members)
        .unwrap()
        .id;
    (q, set)
}

/// Writes a proposed decision under `parent` into `x`, answering `answers`; returns its id.
fn decide_in_x(t: &mut Stable, parent: &str, cited: &[&str], answers: &[&str]) -> String {
    write_cited(
        &mut t.w.local,
        "x",
        cited,
        json!([{"op": "create", "type": "decision", "id": "$x", "parent": parent,
            "fields": {"statement": "Finance approves refunds", "status": "proposed",
                "options": ["Support approves"], "needs_content": false},
            "links": {"answers": answers}}]),
    )
    .created["$x"]
        .clone()
}

/// Answers `x`'s change plan and proposes it, choosing member `first` of `set`.
fn propose_choice(t: &mut Stable, set: &str) -> ProposalInfo {
    let r = &mut t.w.local;
    answer_items(r, "x");
    let pick = AltPick {
        set: set.into(),
        chosen: "first".into(),
    };
    r.propose_with(
        &session(Role::Writer),
        "x",
        "x",
        None,
        Some(common::TEST_SUMMARY),
        Some(&pick),
    )
    .unwrap()
}

/// [`choice_views`], the decision that answers the question in `x`, and the landing of `x`.
fn local_choice(t: &mut Stable, parent: &str, cited: &[&str]) -> Chose {
    let (q, set) = choice_views(t, parent, cited);
    let x = decide_in_x(t, parent, cited, &[&q]);
    let p = propose_choice(t, &set);
    assert!(p.ready, "{:#?}", p.issues);
    let r = &mut t.w.local;
    common::confirm_exceptions(r, &session(Role::Approver), &p);
    let l = r
        .land_with(&session(Role::Approver), &p.id, LandOptions::default())
        .unwrap_or_else(|e| panic!("land x: {e:#?}"))
        .landing
        .parse()
        .unwrap();
    Chose { x, set, l }
}

fn stable_choice(t: &mut Stable) -> Chose {
    let s = t.s.clone();
    local_choice(t, &s, &[&s])
}

/// The check of the stored landing `l` on its own `prev`.
fn check_of(r: &Rdy, l: Hash) -> LandingCheck {
    let st = r.read();
    let record = st.reader().landing(&l).unwrap();
    check_landing(&st, &record, &CheckInputs::of_state(&st)).unwrap()
}

fn assert_fsck(r: &Rdy) {
    r.fsck().unwrap_or_else(|e| panic!("fsck: {e}"));
}

fn options_of(r: &Rdy, id: &str) -> Vec<String> {
    let block = r
        .read()
        .block(&Scope::Canon, &BlockId::parse(id).unwrap())
        .unwrap();
    let Some(FieldValue::List(items)) = block.fields.get("options") else {
        panic!("no options: {block:?}");
    };
    items
        .iter()
        .map(|i| match i {
            FieldValue::Str(s) => s.clone(),
            other => panic!("an option that is not text: {other:?}"),
        })
        .collect()
}

/// Pulls twice after the choosing landing `c.l`: each pull replays it and the question's
/// landing, the decision stays accepted with the options `c.l` wrote, and fsck passes.
fn replays_twice(t: &mut Stable, c: &Chose) {
    let written = options_of(&t.w.local, &c.x);
    assert_eq!(
        written,
        [
            "Support approves".to_string(),
            format!("second ({}/y, not chosen)", c.set)
        ]
    );
    let mut source = c.l;
    for doc in ["hub-doc", "hub-doc-2"] {
        assert_eq!(pull_clean(&mut t.w, doc).replayed.len(), 2);
        let replay = t.w.canon().unwrap();
        assert_eq!(t.w.landing(&replay).rebased_from, [source]);
        assert_eq!(status_of(&t.w.local, &c.x), "accepted");
        assert_eq!(options_of(&t.w.local, &c.x), written);
        assert_fsck(&t.w.local);
        for l in [source, replay] {
            let check = check_of(&t.w.local, l);
            assert!(check.pass, "{check:#?}");
        }
        source = replay;
    }
}

#[test]
fn r7869_a_choosing_landing_replays_and_replays_again() {
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    assert_fsck(&t.w.local);
    replays_twice(&mut t, &c);
}

#[test]
fn r7869_check_landing_passes_a_choosing_landing() {
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    let check = check_of(&t.w.local, c.l);
    assert!(check.pass, "{check:#?}");
}

#[test]
fn r7869_a_choice_in_a_draft_doc_replays() {
    let mut t = stable_world();
    let notes = t.notes.clone();
    let c = local_choice(&mut t, &notes, &[]);
    replays_twice(&mut t, &c);
}

#[test]
fn r7869_fsck_passes_after_a_parked_pull() {
    let mut t = stable_world();
    stable_choice(&mut t);
    assert_fsck(&t.w.local);
    land_doc(&mut t.w.hub, "hub-doc");
    let out = t.w.pull_with(false, true).unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
    assert_fsck(&t.w.local);
}

/// Commits an authored change to `x`, with no write funnel, that accepts `decisions`.
fn accept_by_hand(t: &mut Stable, decisions: &[&str]) {
    let ops = decisions
        .iter()
        .map(|id| {
            let old =
                t.w.local
                    .read()
                    .block(&Scope::View("x".into()), &BlockId::parse(id).unwrap())
                    .unwrap();
            let mut block = old.clone();
            accept(&mut block);
            Op::Update {
                base: old.version_hash(),
                block,
            }
        })
        .collect();
    t.w.local
        .store_mut()
        .commit_to_view(
            "x",
            Change {
                view: "x".into(),
                ops,
                deps: vec![],
                provenance: session(Role::Writer).provenance(),
                justification: None,
                message: "accept decisions in x".into(),
                links: ChangeLinks::default(),
                read_identity: None,
            },
        )
        .unwrap();
    t.w.local.invalidate();
}

/// A landing record that the hub did not write, of version `version` with the approved version
/// `approved`, on canon now.
fn forged_record(t: &Stable, set: &str, version: Hash, approved: Option<Hash>) -> LandingRecord {
    let st = t.w.local.read();
    let head = st.reader().landing(&st.canon_head().unwrap()).unwrap();
    let mut record = st.reader().landing(&t.w.base).unwrap();
    record.read_identity = None;
    record.prev = st.canon_head();
    record.state = head.state;
    record.proposal = version;
    record.approved_version = approved;
    record.changes = st.reader().proposal(&version).unwrap().changes;
    record.chosen = Some(AltChoice {
        set: st.resolve_alt(set).unwrap().0,
        member: "x".into(),
    });
    record
}

/// The check of `record` on its base, and its replay onto the same base by the pull's judge
/// (through `replay_test`), both refuse the choice.
fn assert_record_names_no_decision(t: &mut Stable, record: &LandingRecord) {
    let l = t.w.local.store_mut().put_landing_for_tests(record).unwrap();
    t.w.local.invalidate();
    let st = t.w.local.read();
    let inputs = CheckInputs::of_state(&st);
    let check = check_landing(&st, record, &inputs).unwrap();
    assert!(
        check.rows.iter().any(|i| i.code == E_ALT_DECISION),
        "{check:#?}"
    );
    let replay = replay_test(&st, &[l], st.canon_head(), &inputs).unwrap();
    let stop = replay.stop.expect("the replay stops");
    assert_eq!(stop.cause, ReplayStopCause::Gate, "{stop:#?}");
    let check = stop.check.unwrap();
    assert!(
        check.rows.iter().any(|i| i.code == E_ALT_DECISION),
        "{check:#?}"
    );
}

#[test]
fn r7869_a_record_that_names_no_decision_is_refused() {
    let mut t = stable_world();
    let s = t.s.clone();
    let (_, set) = choice_views(&mut t, &s, &[&s]);
    let v = h(&propose_choice(&mut t, &set).id);
    let record = forged_record(&t, &set, v, Some(v));
    assert_record_names_no_decision(&mut t, &record);
}

#[test]
fn r7869_an_acceptance_of_two_decisions_that_answer_nothing_is_refused() {
    let mut t = stable_world();
    let s = t.s.clone();
    let (_, set) = choice_views(&mut t, &s, &[&s]);
    let one = decide_in_x(&mut t, &s, &[&s], &[]);
    let two = decide_in_x(&mut t, &s, &[&s], &[]);
    let v = h(&propose_choice(&mut t, &set).id);
    accept_by_hand(&mut t, &[&one, &two]);
    let v2 = h(&propose_choice(&mut t, &set).id);
    // the record names V2's last change as its acceptance, so the target is looked for in V
    let record = forged_record(&t, &set, v2, Some(v));
    assert_record_names_no_decision(&mut t, &record);
}

#[test]
fn r7869_an_authors_version_that_names_no_decision_is_refused() {
    let refused = |p: &ProposalInfo| {
        assert!(!p.ready, "{p:#?}");
        assert!(
            p.issues.iter().any(|i| i.code == E_ALT_DECISION),
            "{:#?}",
            p.issues
        );
    };
    let mut t = stable_world();
    let s = t.s.clone();
    let (q, set) = choice_views(&mut t, &s, &[&s]);
    refused(&propose_choice(&mut t, &set));
    let x = decide_in_x(&mut t, &s, &[&s], &[&q]);
    let ready = propose_choice(&mut t, &set);
    assert!(ready.ready, "{:#?}", ready.issues);
    // V2 = V and an authored change shaped as the acceptance of the decision
    accept_by_hand(&mut t, &[&x]);
    let v2 = propose_choice(&mut t, &set);
    refused(&v2);
    let e =
        t.w.local
            .land(&session(Role::Approver), &v2.id)
            .unwrap_err();
    assert!(e.issues.iter().any(|i| i.code == E_ALT_DECISION), "{e:#?}");
}

/// Writes a version of set `set` that says landing `landing` chose it, and moves its ref there.
fn name_landing(r: &mut Rdy, set: &str, landing: Hash) {
    let (stable, version, mut next) = r.read().resolve_alt(set).unwrap();
    next.stable = Some(stable);
    next.prev = Some(version);
    next.status = AltStatus::Chosen {
        member: "x".into(),
        landing,
    };
    r.store_mut().put_alt_set(&next).unwrap();
    r.invalidate();
}

fn assert_fsck_says(r: &Rdy, what: &str) {
    let e = r.fsck().unwrap_err();
    assert!(e.message.contains(what), "{e}");
}

#[test]
fn r7869_fsck_refuses_a_set_that_names_another_landing() {
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    // the same choice on a landing that no canon landing and no mark reaches
    let mut record = t.w.landing(&c.l);
    record.read_identity = None;
    record.rebased_from = vec![c.l];
    let other =
        t.w.local
            .store_mut()
            .put_landing_for_tests(&record)
            .unwrap();
    name_landing(&mut t.w.local, &c.set, other);
    assert_fsck_says(&t.w.local, "which is not in canon's chain");
    // a mark reaches it: canon's choosing landing still does not reach it
    let by = t.w.canon().unwrap();
    let mark = Replaced {
        kind: rdy_store::hub_canon::ReplacedKind::Landing,
        by,
        at_ms: 1_000,
    };
    t.w.local
        .store_mut()
        .set_refs_unchecked_for_tests(vec![(replaced_ref(&other), mark.encode())])
        .unwrap();
    t.w.local.invalidate();
    assert_fsck_says(&t.w.local, "does not record this landing as its choice");
    // a landing of canon that records no choice
    let base = t.w.base;
    name_landing(&mut t.w.local, &c.set, base);
    assert_fsck_says(&t.w.local, "does not record choosing x");
}

/// The id of the block of `scope` under `parent` with body `body`.
fn child_of(r: &Rdy, scope: &Scope, parent: &str, body: &str) -> String {
    let st = r.read();
    let m = st.materialized(scope).unwrap();
    let parent_id = BlockId::parse(parent).unwrap();
    m.iter()
        .find(|b| b.parent.as_ref() == Some(&parent_id) && b.body == body)
        .map(|b| b.id.to_string())
        .unwrap_or_else(|| panic!("no block {body:?} under {parent}"))
}

/// The one conflict of `pull-1`, which is on block `id`.
fn one_conflict(r: &Rdy, id: &str) -> rdy_store::Conflict {
    let conflicts = r.read().conflicts(&pull_scope()).unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    assert_eq!(conflicts[0].block.to_string(), id);
    conflicts[0].clone()
}

/// A conflicted parent is not a lacking one (D-EHC2C): the decision's rationale replays under
/// the decision that the parked `built` edit left in conflict.
#[test]
fn r7870_a_child_of_an_edited_parked_decision_replays() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let s = t.s.clone();
    let x = write_cited(
        &mut t.w.local,
        "dec",
        &[&s],
        json!([
            {"op": "create", "type": "decision", "id": "$x", "parent": s,
             "fields": {"statement": "Finance approves refunds", "status": "proposed"}},
            {"op": "create", "type": "rationale", "parent": "$x", "body": "Because of audits."}
        ]),
    )
    .created["$x"]
        .clone();
    land_stable(&mut t.w.local, "dec");
    let built = json!([{"op": "update", "id": x, "fields": {"built": "1.0.0"}}]);
    write_cited(&mut t.w.local, "built", &[&x], built);
    let l = land_stable(&mut t.w.local, "built");
    let edit = t.w.landing(&l).changes[0];
    park(&mut t.w);
    one_conflict(&t.w.local, &x);
    let reason = child_of(&t.w.local, &pull_scope(), &x, "Because of audits.");

    exclude_source(&mut t, edit);
    let p = propose_pull(&mut t.w.local);
    land_pull(&mut t.w.local, &p);
    assert_eq!(status_of(&t.w.local, &x), "accepted");
    let held = child_of(&t.w.local, &Scope::Canon, &x, "Because of audits.");
    assert_eq!(held, reason);
    assert_fsck(&t.w.local);
}

/// Each of two views appends a section with a claim, so the second section gets a new order key;
/// a later landing retitles it. Its claim replays under the conflicted section.
#[test]
fn r7870_a_child_of_a_reordered_and_retitled_section_replays() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let s = BlockId::parse(&t.s).unwrap();
    let doc = t.w.local.read().block(&Scope::Canon, &s).unwrap();
    let doc = doc.parent.unwrap().to_string();
    let ids: Vec<String> = ["a", "b"]
        .map(|view| {
            let ops = json!([
                {"op": "create", "type": "section", "id": "$n", "parent": doc,
                 "fields": {"title": format!("Part {view}")}},
                {"op": "create", "type": "claim", "parent": "$n",
                 "body": format!("Claim {view}.")}
            ]);
            write_cited(&mut t.w.local, view, &[&doc], ops).created["$n"].clone()
        })
        .into();
    let section = &ids[1];
    land_stable(&mut t.w.local, "a");
    let lb = land_stable(&mut t.w.local, "b");
    assert_eq!(t.w.landing(&lb).changes.len(), 2, "a new order key");
    let retitle = json!([{"op": "update", "id": section, "fields": {"title": "Part b, edited"}}]);
    write_cited(&mut t.w.local, "c", &[section], retitle);
    land_stable(&mut t.w.local, "c");
    park(&mut t.w);
    let conflict = one_conflict(&t.w.local, section);
    let claim = child_of(&t.w.local, &pull_scope(), section, "Claim b.");

    // the side that made the section holds the order key the view holds
    let side = conflict
        .sides
        .iter()
        .find(|s| s.change.is_some_and(|c| t.w.change(&c).message == "b"))
        .and_then(|s| s.version)
        .unwrap();
    let resolved = json!([{"op": "update", "id": section, "base": side.to_string(),
        "fields": {"title": "Part b, edited"}}]);
    resolve_write(&mut t.w.local, section, resolved).unwrap_or_else(|e| panic!("resolve: {e:#?}"));
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    let held = child_of(&t.w.local, &Scope::Canon, section, "Claim b.");
    assert_eq!(held, claim);
    let id = BlockId::parse(section).unwrap();
    let block = t.w.local.read().block(&Scope::Canon, &id).unwrap();
    assert_eq!(block.field_str("title"), Some("Part b, edited"));
    assert_fsck(&t.w.local);
}

/// A shared doc, and an unpushed landing that retitles it and puts a block under it.
fn retitled_with_a_child() -> World {
    let mut w = world();
    let base = w.base;
    w.applied(base);
    let ops = json!([
        {"op": "update", "id": w.doc, "fields": {"title": "Local title"}},
        {"op": "create", "type": "prose", "parent": w.doc, "body": "A local child."}
    ]);
    write_in(&mut w.local, "e", ops, "e");
    land_view(&mut w.local, "e", "e", LandOptions::default());
    w
}

/// The hub retitles the doc too: the block under it replays, and the doc is a conflict.
#[test]
fn r7870_a_child_of_a_doc_that_both_sides_retitled_replays() {
    let _clock = pin_clock(1_000_000);
    let mut w = retitled_with_a_child();
    let doc = w.doc.clone();
    land_title(&mut w.hub, &doc, "Hub title");
    let out = w.pull_with(false, false).unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
    let conflict = one_conflict(&w.local, &doc);
    let child = child_of(&w.local, &pull_scope(), &doc, "A local child.");

    let local = conflict
        .sides
        .iter()
        .filter_map(|s| s.version)
        .find(|v| {
            let block = w.local.store().reader().get_block(v).unwrap();
            block.field_str("title") == Some("Local title")
        })
        .unwrap();
    let resolved = json!([{"op": "update", "id": doc, "base": local.to_string(),
        "fields": {"title": "Local title"}}]);
    resolve_write(&mut w.local, &doc, resolved).unwrap_or_else(|e| panic!("resolve: {e:#?}"));
    let p = propose_pull(&mut w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut w.local, &p);
    let held = child_of(&w.local, &Scope::Canon, &doc, "A local child.");
    assert_eq!(held, child);
    let id = BlockId::parse(&doc).unwrap();
    let block = w.local.read().block(&Scope::Canon, &id).unwrap();
    assert_eq!(block.field_str("title"), Some("Local title"));
    assert_fsck(&w.local);
}

/// The hub deleted the doc that the parked change retitles and adds a block under: the doc is a
/// conflict, and the block stands under it. A person keeps the doc, or deletes the block and it.
#[test]
fn r7870_a_child_of_a_doc_the_hub_deleted_parks() {
    let _clock = pin_clock(1_000_000);
    for keep in [true, false] {
        let mut w = retitled_with_a_child();
        let doc = w.doc.clone();
        let child = child_of(&w.local, &Scope::Canon, &doc, "A local child.");
        let delete = json!([{"op": "delete", "id": w.prose}, {"op": "delete", "id": w.doc}]);
        write_in(&mut w.hub, "work", delete, "work");
        land_view(&mut w.hub, "work", "work", LandOptions::default());
        let out = w.pull_with(false, false).unwrap();
        assert_eq!(out.view.as_deref(), Some("pull-1"), "{out:?}");
        let conflict = one_conflict(&w.local, &doc);
        let held = child_of(&w.local, &pull_scope(), &doc, "A local child.");
        assert_eq!(held, child);
        assert_not_ready(&mut w.local);

        let base = conflict.sides.iter().find_map(|s| s.version).unwrap();
        if keep {
            let ops = json!([{"op": "update", "id": doc, "base": base.to_string(),
                "fields": {"title": "Kept"}}]);
            resolve_write(&mut w.local, &doc, ops).unwrap();
        } else {
            resolve_write(&mut w.local, &child, json!([{"op": "delete", "id": child}])).unwrap();
            let ops = json!([{"op": "delete", "id": doc, "base": base.to_string()}]);
            resolve_write(&mut w.local, &doc, ops).unwrap();
        }
        assert_eq!(parentless(&w.local), []);
        let p = propose_pull(&mut w.local);
        assert!(p.ready, "{:#?}", p.issues);
        land_pull(&mut w.local, &p);
        assert_eq!(holds(&w.local, &Scope::Canon, &doc), keep);
        assert_eq!(holds(&w.local, &Scope::Canon, &child), keep);
        assert_fsck(&w.local);
    }
}

// ---- r7909 (FAC-1358, ISSUE-7909): a parked block whose parent is gone ----

/// The hub lands another doc, then local pulls with `--strict`: each unpushed landing parks in
/// `pull-1`, canon is the hub's tip, and `replaced/` keeps the old one.
fn park_stopped(w: &mut World) -> PullOutcome {
    land_doc(&mut w.hub, "hub-doc");
    let tip = w.hub.store().reader().canon_head().unwrap();
    let old = w.canon().unwrap();
    let out = w
        .pull_with(false, true)
        .unwrap_or_else(|e| panic!("pull: {e:#?}"));
    assert_eq!(
        (out.status.as_str(), out.view.as_deref()),
        (PULLED_WITH_CONFLICTS, Some("pull-1")),
        "{out:?}"
    );
    assert_eq!(w.canon(), tip);
    assert_eq!(out.replaced, Some(old.to_string()));
    assert!(w.replaced(&old).is_some());
    assert_fsck(&w.local);
    out
}

/// Each block of `pull-1` whose parent the view does not hold, with that parent.
fn parentless(r: &Rdy) -> Vec<(String, String)> {
    let st = r.read();
    let m = st.materialized(&pull_scope()).unwrap();
    m.iter()
        .filter_map(|b| {
            let p = b.parent.as_ref().filter(|p| m.get(p).is_none())?;
            Some((b.id.to_string(), p.to_string()))
        })
        .collect()
}

fn holds(r: &Rdy, scope: &Scope, id: &str) -> bool {
    let id = BlockId::parse(id).unwrap();
    r.read().materialized(scope).unwrap().get(&id).is_some()
}

fn assert_not_ready(r: &mut Rdy) {
    answer_items(r, "pull-1");
    let p = r
        .propose(&puller(), "pull-1", "pull", Some(common::TEST_SUMMARY))
        .unwrap();
    assert!(!p.ready, "{p:#?}");
    assert!(
        p.issues.iter().any(|i| i.code == E_CONFLICT_UNRESOLVED),
        "{:#?}",
        p.issues
    );
}

/// The doc that holds the stable section.
fn stable_doc(t: &Stable) -> String {
    let s = BlockId::parse(&t.s).unwrap();
    let section = t.w.local.read().block(&Scope::Canon, &s).unwrap();
    section.parent.unwrap().to_string()
}

/// A section, a section in it and a paragraph in that one, and a shared paragraph moved into
/// the top one, all deleted or moved out again by a later landing: no parked block stays under a
/// parent that is gone, so the view records no conflict and changes nothing.
#[test]
fn r7909_a_parked_block_and_its_child_deleted_later_park() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let base = w.base;
    w.applied(base);
    let (doc, prose) = (w.doc.clone(), w.prose.clone());
    let ops = json!([
        {"op": "create", "type": "section", "id": "$s", "parent": doc, "fields": {"title": "S"}},
        {"op": "create", "type": "section", "id": "$t", "parent": "$s", "fields": {"title": "T"}},
        {"op": "create", "type": "prose", "id": "$p", "parent": "$t", "body": "P"}
    ]);
    let made = write_in(&mut w.local, "e", ops, "e").created;
    let (s, t, p) = (&made["$s"], &made["$t"], &made["$p"]);
    land_view(&mut w.local, "e", "e", LandOptions::default());
    let into = json!([{"op": "move", "id": prose, "parent": s}]);
    write_in(&mut w.local, "m", into, "m");
    land_view(&mut w.local, "m", "m", LandOptions::default());
    let ops = json!([
        {"op": "delete", "id": p},
        {"op": "delete", "id": t},
        {"op": "move", "id": prose, "parent": doc},
        {"op": "delete", "id": s}
    ]);
    write_in(&mut w.local, "f", ops, "f");
    land_view(&mut w.local, "f", "f", LandOptions::default());

    park_stopped(&mut w);
    assert!(w.local.read().conflicts(&pull_scope()).unwrap().is_empty());
    assert_eq!(parentless(&w.local), []);
    assert_eq!(parked_sources(&w).len(), 3);
    for gone in [s, t, p] {
        assert!(!holds(&w.local, &pull_scope(), gone));
    }
    // the view's blocks are canon's: a person lands it, and the changes are recorded
    let proposed = propose_pull(&mut w.local);
    assert!(proposed.ready, "{:#?}", proposed.issues);
    land_pull(&mut w.local, &proposed);
    assert!(!holds(&w.local, &Scope::Canon, s));
    child_of(&w.local, &Scope::Canon, &doc, "scc3-secret-token");
    assert_fsck(&w.local);
}

/// The paragraph got a new order key, so its parked delete is a conflict and the view still
/// holds it, under a section that the view does not hold. Its own conflict records that.
#[test]
fn r7909_a_conflicted_child_of_a_section_deleted_later_parks() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let doc = stable_doc(&t);
    let ops = json!([{"op": "create", "type": "section", "id": "$n", "parent": doc,
        "fields": {"title": "Part"}}]);
    let n = write_cited(&mut t.w.local, "a", &[&doc], ops).created["$n"].clone();
    land_stable(&mut t.w.local, "a");
    let [first, second] = ["b", "c"].map(|v| {
        let ops = json!([{"op": "create", "type": "prose", "id": "$p", "parent": n, "body": v}]);
        write_cited(&mut t.w.local, v, &[&n], ops).created["$p"].clone()
    });
    land_stable(&mut t.w.local, "b");
    let lc = land_stable(&mut t.w.local, "c");
    assert_eq!(t.w.landing(&lc).changes.len(), 2, "a new order key");
    let ops = json!([
        {"op": "delete", "id": first},
        {"op": "delete", "id": second},
        {"op": "delete", "id": n}
    ]);
    write_cited(&mut t.w.local, "del", &[&n, &first, &second], ops);
    land_stable(&mut t.w.local, "del");

    park_stopped(&mut t.w);
    let conflict = one_conflict(&t.w.local, &second);
    assert_eq!(parentless(&t.w.local), [(second.clone(), n.clone())]);
    assert_not_ready(&mut t.w.local);
    // delete from the side that made the paragraph, not from the order key's side
    let made = conflict.sides.iter().find_map(|s| s.version).unwrap();
    let delete = json!([{"op": "delete", "id": second, "base": made.to_string()}]);
    resolve_write(&mut t.w.local, &second, delete).unwrap();
    assert_eq!(parentless(&t.w.local), []);
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    assert!(!holds(&t.w.local, &Scope::Canon, &n));
    assert_fsck(&t.w.local);
}

/// A section chain deleted, and the top id created again with a new child: the grandchild's
/// parent stays gone with its child, and the top section is a conflict.
#[test]
fn r7909_a_deleted_section_created_again_parks() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let doc = stable_doc(&t);
    let mut ids = vec![];
    for v in ["a", "b"] {
        let ops = json!([
            {"op": "create", "type": "section", "id": "$n", "parent": doc,
             "fields": {"title": format!("Part {v}")}},
            {"op": "create", "type": "section", "id": "$m", "parent": "$n",
             "fields": {"title": format!("Sub {v}")}},
            {"op": "create", "type": "claim", "id": "$k", "parent": "$m",
             "body": format!("Claim {v}.")}
        ]);
        let made = write_cited(&mut t.w.local, v, &[&doc], ops).created;
        ids = ["$n", "$m", "$k"].map(|k| made[k].clone()).into();
    }
    land_stable(&mut t.w.local, "a");
    land_stable(&mut t.w.local, "b");
    let (n, m, k) = (&ids[0], &ids[1], &ids[2]);
    let ops = json!([
        {"op": "delete", "id": k},
        {"op": "delete", "id": m},
        {"op": "delete", "id": n}
    ]);
    write_cited(&mut t.w.local, "x", &[n, m, k], ops);
    land_stable(&mut t.w.local, "x");
    let ops = json!([
        {"op": "create", "type": "section", "id": n, "parent": doc, "fields": {"title": "Again"}},
        {"op": "create", "type": "claim", "parent": n, "body": "New kid."}
    ]);
    write_cited(&mut t.w.local, "y", &[&doc], ops);
    land_stable(&mut t.w.local, "y");

    park_stopped(&mut t.w);
    let conflict = one_conflict(&t.w.local, n);
    assert_eq!(parentless(&t.w.local), []);
    assert!(!holds(&t.w.local, &pull_scope(), m));
    assert_not_ready(&mut t.w.local);
    let again = conflict.sides.iter().filter_map(|s| s.version).find(|v| {
        let side = t.w.local.store().reader().get_block(v).unwrap();
        side.field_str("title") == Some("Again")
    });
    let ops = json!([{"op": "update", "id": n, "base": again.unwrap().to_string(),
        "fields": {"title": "Again"}}]);
    resolve_write(&mut t.w.local, n, ops).unwrap();
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    child_of(&t.w.local, &Scope::Canon, n, "New kid.");
    assert!(!holds(&t.w.local, &Scope::Canon, m));
    assert_fsck(&t.w.local);
}

/// A section, an edit of it, and a block under it (a new claim, or with `moved` the shared one
/// moved there), each landed; a removal takes the section (`all`), or its first version only.
struct RemovedParent {
    t: Stable,
    doc: String,
    parent: String,
    child: String,
}

fn removed_parent(moved: bool, all: bool) -> RemovedParent {
    let mut t = stable_world();
    let doc = stable_doc(&t);
    let ops = json!([{"op": "create", "type": "section", "id": "$n", "parent": doc,
        "fields": {"title": "Part"}}]);
    let parent = write_cited(&mut t.w.local, "a", &[&doc], ops).created["$n"].clone();
    land_stable(&mut t.w.local, "a");
    let id = BlockId::parse(&parent).unwrap();
    let st = t.w.local.read();
    let first = st.materialized(&Scope::Canon).unwrap().version_of(&id);
    let first = first.unwrap();
    drop(st);
    let ops = json!([{"op": "update", "id": parent, "fields": {"title": "secret"}}]);
    write_cited(&mut t.w.local, "b", &[&parent], ops);
    land_stable(&mut t.w.local, "b");
    let child = if moved {
        let c = t.c.clone();
        let ops = json!([{"op": "move", "id": c, "parent": parent}]);
        write_cited(&mut t.w.local, "c", &[&parent, &c], ops);
        c
    } else {
        let ops = json!([{"op": "create", "type": "claim", "id": "$k", "parent": parent,
            "body": "Kid."}]);
        write_cited(&mut t.w.local, "c", &[&parent], ops).created["$k"].clone()
    };
    land_stable(&mut t.w.local, "c");
    let target = if all {
        parent.clone()
    } else {
        format!("{parent}@{first}")
    };
    let input = RedactInput {
        targets: vec![target],
        reason_class: "secret".into(),
        reason: "a leaked token".into(),
        dry_run: false,
    };
    t.w.local
        .redact_in(&session(Role::Writer), "redact", input)
        .unwrap();
    land_stable(&mut t.w.local, "redact");
    RemovedParent {
        t,
        doc,
        parent,
        child,
    }
}

/// The changes of `pull-1` that are a removal mark, or that replay a change of message `of`.
fn parked(w: &World, of: Option<&str>) -> Vec<String> {
    let held = w.local.read().included("pull-1").to_vec();
    held.iter()
        .filter(|c| {
            let change = w.change(c);
            match change.links.replayed_from {
                Some(source) => Some(w.change(&source).message.as_str()) == of,
                None => change.ops.is_empty(),
            }
        })
        .map(Hash::to_string)
        .collect()
}

/// Creates section `id` under `doc` in `pull-1`, citing a briefing of the doc in canon.
fn create_again(r: &mut Rdy, doc: &str, id: &str) -> Result<WriteResult, RdyError> {
    create_titled(r, doc, id, "New title")
}

/// [`create_again`] with title `title`.
fn create_titled(r: &mut Rdy, doc: &str, id: &str, title: &str) -> Result<WriteResult, RdyError> {
    let coverage = Coverage {
        ids: vec![doc.to_string()],
        path: None,
    };
    let b = r.read().brief(&Scope::Canon, &coverage, None).unwrap();
    b.register(&r.briefs());
    let ops = json!([{"op": "create", "type": "section", "id": id, "parent": doc,
        "fields": {"title": title}}]);
    r.write_briefed(
        &puller(),
        WriteRequest {
            view: "pull-1".into(),
            ops: parse_ops(serde_json::from_value(ops).unwrap()).unwrap(),
            justification: Some(Justification::Editorial {
                class: EditorialClass::Clarify,
                reason: "r7909".into(),
            }),
            message: "create it again".into(),
        },
        Some(b.base.token.clone()),
    )
}

/// Parks a [`removed_parent`] that lost the whole section; the person takes the mark out,
/// creates the section again and lands the view.
fn parks_under_a_removed_section(moved: bool) {
    let mut r = removed_parent(moved, true);
    let out = park_stopped(&mut r.t.w);
    assert!(out.removed.iter().all(|b| b.block == r.parent), "{out:?}");
    assert!(!out.removed.is_empty());
    let conflict = one_conflict(&r.t.w.local, &r.parent);
    assert_eq!(conflict.base, None, "{conflict:#?}");
    assert!(!holds(&r.t.w.local, &pull_scope(), &r.parent));
    assert_eq!(
        parentless(&r.t.w.local),
        [(r.child.clone(), r.parent.clone())]
    );
    assert_not_ready(&mut r.t.w.local);

    // the mark holds no text; without it the id is free to create
    let mark = parked(&r.t.w, None);
    r.t.w
        .local
        .view_exclude(&puller(), "pull-1", &mark, false)
        .unwrap();
    create_again(&mut r.t.w.local, &r.doc, &r.parent).unwrap();
    assert!(
        r.t.w
            .local
            .read()
            .conflicts(&pull_scope())
            .unwrap()
            .is_empty()
    );
    assert_eq!(parentless(&r.t.w.local), []);
    let p = propose_pull(&mut r.t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut r.t.w.local, &p);
    let id = BlockId::parse(&r.child).unwrap();
    let landed = r.t.w.local.read().block(&Scope::Canon, &id).unwrap();
    assert_eq!(landed.parent.unwrap().to_string(), r.parent);
    assert_fsck(&r.t.w.local);
}

#[test]
fn r7909_a_child_of_a_section_whose_creation_was_removed_parks() {
    let _clock = pin_clock(1_000_000);
    parks_under_a_removed_section(false);
}

#[test]
fn r7909_a_move_under_a_section_whose_creation_was_removed_parks() {
    let _clock = pin_clock(1_000_000);
    parks_under_a_removed_section(true);
}

/// Only the section's first version is removed, so the parked edit of it stays: the conflict is
/// on the section, which no source creates. The edit and the mark come out, and the section is
/// written again. The hashes order the edit and the claim: a claim that replayed after the edit
/// depends on it and leaves the view with it, so the person replays the claim by hand.
#[test]
fn r7909_a_child_of_a_section_whose_first_version_was_removed_parks() {
    let _clock = pin_clock(1_000_000);
    both_hash_orders(|_| {
        let mut r = removed_parent(false, false);
        park_stopped(&mut r.t.w);
        one_conflict(&r.t.w.local, &r.parent);
        assert_eq!(parentless(&r.t.w.local), []);
        child_of(&r.t.w.local, &pull_scope(), &r.parent, "Kid.");
        assert_not_ready(&mut r.t.w.local);

        let edit = parked(&r.t.w, Some("b"));
        let claim = r.t.w.change(&h(&parked(&r.t.w, Some("c"))[0]));
        let follows = claim.deps.contains(&h(&edit[0]));
        let mut out = parked(&r.t.w, None);
        out.extend(edit);
        r.t.w
            .local
            .view_exclude(&puller(), "pull-1", &out, true)
            .unwrap();
        create_again(&mut r.t.w.local, &r.doc, &r.parent).unwrap();
        assert_eq!(holds(&r.t.w.local, &pull_scope(), &r.child), !follows);
        if follows {
            let source = claim.links.replayed_from.unwrap().to_string();
            r.t.w
                .local
                .view_replay(&puller(), "pull-1", &[source])
                .unwrap();
        }
        let p = propose_pull(&mut r.t.w.local);
        assert!(p.ready, "{:#?}", p.issues);
        land_pull(&mut r.t.w.local, &p);
        child_of(&r.t.w.local, &Scope::Canon, &r.parent, "Kid.");
        assert_fsck(&r.t.w.local);
        follows
    });
}

#[test]
fn r7909_a_store_takes_writes_and_pulls_after_a_parked_block_without_a_parent() {
    let _clock = pin_clock(1_000_000);
    let mut r = removed_parent(false, true);
    park_stopped(&mut r.t.w);
    let conflict = one_conflict(&r.t.w.local, &r.parent);

    // the same store handle, with no reopen
    let ops = json!([{"op": "create", "type": "doc",
        "fields": {"name": "free", "title": "Free", "doc_type": "page"}}]);
    write_in(&mut r.t.w.local, "free", ops, "free");
    land_doc(&mut r.t.w.hub, "hub-doc-2");
    let out = r.t.w.pull_with(false, false).unwrap();
    assert_eq!((out.status.as_str(), &out.view), (PULLED, &None), "{out:?}");
    assert_eq!(one_conflict(&r.t.w.local, &r.parent), conflict);
    assert_fsck(&r.t.w.local);
}

#[test]
fn r7909_the_parked_conflict_holds_after_a_reopen_and_a_reindex() {
    let _clock = pin_clock(1_000_000);
    let mut r = removed_parent(false, true);
    park_stopped(&mut r.t.w);
    let conflict = one_conflict(&r.t.w.local, &r.parent);
    let held = parentless(&r.t.w.local);
    r.t.w.reopen();
    assert_eq!(one_conflict(&r.t.w.local, &r.parent), conflict);
    assert_eq!(parentless(&r.t.w.local), held);
    r.t.w.local.reindex().unwrap();
    assert_eq!(one_conflict(&r.t.w.local, &r.parent), conflict);
    assert_eq!(parentless(&r.t.w.local), held);
}

/// One write makes a section and a claim, with `kid` a later landing adds a second claim, and a
/// removal takes the first claim only. It removes the whole write, so the section, whose own
/// version stays, is removed content too.
struct RemovedSibling {
    t: Stable,
    doc: String,
    section: String,
    claim: String,
    kid: Option<String>,
}

fn removed_sibling(kid: bool) -> RemovedSibling {
    let mut t = stable_world();
    let doc = stable_doc(&t);
    let ops = json!([
        {"op": "create", "type": "section", "id": "$n", "parent": doc,
         "fields": {"title": "Hidden part"}},
        {"op": "create", "type": "claim", "id": "$x", "parent": "$n", "body": "secret-token."}
    ]);
    let made = write_cited(&mut t.w.local, "a", &[&doc], ops).created;
    let (section, claim) = (made["$n"].clone(), made["$x"].clone());
    land_stable(&mut t.w.local, "a");
    let kid = kid.then(|| {
        let ops = json!([{"op": "create", "type": "claim", "id": "$k", "parent": section,
            "body": "Kid."}]);
        let id = write_cited(&mut t.w.local, "b", &[&section], ops).created["$k"].clone();
        land_stable(&mut t.w.local, "b");
        id
    });
    let input = RedactInput {
        targets: vec![claim.clone()],
        reason_class: "secret".into(),
        reason: "a leaked token".into(),
        dry_run: false,
    };
    t.w.local
        .redact_in(&session(Role::Writer), "redact", input)
        .unwrap();
    land_stable(&mut t.w.local, "redact");
    RemovedSibling {
        t,
        doc,
        section,
        claim,
        kid,
    }
}

/// The blocks `pull-1` records a conflict on, sorted.
fn conflicted(r: &Rdy) -> Vec<String> {
    let conflicts = r.read().conflicts(&pull_scope()).unwrap();
    let mut blocks: Vec<String> = conflicts.iter().map(|c| c.block.to_string()).collect();
    blocks.sort();
    blocks
}

/// Parks a [`removed_sibling`]: the section and the claim are conflicts that name the removal
/// and show no text. The person takes the marks out and writes both again.
fn parks_a_removed_sibling(kid: bool) {
    let mut r = removed_sibling(kid);
    park_stopped(&mut r.t.w);
    let mut both = vec![r.section.clone(), r.claim.clone()];
    both.sort();
    assert_eq!(conflicted(&r.t.w.local), both);
    let under = r.kid.iter().map(|k| (k.clone(), r.section.clone()));
    assert_eq!(parentless(&r.t.w.local), under.collect::<Vec<_>>());

    let st = r.t.w.local.read();
    let id = BlockId::parse(&r.section).unwrap();
    let info = st.conflict_info(&pull_scope(), &id).unwrap().unwrap();
    let mut shown: Vec<&str> = info.sides.iter().map(|s| s.summary.as_str()).collect();
    shown.sort();
    let [view, mark] = shown[..] else {
        panic!("{info:#?}")
    };
    assert_eq!(view, "canon (deleted)");
    assert!(mark.contains("Content removed by redaction "), "{mark}");
    let compare = st.compare(&pull_scope(), &Scope::Canon).unwrap();
    let text = serde_json::to_string(&(&info, &compare)).unwrap();
    assert!(!text.contains("Hidden part"), "{text}");
    let held = st.conflicts(&pull_scope()).unwrap();
    drop(st);
    r.t.w.reopen();
    assert_eq!(r.t.w.local.read().conflicts(&pull_scope()).unwrap(), held);
    r.t.w.local.reindex().unwrap();
    assert_eq!(r.t.w.local.read().conflicts(&pull_scope()).unwrap(), held);
    assert_not_ready(&mut r.t.w.local);

    let marks = parked(&r.t.w, None);
    r.t.w
        .local
        .view_exclude(&puller(), "pull-1", &marks, false)
        .unwrap();
    create_again(&mut r.t.w.local, &r.doc, &r.section).unwrap();
    let ops = json!([{"op": "create", "type": "claim", "id": r.claim, "parent": r.section,
        "body": "No token."}]);
    resolve_write(&mut r.t.w.local, &r.section, ops).unwrap();
    assert_eq!(conflicted(&r.t.w.local), [] as [String; 0]);
    assert_eq!(parentless(&r.t.w.local), []);
    let p = propose_pull(&mut r.t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut r.t.w.local, &p);
    assert!(holds(&r.t.w.local, &Scope::Canon, &r.section));
    if let Some(k) = &r.kid {
        assert!(holds(&r.t.w.local, &Scope::Canon, k));
    }
    assert_fsck(&r.t.w.local);
}

#[test]
fn r7909_a_section_written_with_a_removed_claim_is_a_conflict_over_its_child() {
    let _clock = pin_clock(1_000_000);
    parks_a_removed_sibling(true);
}

#[test]
fn r7909_a_section_written_with_a_removed_claim_is_a_conflict_with_no_child() {
    let _clock = pin_clock(1_000_000);
    parks_a_removed_sibling(false);
}

// ---- r8104 (FAC-1528, ISSUE-8104): a create settles the conflict of a removed block ----

/// Every read of `pull-1` of blocks `ids`, as text. A read that refuses gives its refusal.
fn reads_of(r: &Rdy, ids: &[&str]) -> String {
    let st = r.read();
    let at = pull_scope();
    let mut out = vec![
        serde_json::to_string(&st.conflicts(&at).unwrap().len()).unwrap(),
        serde_json::to_string(&st.compare(&at, &Scope::Canon).unwrap()).unwrap(),
        serde_json::to_string(&st.view_show("pull-1").unwrap()).unwrap(),
    ];
    for id in ids {
        let id = BlockId::parse(id).unwrap();
        out.push(serde_json::to_string(&st.block(&at, &id).unwrap()).unwrap());
        out.push(serde_json::to_string(&st.conflict_info(&at, &id).unwrap()).unwrap());
        out.push(serde_json::to_string(&st.context(&at, &id).unwrap()).unwrap());
    }
    let coverage = Coverage {
        ids: ids.iter().map(|s| s.to_string()).collect(),
        path: None,
    };
    let b = st.brief(&at, &coverage, None).unwrap();
    out.push(serde_json::to_string(&b).unwrap());
    out.join("\n")
}

/// Proposes `pull-1` with every mark still in it, lands it and checks the store.
fn lands_with_its_marks(r: &mut Rdy, marks: &[String]) {
    assert!(!marks.is_empty());
    let p = propose_pull(r);
    assert!(p.ready, "{:#?}", p.issues);
    let l = land_pull(r, &p);
    let changes = r.store().reader().landing(&l).unwrap().changes;
    for mark in marks {
        assert!(changes.contains(&h(mark)), "{mark}: {changes:?}");
    }
    assert_fsck(r);
}

/// The section's own version was removed. The person creates it again under its id, with the
/// mark still in the view: the conflict ends and the view lands.
#[test]
fn r8104_a_create_settles_the_conflict_of_a_block_canon_does_not_hold() {
    let _clock = pin_clock(1_000_000);
    for moved in [false, true] {
        let mut r = removed_parent(moved, true);
        park_stopped(&mut r.t.w);
        let conflict = one_conflict(&r.t.w.local, &r.parent);
        assert_eq!(conflict.base, None, "{conflict:#?}");
        assert!(!holds(&r.t.w.local, &Scope::Canon, &r.parent));
        let marks = parked(&r.t.w, None);

        create_again(&mut r.t.w.local, &r.doc, &r.parent).unwrap();
        assert_eq!(conflicted(&r.t.w.local), [] as [String; 0]);
        assert_eq!(parentless(&r.t.w.local), []);
        lands_with_its_marks(&mut r.t.w.local, &marks);
        assert!(holds(&r.t.w.local, &Scope::Canon, &r.child));
    }
}

/// A section that only shared a write with the removed claim, and the claim, each created again
/// under its id with the marks in the view. The blocks hold the new text only, no read of the
/// view shows the old text, and no conflict comes back after a reopen or a reindex.
#[test]
fn r8104_creates_settle_a_removed_sibling_and_show_the_new_text_only() {
    let _clock = pin_clock(1_000_000);
    for kid in [true, false] {
        let mut r = removed_sibling(kid);
        park_stopped(&mut r.t.w);
        let marks = parked(&r.t.w, None);

        create_again(&mut r.t.w.local, &r.doc, &r.section).unwrap();
        assert_eq!(conflicted(&r.t.w.local), [r.claim.clone()]);
        let ops = json!([{"op": "create", "type": "claim", "id": r.claim, "parent": r.section,
            "body": "No token."}]);
        resolve_write(&mut r.t.w.local, &r.section, ops).unwrap();
        assert_eq!(conflicted(&r.t.w.local), [] as [String; 0]);
        assert_eq!(parentless(&r.t.w.local), []);

        let st = r.t.w.local.read();
        let id = BlockId::parse(&r.section).unwrap();
        let section = st.block(&pull_scope(), &id).unwrap();
        assert_eq!(section.field_str("title"), Some("New title"));
        let id = BlockId::parse(&r.claim).unwrap();
        assert_eq!(st.block(&pull_scope(), &id).unwrap().body, "No token.");
        drop(st);
        let text = reads_of(&r.t.w.local, &[&r.section, &r.claim]);
        assert!(text.contains("No token."), "{text}");
        for old in ["Hidden part", "secret-token"] {
            assert!(!text.contains(old), "{old}: {text}");
        }
        r.t.w.reopen();
        assert_eq!(conflicted(&r.t.w.local), [] as [String; 0]);
        r.t.w.local.reindex().unwrap();
        assert_eq!(conflicted(&r.t.w.local), [] as [String; 0]);
        lands_with_its_marks(&mut r.t.w.local, &marks);
    }
}

/// The section's own version was kept, so the same title gives the same version again.
#[test]
fn r8104_a_section_created_again_with_its_old_title_lands() {
    let _clock = pin_clock(1_000_000);
    let mut r = removed_sibling(true);
    let id = BlockId::parse(&r.section).unwrap();
    let version = |r: &Rdy, scope: &Scope| r.read().materialized(scope).unwrap().version_of(&id);
    let old = version(&r.t.w.local, &Scope::Canon);
    park_stopped(&mut r.t.w);
    let marks = parked(&r.t.w, None);

    create_titled(&mut r.t.w.local, &r.doc, &r.section, "Hidden part").unwrap();
    assert_eq!(version(&r.t.w.local, &pull_scope()), old);
    let ops = json!([{"op": "create", "type": "claim", "id": r.claim, "parent": r.section,
        "body": "No token."}]);
    resolve_write(&mut r.t.w.local, &r.section, ops).unwrap();
    assert_eq!(conflicted(&r.t.w.local), [] as [String; 0]);
    lands_with_its_marks(&mut r.t.w.local, &marks);
    assert!(holds(&r.t.w.local, &Scope::Canon, &r.section));
}

/// A create/create conflict has no base either, and no mark: a create under its id is refused.
#[test]
fn r8104_a_create_on_a_create_create_conflict_is_still_refused() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let claim = |doc: &str, body: &str| json!([{"op": "create", "type": "prose", "id": "p-PR0B1", "parent": doc, "body": body}]);
    let doc = w.doc.to_string();
    write_in(&mut w.local, "x", claim(&doc, "x's"), "x");
    let other: Hash = h(&write_in(&mut w.local, "y", claim(&doc, "y's"), "y").change);
    let include = rdy_store::ViewOpKind::Include {
        changes: vec![other],
    };
    w.local
        .store_mut()
        .view_append("x", vec![include], &session(Role::Writer).provenance())
        .unwrap();
    w.local.invalidate();
    let at = Scope::View("x".into());
    let conflicts = w.local.read().conflicts(&at).unwrap();
    assert_eq!(conflicts.len(), 1, "{conflicts:#?}");
    assert_eq!(conflicts[0].base, None);
    let ops = serde_json::from_value(claim(&doc, "third")).unwrap();
    let e = w
        .local
        .write(
            &session(Role::Writer),
            WriteRequest {
                view: "x".into(),
                ops,
                justification: None,
                message: "third".into(),
            },
        )
        .unwrap_err();
    assert_eq!(e.code, E_ALREADY_EXISTS, "{e:#?}");
    assert!(e.message.contains("conflicted"), "{e:#?}");
    assert_eq!(w.local.read().conflicts(&at).unwrap(), conflicts);
}

/// A removal conflict on a block canon holds: the person deletes the claim in the view and takes
/// its mark in again. The view reads the claim as absent, and a create under its id is refused.
#[test]
fn r8104_a_create_on_a_block_canon_holds_is_still_refused() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (s, c) = (t.s.clone(), t.c.clone());
    let ops = json!([
        {"op": "update", "id": c, "body": "Refunds take three days."},
        {"op": "create", "type": "claim", "id": "$x", "parent": s, "body": "secret-token."}
    ]);
    let claim = write_cited(&mut t.w.local, "a", &[&s, &c], ops).created["$x"].clone();
    land_stable(&mut t.w.local, "a");
    let input = RedactInput {
        targets: vec![claim],
        reason_class: "secret".into(),
        reason: "a leaked token".into(),
        dry_run: false,
    };
    t.w.local
        .redact_in(&session(Role::Writer), "redact", input)
        .unwrap();
    land_stable(&mut t.w.local, "redact");
    park_stopped(&mut t.w);

    let mark: Vec<String> = parked(&t.w, None)
        .into_iter()
        .filter(|m| t.w.change(&h(m)).links.client_nonce.unwrap().ends_with(&c))
        .collect();
    let local = &mut t.w.local;
    local
        .view_exclude(&puller(), "pull-1", &mark, false)
        .unwrap();
    resolve_write(local, &c, json!([{"op": "delete", "id": c}])).unwrap();
    local.view_include(&puller(), "pull-1", &mark).unwrap();
    assert!(holds(local, &Scope::Canon, &c));
    assert!(!holds(local, &pull_scope(), &c));
    let id = BlockId::parse(&c).unwrap();
    let conflicts = local.read().conflicts(&pull_scope()).unwrap();
    let conflict = conflicts.iter().find(|k| k.block == id).unwrap();
    assert_eq!(conflict.base, None, "{conflict:#?}");

    let ops = json!([{"op": "create", "type": "claim", "id": c, "parent": s, "body": "Anew."}]);
    let e = resolve_write(local, &s, ops).unwrap_err();
    assert_eq!(e.code, E_ALREADY_EXISTS, "{e:#?}");
    assert!(e.message.contains("conflicted"), "{e:#?}");
}

/// An older rdy recorded no conflict on that section, so it could land the view once the claim's
/// mark was out. The check of that landing still names no conflict; a propose here does.
#[test]
fn r7909_the_landing_check_passes_over_a_mark_an_older_rdy_showed_no_conflict_for() {
    let _clock = pin_clock(1_000_000);
    let mut r = removed_sibling(false);
    park_stopped(&mut r.t.w);
    let checked = |r: &mut RemovedSibling| {
        answer_items(&mut r.t.w.local, "pull-1");
        let p =
            r.t.w
                .local
                .propose(&puller(), "pull-1", "pull", Some(common::TEST_SUMMARY))
                .unwrap();
        let canon = r.t.w.canon().unwrap();
        let record = LandingRecord {
            prev: Some(canon),
            proposal: h(&p.id),
            approved_version: None,
            assessment: None,
            changes: r.t.w.local.read().included("pull-1").to_vec(),
            ..r.t.w.landing(&canon)
        };
        let st = r.t.w.local.read();
        let check = check_landing(&st, &record, &CheckInputs::of_state(&st)).unwrap();
        let conflicts: Vec<String> = check
            .rows
            .iter()
            .filter(|i| i.code == E_CONFLICT_UNRESOLVED)
            .map(|i| format!("{i:?}"))
            .collect();
        (p, conflicts)
    };
    // the removed claim's own conflict counts in both
    let (_, rows) = checked(&mut r);
    assert!(rows.iter().any(|i| i.contains(&r.claim)), "{rows:#?}");
    assert!(!rows.iter().any(|i| i.contains(&r.section)), "{rows:#?}");

    let mark: Vec<String> = parked(&r.t.w, None)
        .into_iter()
        .filter(|c| {
            let nonce = r.t.w.change(&h(c)).links.client_nonce.unwrap();
            nonce.ends_with(&r.claim)
        })
        .collect();
    r.t.w
        .local
        .view_exclude(&puller(), "pull-1", &mark, false)
        .unwrap();
    let (p, rows) = checked(&mut r);
    assert_eq!(rows, [] as [String; 0]);
    assert!(!p.ready);
    assert_eq!(conflicted(&r.t.w.local), [r.section.clone()]);
    assert_fsck(&r.t.w.local);
}

/// A section that canon holds gets two parked paragraphs, so one gets a new order key and its
/// parked delete is a conflict; a later landing deletes the section too.
#[test]
fn r7909_a_conflicted_child_of_a_canon_section_deleted_later_parks() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (s, c) = (t.s.clone(), t.c.clone());
    let [first, second] = ["b", "c"].map(|v| {
        let ops = json!([{"op": "create", "type": "prose", "id": "$p", "parent": s, "body": v}]);
        write_cited(&mut t.w.local, v, &[&s], ops).created["$p"].clone()
    });
    land_stable(&mut t.w.local, "b");
    land_stable(&mut t.w.local, "c");
    let ops = json!([
        {"op": "delete", "id": first},
        {"op": "delete", "id": second},
        {"op": "delete", "id": c},
        {"op": "delete", "id": s}
    ]);
    write_cited(&mut t.w.local, "del", &[&s, &c, &first, &second], ops);
    land_stable(&mut t.w.local, "del");

    park_stopped(&mut t.w);
    let conflict = one_conflict(&t.w.local, &second);
    assert_eq!(parentless(&t.w.local), [(second.clone(), s.clone())]);
    assert_not_ready(&mut t.w.local);
    let made = conflict.sides.iter().find_map(|s| s.version).unwrap();
    let delete = json!([{"op": "delete", "id": second, "base": made.to_string()}]);
    resolve_write(&mut t.w.local, &second, delete).unwrap();
    assert_eq!(parentless(&t.w.local), []);
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    assert!(!holds(&t.w.local, &Scope::Canon, &s));
    assert_fsck(&t.w.local);
}

/// A landing that only adds a block under a doc the hub deleted gives the view nothing to record
/// a conflict from, so the pull is still refused (ISSUE-7909 stays open for it).
#[test]
fn r7909_a_child_alone_under_a_doc_the_hub_deleted_is_still_refused() {
    let _clock = pin_clock(1_000_000);
    let mut w = world();
    let base = w.base;
    w.applied(base);
    let ops = json!([{"op": "create", "type": "prose", "parent": w.doc, "body": "A local child."}]);
    write_in(&mut w.local, "e", ops, "e");
    land_view(&mut w.local, "e", "e", LandOptions::default());
    let delete = json!([{"op": "delete", "id": w.prose}, {"op": "delete", "id": w.doc}]);
    write_in(&mut w.hub, "work", delete, "work");
    land_view(&mut w.hub, "work", "work", LandOptions::default());
    let e = w.pull_with(false, false).unwrap_err();
    assert_eq!(e.code, E_DEPS_MISSING, "{e:#?}");
}

// ---- r7908 (FAC-1497, D-QSQ1Y): a parked choice keeps its "not chosen" options ----

/// [`stable_choice`] with its own question and views, all named with `tag`: the set has the
/// chosen member `first` (view `x`) and one unchosen member per view of `unchosen`.
fn choice_of(t: &mut Stable, tag: &str, unchosen: &[(&str, &str)]) -> Chose {
    let s = t.s.clone();
    let chosen = format!("{tag}x");
    let q = write_cited(
        &mut t.w.local,
        &format!("{tag}q"),
        &[&s],
        json!([{"op": "create", "type": "question", "id": "$q", "parent": s,
            "fields": {"prompt": format!("Who approves {tag}refunds?")}}]),
    )
    .created["$q"]
        .clone();
    land_stable(&mut t.w.local, &format!("{tag}q"));
    let mut members = vec![("first".to_string(), chosen.clone())];
    members.extend(
        unchosen
            .iter()
            .map(|(label, view)| (label.to_string(), format!("{tag}{view}"))),
    );
    for (_, view) in &members {
        write_cited(
            &mut t.w.local,
            view,
            &[&s],
            json!([{"op": "create", "type": "claim", "parent": s, "body": format!("alt {view}")}]),
        );
    }
    let members: Vec<AltMemberInput> = members
        .into_iter()
        .map(|(label, view)| AltMemberInput { label, view })
        .collect();
    let set =
        t.w.local
            .alt_create(&session(Role::Writer), "Approver", Some(&q), &members)
            .unwrap()
            .id;
    let x = write_cited(
        &mut t.w.local,
        &chosen,
        &[&s],
        json!([{"op": "create", "type": "decision", "id": "$x", "parent": s,
            "fields": {"statement": format!("Finance approves {tag}refunds"), "status": "proposed",
                "options": ["Support approves"], "needs_content": false},
            "links": {"answers": [q]}}]),
    )
    .created["$x"]
        .clone();
    let p = propose_picking(
        &mut t.w.local,
        &session(Role::Writer),
        &chosen,
        &set,
        "first",
    );
    let l = land_pull(&mut t.w.local, &p);
    Chose { x, set, l }
}

/// Answers `view`'s change plan and proposes it, choosing member `member` of `set`.
fn propose_picking(r: &mut Rdy, s: &Session, view: &str, set: &str, member: &str) -> ProposalInfo {
    answer_items(r, view);
    let pick = AltPick {
        set: set.into(),
        chosen: member.into(),
    };
    let p = r
        .propose_with(s, view, view, None, Some(common::TEST_SUMMARY), Some(&pick))
        .unwrap();
    assert!(p.ready, "{:#?}", p.issues);
    p
}

fn propose_view(r: &mut Rdy, view: &str) -> ProposalInfo {
    answer_items(r, view);
    let p = r
        .propose(&puller(), view, view, Some(common::TEST_SUMMARY))
        .unwrap();
    assert!(p.ready, "{:#?}", p.issues);
    p
}

fn not_chosen(label: &str, set: &str, view: &str) -> String {
    format!("{label} ({set}/{view}, not chosen)")
}

/// What the choosing landing of [`stable_choice`] writes into its decision.
fn chosen_options(c: &Chose) -> Vec<String> {
    vec!["Support approves".into(), not_chosen("second", &c.set, "y")]
}

/// The `Considered options` value of decision `id` with the list `options`.
fn options_line(id: &str, options: &[String]) -> String {
    format!("{id} {}", serde_json::to_string(options).unwrap())
}

/// The value of each line of `card` that shows the fact `name`.
fn fact_lines(card: &str, name: &str) -> Vec<String> {
    card.lines()
        .filter_map(|l| l.trim().strip_prefix(name)?.strip_prefix("  "))
        .map(|v| v.trim().to_string())
        .collect()
}

/// A landing of [`stable_choice`], parked in `pull-1`.
fn parked_choice() -> (Stable, Chose) {
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    assert_eq!(options_of(&t.w.local, &c.x), chosen_options(&c));
    park(&mut t.w);
    (t, c)
}

#[test]
fn r7908_a_parked_choice_lands_with_its_not_chosen_options() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    let p = propose_pull(&mut t.w.local);
    let l = land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), chosen_options(&c));
    // the view's own acceptance change holds them
    let acceptance = t.w.change(&acceptance_of(&t.w, l));
    assert!(
        acceptance
            .ops
            .iter()
            .any(|op| matches!(op, Op::Update { block, .. }
            if block.id.to_string() == c.x && block.fields.contains_key("options"))),
        "{acceptance:#?}"
    );
    assert_fsck(&t.w.local);
}

fn assert_card_lists(card: &str, c: &Chose) {
    assert_eq!(
        fact_lines(card, "Considered options"),
        [options_line(&c.x, &chosen_options(c))],
        "{card}"
    );
    assert!(fact_lines(card, "Alternative set").is_empty(), "{card}");
    let at = |name: &str| {
        card.find(name)
            .unwrap_or_else(|| panic!("no {name}: {card}"))
    };
    assert!(at("  Decisions ") < at("  Considered options "), "{card}");
}

#[test]
fn r7908_the_card_lists_the_carried_options() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(fact_lines(&card, "Rule check").is_empty(), "{card}");
    assert_card_lists(&card, &c);
}

#[test]
fn r7908_the_card_lists_the_carried_options_with_a_pack_rule() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    // a rule that reads the options: it sees the ones the landing will write
    t.w.close_local();
    let local = t.w.dir.path().join("local");
    std::fs::create_dir_all(local.join(".rdy/packs")).unwrap();
    std::fs::write(
        local.join(".rdy/packs/r7908.yaml"),
        "name: r7908\nversion: \"1\"\nextends: rdy-standard\nrules:\n  - name: no-second\n    \
         select: type = decision\n    require: not fields.options ^= \"second (\"\n    \
         severity: advisory\n    message: second is listed\n    fix: none\n",
    )
    .unwrap();
    let config = local.join(".rdy.yaml");
    let text = std::fs::read_to_string(&config).unwrap_or_default();
    let mut lines: Vec<&str> = text.lines().filter(|l| !l.starts_with("pack:")).collect();
    lines.push("pack: r7908");
    std::fs::write(&config, lines.join("\n") + "\n").unwrap();
    t.w.local = Rdy::open(&local).unwrap();
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(
        fact_lines(&card, "Rule check")
            .iter()
            .any(|l| l.contains("second is listed")),
        "{card}"
    );
    assert_card_lists(&card, &c);
}

/// Removes the decision's version that the acceptance change of landing `c.l` wrote, and lands
/// the removal: the change's content is erased, the proposed version in the view is not.
fn erase_acceptance(t: &mut Stable, c: &Chose) {
    let acceptance = t.w.change(&acceptance_of(&t.w, c.l));
    let version = acceptance
        .ops
        .iter()
        .find_map(|op| match op {
            Op::Update { block, .. } if block.id.to_string() == c.x => Some(block.version_hash()),
            _ => None,
        })
        .unwrap();
    t.w.local
        .redact_in(
            &session(Role::Writer),
            "redact",
            RedactInput {
                targets: vec![format!("{}@{version}", c.x)],
                reason_class: "secret".into(),
                reason: "a leaked token".into(),
                dry_run: false,
            },
        )
        .unwrap();
    land_stable(&mut t.w.local, "redact");
}

fn assert_moved(e: &RdyError) {
    assert_eq!(e.code, E_PROPOSAL_MOVED, "{e:#?}");
    assert!(
        e.message.contains("the considered options changed"),
        "{e:#?}"
    );
}

/// Two lines; the removal then erases the acceptance that gives the second one.
#[test]
fn r7908_a_card_that_shows_a_line_the_landing_would_not_write_is_moved() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let one = stable_choice(&mut t);
    let two = choice_of(&mut t, "two-", &[("second", "y")]);
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert_eq!(fact_lines(&card, "Considered options").len(), 2, "{card}");
    let (kept, erased) = if one.x < two.x {
        (one, two)
    } else {
        (two, one)
    };
    erase_acceptance(&mut t, &erased);
    common::confirm_exceptions(&mut t.w.local, &session(Role::Approver), &p);
    let tip = t.w.canon();
    let e =
        t.w.local
            .land_with(&session(Role::Approver), &p.id, LandOptions::default())
            .unwrap_err();
    assert_moved(&e);
    assert_eq!(t.w.canon(), tip, "nothing written");
    let fresh = propose_view(&mut t.w.local, "pull-1");
    let card = approve_card(&t.w.local, &fresh);
    let lines = fact_lines(&card, "Considered options");
    assert_eq!(lines.len(), 1, "{card}");
    assert!(lines[0].starts_with(&format!("{} ", kept.x)), "{card}");
    land_pull(&mut t.w.local, &fresh);
    assert_eq!(options_of(&t.w.local, &erased.x), ["Support approves"]);
    assert_eq!(options_of(&t.w.local, &kept.x).len(), 2);
}

/// Takes into `to`, over the shared `base`, the canon of `from` at its tip.
fn take_canon(to: &mut Rdy, from: &Rdy, base: Hash, dir: &Path) {
    let reader = from.store().reader();
    let tip = reader.canon_head().unwrap().unwrap();
    let repo_id = reader.repo_id().unwrap();
    drop(reader);
    let mut out = Vec::new();
    stream_export::write_history(
        &from.read(),
        StreamPurpose::CanonHistory,
        tip,
        Some(base),
        &BTreeSet::new(),
        &mut out,
    )
    .unwrap();
    let path = dir.join("take-batch");
    std::fs::write(&path, out).unwrap();
    let state = SyncCanon {
        repo_id: repo_id.unwrap(),
        url: URL_X.into(),
        fetched: Some(base),
        applied: Some(base),
        held: None,
    };
    to.store_mut()
        .write_sync("x", vec![SyncStep::Canon(state)])
        .unwrap();
    let target = FetchTarget {
        remote: "x".into(),
        url: URL_X.into(),
        purpose: StreamPurpose::CanonHistory,
        root: tip,
        view: None,
    };
    sync_fetch::fetch(to, &[File::open(&path).unwrap()], &target).unwrap();
    let out = sync_replay::pull(
        to,
        &puller(),
        &PullRequest {
            remote: "x".into(),
            hub: HubState {
                repo_id,
                canon: Some(tip),
            },
            take: true,
            strict: false,
        },
    )
    .unwrap();
    assert_eq!(out.canon, Some(tip.to_string()), "{out:?}");
}

/// The other direction: the second machine gets the set-aside landing only after it has made
/// the card, so its landing would now write a line that the card did not show. It takes a canon
/// that holds the landing and then takes its old canon again: its canon is the card's, and a
/// `replaced/` mark keeps the landing.
#[test]
fn r7908_a_landing_that_would_write_a_line_the_card_did_not_show_is_moved() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    // a copy of the local project whose canon still holds the choosing landing
    t.w.close_local();
    let (local, before) = (t.w.dir.path().join("local"), t.w.dir.path().join("before"));
    copy_dir(&local, &before);
    t.w.local = Rdy::open(&local).unwrap();
    park(&mut t.w);
    send_view(&t.w.local, &mut t.w.hub, t.w.dir.path(), "pull-1");
    let p = propose_view(&mut t.w.hub, "pull-1");
    let card = approve_card(&t.w.hub, &p);
    assert!(fact_lines(&card, "Considered options").is_empty(), "{card}");

    let tip = t.w.hub.store().reader().canon_head().unwrap().unwrap();
    take_canon(
        &mut t.w.hub,
        &Rdy::open(&before).unwrap(),
        t.w.base,
        t.w.dir.path(),
    );
    let out = sync_replay::pull(
        &mut t.w.hub,
        &puller(),
        &PullRequest {
            remote: "x".into(),
            hub: HubState {
                repo_id: t.w.local.store().reader().repo_id().unwrap(),
                canon: Some(tip),
            },
            take: true,
            strict: false,
        },
    )
    .unwrap();
    assert_eq!(out.replaced, Some(c.l.to_string()), "{out:?}");
    assert_eq!(
        t.w.hub.store().reader().canon_head().unwrap(),
        Some(tip),
        "the card's canon"
    );

    common::confirm_exceptions(&mut t.w.hub, &session(Role::Approver), &p);
    let e =
        t.w.hub
            .land_with(&session(Role::Approver), &p.id, LandOptions::default())
            .unwrap_err();
    assert_moved(&e);
    assert_eq!(
        t.w.hub.store().reader().canon_head().unwrap(),
        Some(tip),
        "nothing written"
    );
    let fresh = propose_view(&mut t.w.hub, "pull-1");
    assert_card_lists(&approve_card(&t.w.hub, &fresh), &c);
    land_pull(&mut t.w.hub, &fresh);
    assert_eq!(options_of(&t.w.hub, &c.x), chosen_options(&c));
    assert_fsck(&t.w.hub);
}

#[test]
fn r7908_two_parked_choices_get_their_own_options() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let one = stable_choice(&mut t);
    let two = choice_of(&mut t, "two-", &[("other", "y")]);
    let second = vec![
        "Support approves".to_string(),
        not_chosen("other", &two.set, "two-y"),
    ];
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    let mut want = [(&one.x, chosen_options(&one)), (&two.x, second.clone())];
    want.sort();
    assert_eq!(
        fact_lines(&card, "Considered options"),
        want.map(|(id, o)| options_line(id, &o)),
        "{card}"
    );
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &one.x), chosen_options(&one));
    assert_eq!(options_of(&t.w.local, &two.x), second);
    assert_fsck(&t.w.local);
}

/// The view `pull-1` also chooses, in a set of its own, so its landing writes one option more
/// than the first landing did; a second pull sets that landing aside.
#[test]
fn r7908_a_view_landing_set_aside_again_gives_its_own_options() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    let s = t.s.clone();
    write_cited(
        &mut t.w.local,
        "z",
        &[&s],
        json!([{"op": "create", "type": "claim", "parent": s, "body": "alt z"}]),
    );
    let members = [("here", "pull-1"), ("there", "z")].map(|(label, view)| AltMemberInput {
        label: label.into(),
        view: view.into(),
    });
    let again =
        t.w.local
            .alt_create(&puller(), "Again", None, &members)
            .unwrap()
            .id;
    let mut all = chosen_options(&c);
    all.push(not_chosen("there", &again, "z"));
    let p = propose_picking(&mut t.w.local, &puller(), "pull-1", &again, "here");
    // one decision that chooses and carries: one line, in the choice's form
    let card = approve_card(&t.w.local, &p);
    assert_eq!(
        fact_lines(&card, "Considered options"),
        [serde_json::to_string(&all).unwrap()],
        "{card}"
    );
    assert_eq!(fact_lines(&card, "Alternative set").len(), 1, "{card}");
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), all);

    land_doc(&mut t.w.hub, "hub-doc-2");
    let out = t.w.pull_with(false, true).unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-2"), "{out:?}");
    let p = propose_view(&mut t.w.local, "pull-2");
    let card = approve_card(&t.w.local, &p);
    assert_eq!(
        fact_lines(&card, "Considered options"),
        [options_line(&c.x, &all)],
        "{card}"
    );
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), all);
    assert_fsck(&t.w.local);
}

/// The `Considered options` lines of the assessment that landing `l` stores.
fn stored_options(r: &Rdy, l: &Hash) -> Vec<String> {
    let reader = r.store().reader();
    let assessment = reader.landing(l).unwrap().assessment.expect("assessed");
    let facts = reader.assessment(&assessment).unwrap().card.facts;
    facts
        .into_iter()
        .filter(|f| f.starts_with("Considered options: "))
        .collect()
}

/// The view's landing chose and carried. In its clean replay the acceptance change is already
/// there, and the stored assessment still lists each option once, in the accepted block's order.
#[test]
fn r8100_a_clean_replay_of_a_landing_that_chose_and_carried_stores_the_whole_list() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    let s = t.s.clone();
    write_cited(
        &mut t.w.local,
        "z",
        &[&s],
        json!([{"op": "create", "type": "claim", "parent": s, "body": "alt z"}]),
    );
    let members = [("here", "pull-1"), ("there", "z")].map(|(label, view)| AltMemberInput {
        label: label.into(),
        view: view.into(),
    });
    let again =
        t.w.local
            .alt_create(&puller(), "Again", None, &members)
            .unwrap()
            .id;
    let mut all = chosen_options(&c);
    all.push(not_chosen("there", &again, "z"));
    let p = propose_picking(&mut t.w.local, &puller(), "pull-1", &again, "here");
    let l = land_pull(&mut t.w.local, &p);
    let want = [format!(
        "Considered options: {}",
        serde_json::to_string(&all).unwrap()
    )];
    assert_eq!(stored_options(&t.w.local, &l), want);

    assert_eq!(pull_clean(&mut t.w, "hub-doc-2").replayed.len(), 1);
    let replay = t.w.canon().unwrap();
    assert_eq!(t.w.landing(&replay).rebased_from, [l]);
    assert_eq!(stored_options(&t.w.local, &replay), want);
    assert_eq!(options_of(&t.w.local, &c.x), all);
}

#[test]
fn r7908_the_views_options_come_first_and_none_is_written_twice() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let c = choice_of(&mut t, "", &[("second", "y"), ("third", "w")]);
    let (second, third) = (
        not_chosen("second", &c.set, "y"),
        not_chosen("third", &c.set, "w"),
    );
    park(&mut t.w);
    let held = json!(["Support approves", third, "Nobody approves"]);
    resolve_write(
        &mut t.w.local,
        &c.x,
        json!([{"op": "update", "id": c.x, "fields": {"options": held}}]),
    )
    .unwrap_or_else(|e| panic!("write: {e:#?}"));
    let want = vec![
        "Support approves".to_string(),
        third,
        "Nobody approves".to_string(),
        second,
    ];
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert_eq!(
        fact_lines(&card, "Considered options"),
        [options_line(&c.x, &want)],
        "{card}"
    );
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), want);
}

/// Sends view `view` of `from` to `to` as a push and a pull of the view do: the view history
/// stream, its fetch and the view pull.
fn send_view(from: &Rdy, to: &mut Rdy, dir: &Path, view: &str) {
    let head = from.store().reader().view_head(view).unwrap().unwrap().head;
    let mut out = Vec::new();
    stream_export::write_history(
        &from.read(),
        StreamPurpose::ViewHistory,
        head,
        None,
        &BTreeSet::new(),
        &mut out,
    )
    .unwrap();
    let path = dir.join("view-batch");
    std::fs::write(&path, out).unwrap();
    let target = FetchTarget {
        remote: "origin".into(),
        url: URL.into(),
        purpose: StreamPurpose::ViewHistory,
        root: head,
        view: Some(view.into()),
    };
    sync_fetch::fetch(to, &[File::open(&path).unwrap()], &target).unwrap();
    let reader = to.store().reader();
    let hub = HubState {
        repo_id: reader.repo_id().unwrap(),
        canon: reader.canon_head().unwrap(),
    };
    drop(reader);
    let pulled = sync_views::pull_views(
        to,
        &puller(),
        &sync_views::ViewPullRequest {
            remote: "origin".into(),
            hub,
            views: vec![(view.into(), Some(head))],
            take: false,
        },
    )
    .unwrap();
    assert!(pulled.iter().all(|p| p.refusal.is_none()), "{pulled:#?}");
}

/// The hub's copy stands for a second machine: it never held the landing that was set aside.
#[test]
fn r7908_a_machine_without_the_set_aside_landing_writes_no_entries() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    send_view(&t.w.local, &mut t.w.hub, t.w.dir.path(), "pull-1");
    let p = propose_view(&mut t.w.hub, "pull-1");
    let card = approve_card(&t.w.hub, &p);
    assert!(fact_lines(&card, "Considered options").is_empty(), "{card}");
    land_pull(&mut t.w.hub, &p);
    assert_eq!(options_of(&t.w.hub, &c.x), ["Support approves"]);
    assert_fsck(&t.w.hub);
}

/// A proposal does not travel with a view: where the line showed, it cannot land on the other
/// machine. A proposal made there shows no line.
#[test]
fn r7908_a_proposal_does_not_travel_to_the_other_machine() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    let p = propose_pull(&mut t.w.local);
    assert_card_lists(&approve_card(&t.w.local, &p), &c);
    send_view(&t.w.local, &mut t.w.hub, t.w.dir.path(), "pull-1");
    let tip = t.w.hub.store().reader().canon_head().unwrap();
    let e =
        t.w.hub
            .land_with(&session(Role::Approver), &p.id, LandOptions::default())
            .unwrap_err();
    assert_eq!(e.code, "E_NOT_FOUND", "{e:#?}");
    assert_eq!(t.w.hub.store().reader().canon_head().unwrap(), tip);
    let there = propose_view(&mut t.w.hub, "pull-1");
    let card = approve_card(&t.w.hub, &there);
    assert!(fact_lines(&card, "Considered options").is_empty(), "{card}");
}

#[test]
fn r7908_an_erased_acceptance_change_gives_no_entries() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    erase_acceptance(&mut t, &c);
    assert_eq!(view_field(&t.w.local, &c.x, "status"), "proposed");
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(fact_lines(&card, "Considered options").is_empty(), "{card}");
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), ["Support approves"]);
    assert_fsck(&t.w.local);
}

/// D-F3D6B, the first case: the removal erases the proposed version of one decision that the
/// view's acceptance change started from, and leaves the accepted version. That change accepted
/// two decisions; neither gets its entries.
#[test]
fn r7908_an_erased_proposed_version_gives_no_entries_to_either_decision() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let one = stable_choice(&mut t);
    let two = choice_of(&mut t, "two-", &[("second", "y")]);
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    let l = land_pull(&mut t.w.local, &p);
    let acceptance = acceptance_of(&t.w, l);
    land_doc(&mut t.w.hub, "hub-doc-2");
    let out = t.w.pull_with(false, true).unwrap();
    assert_eq!(out.view.as_deref(), Some("pull-2"), "{out:?}");
    // without the removal both decisions have their line
    let p = propose_view(&mut t.w.local, "pull-2");
    let card = approve_card(&t.w.local, &p);
    assert_eq!(fact_lines(&card, "Considered options").len(), 2, "{card}");

    let (proposed, accepted) =
        t.w.change(&acceptance)
            .ops
            .iter()
            .find_map(|op| match op {
                Op::Update { base, block } if block.id.to_string() == one.x => {
                    Some((*base, block.version_hash()))
                }
                _ => None,
            })
            .unwrap();
    // the view moves on from the proposed version, so the removal takes no content it shows
    let scope = Scope::View("pull-2".into());
    let b =
        t.w.local
            .read()
            .brief(
                &scope,
                &Coverage {
                    ids: vec![one.x.clone()],
                    path: None,
                },
                None,
            )
            .unwrap();
    b.register(&t.w.local.briefs());
    let edit = json!([{"op": "update", "id": one.x, "fields": {"statement": "Again"}}]);
    t.w.local
        .write_briefed(
            &puller(),
            WriteRequest {
                view: "pull-2".into(),
                ops: parse_ops(serde_json::from_value(edit).unwrap()).unwrap(),
                justification: Some(Justification::Editorial {
                    class: EditorialClass::Clarify,
                    reason: "r7908".into(),
                }),
                message: "edit".into(),
            },
            Some(b.base.token.clone()),
        )
        .unwrap();
    t.w.local
        .redact_in(
            &session(Role::Writer),
            "redact",
            RedactInput {
                targets: vec![format!("{}@{proposed}", one.x)],
                reason_class: "secret".into(),
                reason: "a leaked token".into(),
                dry_run: false,
            },
        )
        .unwrap();
    land_stable(&mut t.w.local, "redact");
    let reader = t.w.local.store().reader();
    assert!(
        reader
            .redaction_of(kinds::BLOCK, &proposed)
            .unwrap()
            .is_some()
    );
    assert_eq!(reader.redaction_of(kinds::BLOCK, &accepted).unwrap(), None);
    drop(reader);

    let p = propose_view(&mut t.w.local, "pull-2");
    let card = approve_card(&t.w.local, &p);
    assert!(fact_lines(&card, "Considered options").is_empty(), "{card}");
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &one.x), ["Support approves"]);
    assert_eq!(options_of(&t.w.local, &two.x), ["Support approves"]);
    assert_fsck(&t.w.local);
}

#[test]
fn r7908_a_replay_by_hand_after_a_take_gives_the_entries() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    let landing = t.w.landing(&c.l);
    let question = t.w.landing(&landing.prev.unwrap()).changes;
    // the author's changes alone, without the acceptance change
    let (_, authored) = landing.changes.split_last().unwrap();
    let sources: Vec<Hash> = question.iter().chain(authored).copied().collect();
    land_doc(&mut t.w.hub, "hub-doc");
    t.w.pull_with(true, false).unwrap();
    replay_into(&mut t.w.local, "again", &sources).unwrap();
    let p = propose_view(&mut t.w.local, "again");
    let card = approve_card(&t.w.local, &p);
    assert_eq!(
        fact_lines(&card, "Considered options"),
        [options_line(&c.x, &chosen_options(&c))],
        "{card}"
    );
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), chosen_options(&c));
}

#[test]
fn r7908_the_pull_and_the_views_landing_leave_the_set_as_it_was() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    let before = t.w.local.read().resolve_alt(&c.set).unwrap();
    assert!(
        matches!(&before.2.status, AltStatus::Chosen { member, landing }
            if member == "x" && *landing == c.l),
        "{:?}",
        before.2.status
    );
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    let l = land_pull(&mut t.w.local, &p);
    assert_eq!(t.w.local.read().resolve_alt(&c.set).unwrap(), before);
    assert_fsck(&t.w.local);
    let record = t.w.landing(&l);
    assert_eq!(record.chosen, None);
    let reader = t.w.local.store().reader();
    for version in [record.proposal, record.approved_version.unwrap()] {
        assert_eq!(reader.proposal(&version).unwrap().alternative, None);
    }
}

#[test]
fn r7908_the_views_landing_replays_with_its_options() {
    let _clock = pin_clock(1_000_000);
    let (mut t, c) = parked_choice();
    let p = propose_pull(&mut t.w.local);
    let l = land_pull(&mut t.w.local, &p);
    assert_eq!(pull_clean(&mut t.w, "hub-doc-2").replayed.len(), 1);
    let replay = t.w.canon().unwrap();
    assert_eq!(t.w.landing(&replay).rebased_from, [l]);
    assert_eq!(options_of(&t.w.local, &c.x), chosen_options(&c));
    assert_fsck(&t.w.local);
    let check = check_of(&t.w.local, replay);
    assert!(check.pass, "{check:#?}");
}

/// A replayed landing's record names the acceptance change of its source; the entries are read
/// from the replay of it that the landing holds.
#[test]
fn r7908_a_replayed_choosing_landing_parks_and_keeps_its_options() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let c = stable_choice(&mut t);
    assert_eq!(pull_clean(&mut t.w, "hub-doc-0").replayed.len(), 2);
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert_card_lists(&card, &c);
    land_pull(&mut t.w.local, &p);
    assert_eq!(options_of(&t.w.local, &c.x), chosen_options(&c));
    assert_fsck(&t.w.local);
}

/// A pin, not part of D-QSQ1Y: `a` and `b` append, so `b`'s landing gives its paragraph a new
/// order key, and `c` then deletes it. All three park: the delete has the acceptance's version
/// as its base, so it is a recorded conflict, which a write of the delete resolves.
#[test]
fn r7908_pin_a_delete_of_a_reordered_paragraph_is_a_conflict() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let s = t.s.clone();
    let ids: Vec<String> = [("a", "From a."), ("b", "From b.")]
        .map(|(view, body)| {
            write_cited(
                &mut t.w.local,
                view,
                &[&s],
                json!([{"op": "create", "type": "prose", "id": "$p", "parent": s, "body": body}]),
            )
            .created["$p"]
                .clone()
        })
        .into();
    land_stable(&mut t.w.local, "a");
    let lb = land_stable(&mut t.w.local, "b");
    assert_eq!(t.w.landing(&lb).changes.len(), 2, "a new order key");
    write_cited(
        &mut t.w.local,
        "c",
        &[&ids[1]],
        json!([{"op": "delete", "id": ids[1]}]),
    );
    land_stable(&mut t.w.local, "c");
    park(&mut t.w);
    let conflict = one_conflict(&t.w.local, &ids[1]);
    let side = conflict
        .sides
        .iter()
        .find(|s| s.change.is_some_and(|c| t.w.change(&c).message == "b"))
        .and_then(|s| s.version)
        .unwrap();
    resolve_write(
        &mut t.w.local,
        &ids[1],
        json!([{"op": "delete", "id": ids[1], "base": side.to_string()}]),
    )
    .unwrap_or_else(|e| panic!("resolve: {e:#?}"));
    assert!(
        t.w.local
            .read()
            .conflicts(&pull_scope())
            .unwrap()
            .is_empty()
    );
    let p = propose_pull(&mut t.w.local);
    assert!(p.ready, "{:#?}", p.issues);
    land_pull(&mut t.w.local, &p);
    assert_fsck(&t.w.local);
    let id = BlockId::parse(&ids[1]).unwrap();
    assert!(t.w.local.read().block(&Scope::Canon, &id).is_err());
}

#[test]
fn r7908_a_parked_decision_with_no_choice_has_no_line() {
    let _clock = pin_clock(1_000_000);
    let mut t = stable_world();
    let (x, _) = local_stable_decision(&mut t);
    park(&mut t.w);
    let p = propose_pull(&mut t.w.local);
    let card = approve_card(&t.w.local, &p);
    assert!(card.contains(&format!("1 new: {x}")), "{card}");
    assert!(fact_lines(&card, "Considered options").is_empty(), "{card}");
    land_pull(&mut t.w.local, &p);
}
