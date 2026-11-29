//! r6206 (D-DAXES, D-4W1ZR, D-FPHWP, D-SDSV2; O5, O12): a stored ruleset covers an agent call
//! when one of its instructions' `act:`, `type:` or `area:` selectors matches the call's acts and
//! the blocks it addressed. A covering ruleset the session never held warns once, last in the
//! reply, and is counted each time where its owner counts; nothing is refused. A proposal's card
//! freezes the rulesets its proposer never held. Each test writes the expected words out here,
//! so that the test owns them.
use crate::mcp_kungfu::{Wire, advisories, claim};
use rdy_daemon::instructions::PersonReader;
use rdy_engine::Scope;
use rdy_engine::answer::AnswerRequest;
use rdy_engine::answer::relay::RelayInput;
use rdy_engine::engine::{Engine, Local};
use rdy_engine::instructions::PersonHost;
use rdy_engine::kungfu_counts::{FILE_NAME, Recorder};
use rdy_engine::kungfu_session::SessionRegistry;
use rdy_engine::pending::{CARD_MAX_TOKENS, Item, PendingQuery};
use rdy_engine::{Rdy, RdyError, ReadState, Session};
use rdy_mcp::notify::NotifyHub;
use rdy_mcp::server::{RdyServer, serve};
use rdy_model::{BlockId, Hash, Role};
use rdy_qa::fixtures::{land, write};
use rdy_qa::instructions::{Authored, Dir, Set, World, author};
use rdy_qa::mcp::DEADLINE;
use rdy_render::approver::item_page;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

const PERSON: &str = "human:qa";
const MESSAGE: &str = "A ruleset covers this action and has not been loaded.";
const MORE_FIX: &str =
    "Load each named ruleset with rdy_instructions; the next reply names the rest.";
const FACT: &str = "Instruction coverage";
const NOT_HELD: &str = "Not held by the proposing session: ";
const RULE_TEXT: &str = "Secret rule wording";

/// A pack with the area `payments`, extending `rdy-standard`.
const TEAM_PACK: &str = "\
name: team
version: \"1\"
extends: rdy-standard
areas:
  payments:
    paths: [payments/**]
";

/// One ruleset `$name` with one instruction, selector `$sel`.
macro_rules! set {
    ($name:literal, $sel:literal) => {
        Set {
            name: concat!("rules-", $name),
            title: $name,
            required: false,
            lead: None,
            rules: &[(&[$sel], RULE_TEXT)],
        }
    };
}

/// One ruleset for each act, two block types, one area, and one `all` ruleset.
const PROJECT_SETS: &[Set] = &[
    set!("writing", "act:write"),
    set!("deciding", "act:decide"),
    set!("proposing", "act:propose"),
    set!("relaying", "act:relay"),
    set!("reviewing", "act:review"),
    set!("publishing", "act:publish"),
    set!("redacting", "act:redact"),
    set!("claims", "type:claim"),
    set!("sections", "type:section"),
    set!("payments", "area:payments"),
    set!("everything", "all"),
];

/// The person's rulesets: one covers every write, one is `all`.
const META_SETS: &[Set] = &[set!("mine", "act:write"), set!("my-all", "all")];

/// A coverage warning of `handle`.
fn row(handle: &str) -> Value {
    json!({"code": "W_KUNGFU", "message": MESSAGE,
        "fix": format!("Call rdy_instructions {{load: [\"{handle}\"]}} and read it."),
        "ruleset": handle})
}

/// The count row of `n` warnings left for a later reply.
fn more(n: usize) -> Value {
    json!({"code": "W_KUNGFU", "message": format!("More covering rulesets are not loaded: {n}."),
        "fix": MORE_FIX})
}

fn is_coverage(w: &Value) -> bool {
    w["message"] == MESSAGE
        || w["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("More covering rulesets are not loaded: "))
}

/// The coverage rows of `v`, in reply order.
fn coverage_rows(v: &Value) -> Vec<Value> {
    advisories(v).into_iter().filter(is_coverage).collect()
}

/// The rulesets `v` warns of, in reply order.
fn warned(v: &Value) -> Vec<String> {
    coverage_rows(v)
        .iter()
        .filter_map(|w| w["ruleset"].as_str().map(str::to_string))
        .collect()
}

/// `v` without its coverage rows, and with no `warnings` list when nothing else is in it.
fn without_coverage(v: &Value) -> Value {
    let mut out = v.clone();
    if let Some(all) = out.get_mut("warnings").and_then(Value::as_array_mut) {
        all.retain(|w| !is_coverage(w));
        if all.is_empty() {
            out.as_object_mut().unwrap().remove("warnings");
        }
    }
    out
}

fn sorted(mut v: Vec<String>) -> Vec<String> {
    v.sort();
    v
}

/// The `not_loaded` counts of stored rulesets by handle, of the session `actor`/`run` in `rec`.
/// A built-in owner's own miss (`write`, `read`) is no coverage count.
fn tally(rec: &Recorder, actor: &str, run: &str) -> BTreeMap<String, u64> {
    let mut out: BTreeMap<String, u64> = BTreeMap::new();
    for (k, c) in rec.rows() {
        let stored = k.ruleset.starts_with("project:") || k.ruleset.starts_with("person:");
        if stored && k.actor == actor && k.run.as_deref() == Some(run) && c.not_loaded > 0 {
            *out.entry(k.ruleset.clone()).or_default() += c.not_loaded;
        }
    }
    out
}

/// Waits until `rec` has written every count it holds. The deadline is a hang guard.
fn settle(rec: &Recorder) {
    let start = Instant::now();
    while !rec.settled() {
        rec.nudge();
        assert!(start.elapsed() < DEADLINE, "the counts never settled");
        std::thread::yield_now();
    }
}

/// The ruleset keys of the count file of the project at `dir`.
fn file_keys(dir: &Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(dir.join(".rdy/run").join(FILE_NAME)) else {
        return BTreeSet::new();
    };
    let v: Value = serde_json::from_str(&text).expect("a count file");
    v["rows"]
        .as_array()
        .expect("rows")
        .iter()
        .map(|r| r["ruleset"].as_str().unwrap().to_string())
        .collect()
}

/// The ids the seed wrote.
struct Seed {
    notes_section: String,
    notes_claim: String,
    pay_section: String,
    pay_claim: String,
}

/// A project of the `team` pack at `dir` with doc `notes` (outside any area) and doc
/// `payments/fees` (in area `payments`), each with a section and a claim.
fn seed(dir: &Path) -> Seed {
    let cfg = dir.join(".rdy.yaml");
    let text = std::fs::read_to_string(&cfg).unwrap();
    assert!(text.contains("pack: rdy-standard"), "{text}");
    std::fs::write(&cfg, text.replace("pack: rdy-standard", "pack: team")).unwrap();
    std::fs::write(dir.join(".rdy/packs/team.yaml"), TEAM_PACK).unwrap();
    let mut r = Rdy::open(dir).unwrap();
    let w = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$ns", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$nc", "parent": "$ns", "body": "Notes stay short."},
            {"op": "create", "type": "folder", "id": "$pay", "fields": {"name": "payments"}},
            {"op": "create", "type": "doc", "id": "$f", "parent": "$pay", "fields": {"name": "fees", "title": "Fees", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$fs", "parent": "$f", "fields": {"title": "Rates"}},
            {"op": "create", "type": "claim", "id": "$fc", "parent": "$fs", "body": "Fees are flat."}
        ]),
    )
    .unwrap();
    land(&mut r, "seed").unwrap();
    r.close().unwrap();
    Seed {
        notes_section: w.created["$ns"].clone(),
        notes_claim: w.created["$nc"].clone(),
        pay_section: w.created["$fs"].clone(),
        pay_claim: w.created["$fc"].clone(),
    }
}

/// The project and meta project of one isolated world: the project's rulesets, the meta
/// project's, the seed's ids, and a recorder handle on each project.
struct Fx {
    w: World,
    pd: Dir,
    md: Dir,
    pa: Authored,
    ma: Authored,
    seed: Seed,
    served: Recorder,
    meta: Recorder,
}

fn fx() -> Fx {
    let w = World::new();
    let (pd, md) = (w.project(), w.project());
    let seed = seed(pd.path());
    let pa = author(pd.path(), "Rules keep agents consistent", PROJECT_SETS);
    let ma = author(md.path(), "My rules travel with me", META_SETS);
    w.person(md.path());
    let served = Recorder::for_project(&pd.path().join(".rdy")).unwrap();
    let meta = Recorder::for_project(&md.path().join(".rdy")).unwrap();
    Fx {
        w,
        pd,
        md,
        pa,
        ma,
        seed,
        served,
        meta,
    }
}

impl Fx {
    /// The project ruleset `name`'s handle.
    fn p(&self, name: &str) -> String {
        let i = PROJECT_SETS.iter().position(|s| s.title == name).unwrap();
        format!("project:{}", self.pa.docs[i])
    }

    /// The person ruleset `name`'s handle.
    fn q(&self, name: &str) -> String {
        let i = META_SETS.iter().position(|s| s.title == name).unwrap();
        format!("person:{}", self.ma.docs[i])
    }

    fn ps(&self, names: &[&str]) -> Vec<String> {
        sorted(names.iter().map(|n| self.p(n)).collect())
    }

    /// The real person reader of this world, in direct mode.
    fn reader(&self) -> PersonReader {
        let (platform, env) = self.w.path_env();
        PersonReader::direct(env!("CARGO_PKG_VERSION")).with_env(platform, env)
    }

    /// An in-process engine on the project with the marks `marks`, once the store is free.
    async fn engine(&self, marks: &Arc<SessionRegistry>) -> Arc<dyn Engine> {
        engine_at(self.pd.path(), Arc::new(self.reader()), marks).await
    }
}

/// An in-process engine on the project at `dir`, once the store is free. The deadline is a hang
/// guard.
async fn engine_at(
    dir: &Path,
    host: Arc<dyn PersonHost>,
    marks: &Arc<SessionRegistry>,
) -> Arc<dyn Engine> {
    let start = Instant::now();
    loop {
        match Local::open(dir) {
            Ok(l) => {
                return Arc::new(
                    l.with_person_host(Arc::clone(&host))
                        .with_instruction_sessions(Arc::clone(marks)),
                );
            }
            Err(e) if e.code == "E_LOCKED" && start.elapsed() < DEADLINE => {
                // the dropped servers end on this runtime: give them the turn
                tokio::task::yield_now().await;
            }
            Err(e) => panic!("the store never came free: {e:?}"),
        }
    }
}

fn queue(engine: &Arc<dyn Engine>) -> Vec<Item> {
    engine
        .read()
        .pending(&PendingQuery {
            person: PERSON.into(),
            session_ref: None,
            max_tokens: CARD_MAX_TOKENS,
        })
        .expect("pending")
        .items
}

fn item_of(engine: &Arc<dyn Engine>, r#ref: &str) -> Item {
    queue(engine)
        .into_iter()
        .find(|i| i.r#ref == r#ref)
        .unwrap_or_else(|| panic!("no item {ref}"))
}

/// The coverage fact of `item`, which stands right after `Change plan`.
fn coverage(item: &Item) -> String {
    let names: Vec<&str> = item.facts.iter().map(|f| f.name.as_ref()).collect();
    let at = names
        .iter()
        .position(|n| *n == FACT)
        .unwrap_or_else(|| panic!("no {FACT} fact in {names:?}"));
    assert_eq!(
        names.get(at.wrapping_sub(1)),
        Some(&"Change plan"),
        "{names:?}"
    );
    item.facts[at].value.clone()
}

/// The digest of the missing handles `sorted`, as D-DAXES writes it.
fn digest(sorted: &[String]) -> String {
    let mut bytes = b"rdy-instruction-coverage-1\0".to_vec();
    bytes.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    for h in sorted {
        bytes.extend_from_slice(&(h.len() as u64).to_le_bytes());
        bytes.extend_from_slice(h.as_bytes());
    }
    Hash::of(&bytes).to_string()
}

fn not_held(sorted: &[String]) -> String {
    format!(
        "{NOT_HELD}{}. Coverage digest: {}.",
        sorted.join(", "),
        digest(sorted)
    )
}

#[tokio::test]
async fn r6206_each_supported_selector_covers_its_action() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let mine = fx.q("mine");
    let s = &fx.seed;
    // each call is a fresh run: nothing is held and no warning was sent
    let n = std::cell::Cell::new(0u64);
    let next = || {
        n.set(n.get() + 1);
        n.get()
    };
    let call = async |tool: &str, args: Value| -> (bool, Value) {
        let k = next();
        let mut c = Wire::project(&engine, &hub, k).await;
        c.call(tool, args, claim("agent:a", &format!("r{k}"))).await
    };
    let with_mine = |names: &[&str]| {
        let mut all = fx.ps(names);
        all.push(mine.clone());
        sorted(all)
    };

    // create: the prospective block's type, and its area
    let (err, v) = call(
        "rdy_write",
        json!({"ops": [{"op": "create", "type": "claim", "parent": s.notes_section, "body": "A new note."}]}),
    )
    .await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), with_mine(&["claims", "writing"]), "{v}");
    let (err, v) = call(
        "rdy_write",
        json!({"ops": [{"op": "create", "type": "claim", "parent": s.pay_section, "body": "A new fee."}]}),
    )
    .await;
    assert!(!err, "{v}");
    assert_eq!(
        warned(&v),
        with_mine(&["claims", "payments", "writing"]),
        "{v}"
    );
    // update: the block's type and area
    let (err, v) = call(
        "rdy_write",
        json!({"ops": [{"op": "update", "id": s.pay_section, "fields": {"title": "Fee rates"}}]}),
    )
    .await;
    assert!(!err, "{v}");
    assert_eq!(
        warned(&v),
        with_mine(&["payments", "sections", "writing"]),
        "{v}"
    );
    // delete: the old block
    let (err, v) = call(
        "rdy_write",
        json!({"ops": [{"op": "delete", "id": s.pay_claim}]}),
    )
    .await;
    assert!(!err, "{v}");
    assert_eq!(
        warned(&v),
        with_mine(&["claims", "payments", "writing"]),
        "{v}"
    );
    // move: the union of the old place (no area) and the new one (payments)
    let (err, v) = call(
        "rdy_write",
        json!({"ops": [{"op": "move", "id": s.notes_claim, "parent": s.pay_section}]}),
    )
    .await;
    assert!(!err, "{v}");
    assert_eq!(
        warned(&v),
        with_mine(&["claims", "payments", "writing"]),
        "{v}"
    );
    // decide: write and decide acts; a decision outside any area
    let (err, v) = call(
        "rdy_decide",
        json!({"statement": "Notes stay plain", "parent": s.notes_section}),
    )
    .await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), with_mine(&["deciding", "writing"]), "{v}");

    // propose: the candidate's ops with write and propose acts; the write already warned of
    // the rest in the same session, so only the propose ruleset is due
    let k = next();
    let mut c = Wire::project(&engine, &hub, k).await;
    let me = claim("agent:a", &format!("r{k}"));
    let (err, v) = c
        .call(
            "rdy_write",
            json!({"ops": [{"op": "create", "type": "claim", "parent": s.pay_section, "body": "Fees are paid monthly."}]}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    let (err, v) = c
        .call(
            "rdy_propose",
            json!({"title": "Monthly fees", "summary": "Adds the payment rhythm."}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), fx.ps(&["proposing"]), "{v}");

    // acts with no addressed block: the call's acts alone, refused or not
    for (tool, args, name) in [
        ("rdy_review", json!({"request": "rv-NONE"}), "reviewing"),
        ("rdy_review_next", json!({}), "reviewing"),
        (
            "rdy_publish",
            json!({"publication": "nowhere"}),
            "publishing",
        ),
        ("rdy_redact", json!({"block": "c-NONE0"}), "redacting"),
        (
            "rdy_answer",
            json!({"ref": "q-NONE0", "option": "o1", "evidence": "Yes, go ahead."}),
            "relaying",
        ),
    ] {
        let (_, v) = call(tool, args).await;
        assert_eq!(warned(&v), fx.ps(&[name]), "{tool}: {v}");
    }
    // the same answer with no quote relays nothing
    let (_, v) = call("rdy_answer", json!({"ref": "q-NONE0", "option": "o1"})).await;
    assert!(warned(&v).is_empty(), "{v}");
    // a read has no act: the block it resolves gives its type and area
    let (err, v) = call("rdy_read", json!({"id": s.pay_section})).await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), fx.ps(&["payments", "sections"]), "{v}");
    let (err, v) = call("rdy_read", json!({"id": s.notes_claim})).await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), fx.ps(&["claims"]), "{v}");
    // other calls that address a block and write no change: the blocks they resolve
    for tool in ["rdy_context", "rdy_impact"] {
        let (err, v) = call(tool, json!({"id": s.pay_claim})).await;
        assert!(!err, "{tool}: {v}");
        assert_eq!(warned(&v), fx.ps(&["claims", "payments"]), "{tool}: {v}");
    }
    // a call that addresses no block has no type or area
    let (err, v) = call("rdy_overview", json!({})).await;
    assert!(!err, "{v}");
    assert!(warned(&v).is_empty(), "{v}");
    // no reply named an `all` ruleset: it covers nothing (O12)
    let all = [fx.p("everything"), fx.q("my-all")];
    assert!(
        !fx.served.rows().keys().any(|k| all.contains(&k.ruleset)),
        "an all ruleset was counted"
    );
}

/// The content hash a pin of `id` records in canon of the project at `dir`.
fn canon_pin(dir: &Path, id: &str) -> String {
    let r = Rdy::open(dir).unwrap();
    let st = r.read();
    let pin = st
        .block(&Scope::Canon, &BlockId::parse(id).unwrap())
        .unwrap()
        .content_hash_with(st.reader().tracking())
        .to_string();
    drop(st);
    r.close().unwrap();
    pin
}

#[tokio::test]
async fn r6206_content_pinned_read_covers_its_stored_version() {
    let fx = fx();
    let s = &fx.seed;
    // the pinned version of the claim, then the claim is gone from every scope
    let pin = canon_pin(fx.pd.path(), &s.notes_claim);
    let section = canon_pin(fx.pd.path(), &s.pay_section);
    let mut r = Rdy::open(fx.pd.path()).unwrap();
    write(
        &mut r,
        "gone",
        json!([{"op": "delete", "id": s.notes_claim}]),
    )
    .unwrap();
    land(&mut r, "gone").unwrap();
    r.close().unwrap();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let mut c = Wire::project(&engine, &hub, 1).await;
    let me = claim("agent:a", "pinned");
    // the stored version a pin reads gives its own type, though no scope holds it now
    let (err, v) = c
        .call(
            "rdy_read",
            json!({"id": format!("{}@{}", s.notes_claim, &pin[..16])}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), fx.ps(&["claims"]), "{v}");
    // a pinned read carries no tree (D-FP6Y1): the section's type, and no area of its doc
    let (err, v) = c
        .call(
            "rdy_read",
            json!({"id": format!("{}@{section}", s.pay_section)}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(warned(&v), fx.ps(&["sections"]), "{v}");
    // each covering call counts once
    settle(&fx.served);
    assert_eq!(
        tally(&fx.served, "agent:a", "pinned"),
        fx.ps(&["claims", "sections"])
            .into_iter()
            .map(|h| (h, 1))
            .collect()
    );
}

/// The daemon's engine, its writes and serialized reads on the daemon's writer thread, with this
/// world's person reader in place of the process environment's.
struct Daemoned {
    _shared: Arc<rdy_daemon::shared::Shared>,
    inner: Arc<dyn Engine>,
    host: Arc<dyn PersonHost>,
}

impl Engine for Daemoned {
    fn read(&self) -> Arc<ReadState> {
        self.inner.read()
    }
    fn write(&self, f: rdy_engine::engine::WriteFn) -> Result<Value, RdyError> {
        self.inner.write(f)
    }
    fn read_serialized(&self, f: rdy_engine::engine::ReadFn) -> Result<Value, RdyError> {
        self.inner.read_serialized(f)
    }
    fn republish(&self) -> Result<(), RdyError> {
        self.inner.republish()
    }
    fn open_report(&self) -> rdy_engine::OpenReport {
        self.inner.open_report()
    }
    fn root(&self) -> std::path::PathBuf {
        self.inner.root()
    }
    fn briefs(&self) -> Arc<rdy_engine::BriefRegistry> {
        self.inner.briefs()
    }
    fn leases(&self) -> Arc<rdy_engine::semantic::lease::LeaseRegistry> {
        self.inner.leases()
    }
    fn person_host(&self) -> Option<Arc<dyn PersonHost>> {
        Some(Arc::clone(&self.host))
    }
    fn instruction_sessions(&self) -> Option<Arc<SessionRegistry>> {
        self.inner.instruction_sessions()
    }
}

#[tokio::test]
async fn r6206_daemon_writer_calls_cover_their_resolved_blocks() {
    let fx = fx();
    let s = &fx.seed;
    let post = json!({"op": "post", "blocks": [s.pay_section], "angle": "Rework the rates"});
    let want = {
        let mut all = fx.ps(&["payments", "sections", "writing"]);
        all.push(fx.q("mine"));
        sorted(all)
    };
    // in process, the action resolves the block on the calling thread
    let local = {
        let marks = Arc::new(SessionRegistry::new());
        let engine = fx.engine(&marks).await;
        let hub = NotifyHub::new();
        let mut c = Wire::project(&engine, &hub, 1).await;
        let (err, v) = c
            .call("rdy_intent", post.clone(), claim("agent:a", "local"))
            .await;
        assert!(!err, "{v}");
        warned(&v)
    };
    assert_eq!(local, want);
    // a daemon resolves it on its writer thread; the reply names only the intent
    let start = Instant::now();
    let shared = loop {
        match Rdy::open(fx.pd.path()) {
            Ok(r) => break rdy_daemon::shared::Shared::new(r),
            Err(e) if e.code == "E_LOCKED" && start.elapsed() < DEADLINE => {
                tokio::task::yield_now().await
            }
            Err(e) => panic!("the store never came free: {e:?}"),
        }
    };
    let engine: Arc<dyn Engine> = Arc::new(Daemoned {
        inner: shared.engine(),
        _shared: Arc::clone(&shared),
        host: Arc::new(fx.reader()),
    });
    let hub = NotifyHub::new();
    let mut c = Wire::project(&engine, &hub, 2).await;
    let (err, v) = c
        .call("rdy_intent", post.clone(), claim("agent:a", "daemon"))
        .await;
    assert!(!err, "{v}");
    assert_eq!(
        v.as_object().unwrap().keys().collect::<Vec<_>>(),
        ["intent", "warnings"],
        "{v}"
    );
    assert_eq!(warned(&v), want, "{v}");
    settle(&fx.served);
    assert_eq!(
        tally(&fx.served, "agent:a", "daemon"),
        fx.ps(&["payments", "sections", "writing"])
            .into_iter()
            .map(|h| (h, 1))
            .collect()
    );
}

#[tokio::test]
async fn r6206_covering_rulesets_warn_once_without_refusing() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let s = &fx.seed;
    let op = |body: &str| json!({"ops": [{"op": "create", "type": "claim", "parent": s.notes_section, "body": body}]});
    let covering = sorted(vec![fx.p("claims"), fx.p("writing"), fx.q("mine")]);

    // one session loads the covering rulesets first; another does not
    let mut held = Wire::project(&engine, &hub, 1).await;
    let loaded = claim("agent:a", "loaded");
    let (err, v) = held
        .call(
            "rdy_instructions",
            json!({"load": covering}),
            loaded.clone(),
        )
        .await;
    assert!(!err, "{v}");
    let (err, with_rules) = held.call("rdy_write", op("One."), loaded.clone()).await;
    assert!(!err, "{with_rules}");
    assert!(coverage_rows(&with_rules).is_empty(), "{with_rules}");

    let mut bare = Wire::project(&engine, &hub, 2).await;
    let me = claim("agent:a", "bare");
    let (err, first) = bare.call("rdy_write", op("One."), me.clone()).await;
    // the action is the same: not refused, the same keys and every other warning in place
    assert!(!err, "{first}");
    let keys = |v: &Value| v.as_object().unwrap().keys().cloned().collect::<Vec<_>>();
    assert_eq!(keys(&without_coverage(&first)), keys(&with_rules));
    assert_eq!(
        coverage_rows(&first),
        covering.iter().map(|h| row(h)).collect::<Vec<_>>()
    );
    // advisory rows come last
    let all = first["warnings"].as_array().unwrap();
    let from = all.iter().position(is_coverage).unwrap();
    assert!(all[from..].iter().all(is_coverage), "{first}");

    // the second covering call warns of nothing, and counts each miss again
    let (err, second) = bare.call("rdy_write", op("Two."), me.clone()).await;
    assert!(!err, "{second}");
    assert!(coverage_rows(&second).is_empty(), "{second}");
    let project = sorted(vec![fx.p("claims"), fx.p("writing")]);
    assert_eq!(
        tally(&fx.served, "agent:a", "bare"),
        project.iter().map(|h| (h.clone(), 2)).collect()
    );
    assert!(tally(&fx.served, "agent:a", "loaded").is_empty());

    // a refused call is refused the same way, with or without the rulesets, and warns once
    let bad = json!({"ops": [{"op": "update", "id": "c-NONE0", "body": "Nothing."}]});
    let (err_held, refused_held) = held.call("rdy_write", bad.clone(), loaded).await;
    let mut fresh = Wire::project(&engine, &hub, 3).await;
    let other = claim("agent:a", "other");
    let (err_bare, refused_bare) = fresh.call("rdy_write", bad.clone(), other.clone()).await;
    assert!(err_held && err_bare, "{refused_held} {refused_bare}");
    assert_eq!(refused_held["code"], refused_bare["code"]);
    assert_eq!(refused_held["message"], refused_bare["message"]);
    assert_eq!(
        warned(&refused_bare),
        sorted(vec![fx.p("writing"), fx.q("mine")]),
        "{refused_bare}"
    );
    let (_, again) = fresh.call("rdy_write", bad, other).await;
    assert!(warned(&again).is_empty(), "{again}");
}

#[tokio::test]
async fn r6206_person_coverage_counts_at_meta() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let mine = fx.q("mine");
    let mut c = Wire::project(&engine, &hub, 1).await;
    let me = claim("agent:a", "r1");
    let (err, v) = c
        .call(
            "rdy_write",
            json!({"ops": [{"op": "create", "type": "claim", "parent": fx.seed.notes_section, "body": "A note."}]}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert!(warned(&v).contains(&mine), "{v}");
    // the person ruleset is counted in the meta project only; the project's own in the project
    assert_eq!(
        tally(&fx.meta, "agent:a", "r1"),
        BTreeMap::from([(mine.clone(), 1)])
    );
    let here = tally(&fx.served, "agent:a", "r1");
    assert!(here.keys().all(|k| !k.starts_with("person:")), "{here:?}");
    assert_eq!(here.get(&fx.p("writing")), Some(&1), "{here:?}");
    // on disk too, with no rule text and no value
    settle(&fx.served);
    settle(&fx.meta);
    let keys = file_keys(fx.pd.path());
    assert!(keys.contains(&fx.p("writing")), "{keys:?}");
    assert!(keys.iter().all(|k| !k.starts_with("person:")), "{keys:?}");
    assert_eq!(file_keys(fx.md.path()), BTreeSet::from([mine.clone()]));
    let meta_file = std::fs::read_to_string(fx.md.path().join(".rdy/run").join(FILE_NAME)).unwrap();
    assert!(!meta_file.contains(RULE_TEXT) && !meta_file.contains("kf-"));
    // once the person ruleset is loaded it is held: no warning and no count
    let (err, v) = c
        .call("rdy_instructions", json!({"load": [mine]}), me.clone())
        .await;
    assert!(!err, "{v}");
    let (err, v) = c
        .call(
            "rdy_write",
            json!({"ops": [{"op": "create", "type": "claim", "parent": fx.seed.notes_section, "body": "Another."}]}),
            me,
        )
        .await;
    assert!(!err, "{v}");
    assert!(!warned(&v).contains(&fx.q("mine")), "{v}");
    assert_eq!(
        tally(&fx.meta, "agent:a", "r1"),
        BTreeMap::from([(fx.q("mine"), 1)])
    );
}

/// A project with `count` stored rulesets that each cover every write, its seed's section, and
/// the rulesets' handles, sorted.
fn many(w: &World, count: usize) -> (Dir, String, String, Vec<String>) {
    let pd = w.project();
    let mut r = Rdy::open(pd.path()).unwrap();
    let seed = write(
        &mut r,
        "seed",
        json!([
            {"op": "create", "type": "doc", "id": "$n", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$n", "fields": {"title": "Ideas"}},
            {"op": "create", "type": "claim", "id": "$x", "parent": "$s", "body": "X holds."},
            {"op": "create", "type": "claim", "id": "$y", "parent": "$s", "body": "Y builds on {{$x}}."},
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "decisions", "title": "Decisions", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$r", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    )
    .unwrap();
    land(&mut r, "seed").unwrap();
    let reason = r
        .decide(
            &rdy_qa::fixtures::writer(),
            "why",
            rdy_engine::DecisionInput {
                parent: seed.created["$r"].clone(),
                statement: "Every write follows the rules".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .created["$decision"]
        .clone();
    land(&mut r, "why").unwrap();
    let mut ops = vec![];
    for i in 0..count {
        ops.push(json!({"op": "create", "type": "doc", "id": format!("$r{i}"),
            "fields": {"name": format!("rules-{i}"), "title": format!("Rules {i}"), "doc_type": "page"}}));
        ops.push(
            json!({"op": "create", "type": "instruction", "parent": format!("$r{i}"),
            "fields": {"applies_to": ["act:write"]}, "body": RULE_TEXT,
            "links": {"decided_by": [{"target": reason}]}}),
        );
    }
    let rules = write(&mut r, "rules", Value::Array(ops)).unwrap();
    land(&mut r, "rules").unwrap();
    r.close().unwrap();
    let handles = sorted(
        (0..count)
            .map(|i| format!("project:{}", rules.created[&format!("$r{i}")]))
            .collect(),
    );
    (
        pd,
        seed.created["$x"].clone(),
        seed.created["$y"].clone(),
        handles,
    )
}

/// A person layer that is missing: a meta project that does not exist.
struct NoPerson(std::path::PathBuf);

impl PersonHost for NoPerson {
    fn locate(
        &self,
    ) -> Result<rdy_engine::instructions_config::PersonSource, rdy_engine::RdyError> {
        Ok(rdy_engine::instructions_config::PersonSource {
            path: rdy_engine::instructions_config::PersonPath::Default(self.0.clone()),
            origin: None,
            warnings: vec![],
            config_file: None,
        })
    }

    fn fetch(
        &self,
        _meta: &Path,
        _load: &rdy_engine::instructions::LoadRequest,
        _caller: &rdy_engine::instructions::Caller,
    ) -> Result<rdy_engine::instructions::Contribution, rdy_engine::RdyError> {
        panic!("no person layer is read")
    }
}

/// The person approves `r#ref` bound to `card_hash` on `engine`.
fn approve(
    engine: &Arc<dyn Engine>,
    r#ref: &str,
    card_hash: &str,
) -> Result<Value, rdy_engine::RdyError> {
    let (r#ref, card_hash) = (r#ref.to_string(), card_hash.to_string());
    engine.write(Box::new(move |r| {
        let info = r.answer(
            &Session::human(PERSON.into(), Role::Approver).unwrap(),
            PERSON,
            AnswerRequest {
                r#ref,
                option: "approve".into(),
                card_hash: Some(card_hash),
                note: None,
                relay: RelayInput::default(),
                brief: None,
            },
        )?;
        Ok(json!(info.landing.is_some()))
    }))
}

#[tokio::test]
async fn r6206_coverage_is_bounded_and_no_text_leaks() {
    let w = World::new();
    // nine covering rulesets: eight warnings, then the count row
    let (pd, x, _, nine) = many(&w, 9);
    let marks = Arc::new(SessionRegistry::new());
    let host: Arc<dyn PersonHost> = Arc::new(NoPerson(w.default_meta()));
    let engine = engine_at(pd.path(), Arc::clone(&host), &marks).await;
    let hub = NotifyHub::new();
    let mut c = Wire::project(&engine, &hub, 1).await;
    let me = claim("agent:a", "r1");
    let upd = |body: &str| json!({"ops": [{"op": "update", "id": x, "body": body}]});
    let (err, v) = c.call("rdy_write", upd("X holds once."), me.clone()).await;
    assert!(!err, "{v}");
    let mut want: Vec<Value> = nine[..8].iter().map(|h| row(h)).collect();
    want.push(more(1));
    assert_eq!(coverage_rows(&v), want, "{v}");
    let bytes: usize = want.iter().map(|r| r.to_string().len() + 1).sum();
    assert!(bytes <= 4096, "{bytes}");
    // the one left out stays due: the next call warns of it alone
    let (err, v) = c.call("rdy_write", upd("X holds twice."), me.clone()).await;
    assert!(!err, "{v}");
    assert_eq!(coverage_rows(&v), vec![row(&nine[8])], "{v}");
    let (_, v) = c
        .call("rdy_write", upd("X holds thrice."), me.clone())
        .await;
    assert!(coverage_rows(&v).is_empty(), "{v}");
    assert!(!v.to_string().contains(RULE_TEXT), "{v}");
    drop(c);
    drop(engine);

    // a thousand missing rulesets: the stored fact keeps whole handles and the whole digest
    let (pd, x, y, thousand) = many(&w, 1000);
    let marks = Arc::new(SessionRegistry::new());
    let engine = engine_at(pd.path(), Arc::clone(&host), &marks).await;
    let mut c = Wire::project(&engine, &hub, 2).await;
    let (err, v) = c
        .call(
            "rdy_write",
            json!({"ops": [{"op": "update", "id": x, "body": "X holds, as written."}]}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    let rows = coverage_rows(&v);
    assert_eq!(rows.len(), 9, "{v}");
    assert_eq!(rows[8], more(992));
    let (err, p) = c
        .call(
            "rdy_propose",
            json!({"title": "X as written", "summary": "Rewords X."}),
            me.clone(),
        )
        .await;
    assert!(!err, "{p}");
    let pref = p["ref"].as_str().unwrap().to_string();
    let shown = item_of(&engine, &pref);
    let value = coverage(&shown);
    let line = format!("{FACT}: {value}");
    assert!(line.len() <= 4096, "{}", line.len());
    let tail = format!(" Coverage digest: {}.", digest(&thousand));
    assert!(value.ends_with(&tail), "{value}");
    let list = value
        .strip_prefix(NOT_HELD)
        .and_then(|v| v.strip_suffix(&tail))
        .and_then(|v| v.strip_suffix('.'))
        .expect("the missing-handle text");
    let (names, left) = list.split_once("; ").expect("handles are left out");
    let kept: Vec<&str> = names.split(", ").collect();
    assert_eq!(
        kept,
        thousand[..kept.len()]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );
    assert_eq!(left, format!("{} more", 1000 - kept.len()));
    // the longest prefix: one more whole handle would not fit
    let longer = format!(
        "{FACT}: {NOT_HELD}{}; {} more.{tail}",
        thousand[..=kept.len()].join(", "),
        1000 - kept.len() - 1
    );
    assert!(longer.len() > 4096, "{}", longer.len());
    assert!(!shown.card.contains(RULE_TEXT));

    // a landing in the version's reach moves the card; the fresh card's fact is the same bytes
    let (yy, xx) = (y.clone(), x.clone());
    engine
        .write(Box::new(move |r| {
            write(
                r,
                "l",
                json!([{"op": "update", "id": yy, "body": format!("Y builds on {{{{{xx}}}}} twice.")}]),
            )?;
            land(r, "l")?;
            Ok(Value::Null)
        }))
        .unwrap();
    let e = approve(&engine, &pref, &shown.card_hash).unwrap_err();
    assert_eq!(e.code, "E_PROPOSAL_MOVED", "{e:#?}");
    let fresh = item_of(&engine, &pref);
    assert_ne!(fresh.card_hash, shown.card_hash);
    assert_eq!(coverage(&fresh).as_bytes(), value.as_bytes());
    assert_eq!(
        approve(&engine, &pref, &fresh.card_hash).unwrap(),
        json!(true)
    );
}

/// One JSON-RPC connection of a client with the form capability.
struct Elicit {
    r: BufReader<ReadHalf<DuplexStream>>,
    w: WriteHalf<DuplexStream>,
    next: u64,
}

impl Elicit {
    async fn new(engine: &Arc<dyn Engine>, hub: &Arc<NotifyHub>, sid: u64) -> Elicit {
        let (client, end) = tokio::io::duplex(1 << 20);
        let (r, w) = tokio::io::split(end);
        let server = RdyServer::new(Arc::clone(engine), Some(sid), Arc::clone(hub));
        tokio::spawn(async move {
            let _ = serve(server, r, w).await;
        });
        let (r, w) = tokio::io::split(client);
        let mut c = Elicit {
            r: BufReader::new(r),
            w,
            next: 1,
        };
        c.send(
            json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {"elicitation": {"form": {}}},
            "clientInfo": {"name": "r6206", "version": "0"}}}),
        )
        .await;
        let init = c.recv().await;
        assert!(init.get("result").is_some(), "{init}");
        c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
            .await;
        c
    }

    async fn send(&mut self, v: Value) {
        self.w.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        self.w.flush().await.unwrap();
    }

    async fn recv(&mut self) -> Value {
        let mut line = String::new();
        let n = self.r.read_line(&mut line).await.unwrap();
        assert!(n > 0, "the session closed");
        serde_json::from_str(&line).unwrap()
    }

    /// `rdy_answer` with `elicit: true` on `item`: the form request the client is sent, which
    /// the person then cancels.
    async fn form(&mut self, item: &Item, meta: &Value) -> Value {
        let id = self.next;
        self.next += 1;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {"name": "rdy_answer",
                "arguments": {"ref": item.r#ref, "card_hash": item.card_hash, "elicit": true},
                "_meta": meta}}))
            .await;
        let req = self.recv().await;
        assert_eq!(req["method"], "elicitation/create", "{req}");
        self.send(json!({"jsonrpc": "2.0", "id": req["id"], "result": {"action": "cancel"}}))
            .await;
        let done = self.recv().await;
        assert_eq!(done["id"], id, "{done}");
        req
    }
}

/// The coverage fact of the item `r#ref` in a JSON queue `v` (`items`, each with its facts).
fn json_fact(v: &Value, r#ref: &str) -> (String, String) {
    let item = v["items"]
        .as_array()
        .unwrap_or_else(|| panic!("no items in {v}"))
        .iter()
        .find(|i| i["ref"] == r#ref)
        .unwrap_or_else(|| panic!("no item {ref} in {v}"));
    let fact = item["facts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == FACT)
        .unwrap_or_else(|| panic!("no {FACT} in {item}"));
    (
        fact["value"].as_str().unwrap().to_string(),
        item["card_hash"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn r6206_card_surfaces_share_the_same_fact() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let me = claim("agent:a", "r1");
    let mut c = Wire::project(&engine, &hub, 1).await;
    let (err, v) = c
        .call(
            "rdy_write",
            json!({"ops": [{"op": "update", "id": fx.seed.pay_claim, "body": "Fees are flat, monthly."}]}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    let (err, p) = c
        .call(
            "rdy_propose",
            json!({"title": "Monthly fees", "summary": "Adds the payment rhythm."}),
            me.clone(),
        )
        .await;
    assert!(!err, "{p}");
    let pref = p["ref"].as_str().unwrap().to_string();
    let item = item_of(&engine, &pref);
    let value = coverage(&item);
    let want = not_held(&sorted(vec![
        fx.p("claims"),
        fx.p("payments"),
        fx.p("proposing"),
        fx.p("writing"),
        fx.q("mine"),
    ]));
    assert_eq!(value, want);
    assert!(item.card.contains(&value), "{}", item.card);
    // MCP: the rdy_propose reply carries the fact its assessment stored
    assert_eq!(
        p["instruction_coverage"],
        json!({"name": FACT, "value": value}),
        "{p}"
    );

    // MCP: the queue of rdy_pending
    let (err, q) = c.call("rdy_pending", json!({}), me.clone()).await;
    assert!(!err, "{q}");
    assert_eq!(
        json_fact(&q, &pref),
        (value.clone(), item.card_hash.clone())
    );
    // elicitation: the form the client shows carries the same card
    let mut e = Elicit::new(&engine, &hub, 2).await;
    let req = e.form(&item, &me).await;
    let text = req.to_string();
    assert!(text.contains(&value), "{req}");
    // the local UI: the item page lists the fact and shows the same card hash
    let page = String::from_utf8(
        item_page(&engine.read(), &item, None, None, None, None)
            .unwrap()
            .html,
    )
    .unwrap();
    assert!(
        page.contains(&format!(
            "<dt>{FACT}</dt><dd>{}</dd>",
            rdy_render::escape(&value)
        )),
        "{page}"
    );
    assert!(page.contains(&item.card_hash));
    drop(c);
    drop(e);
    drop(engine);

    // the CLI, once the in-process engine let the store go; first a change for a CLI propose
    let start = Instant::now();
    let mut r = loop {
        match Rdy::open(fx.pd.path()) {
            Ok(r) => break r,
            Err(e) if e.code == "E_LOCKED" && start.elapsed() < DEADLINE => {
                tokio::task::yield_now().await;
            }
            Err(e) => panic!("the store never came free: {e:?}"),
        }
    };
    write(
        &mut r,
        "cli",
        json!([{"op": "update", "id": fx.seed.notes_claim, "body": "Notes stay short and plain."}]),
    )
    .unwrap();
    r.close().unwrap();
    let q = loop {
        let (ok, q) = fx.w.json(fx.pd.path(), &["pending"]);
        if ok {
            break q;
        }
        assert!(start.elapsed() < DEADLINE, "{q}");
        tokio::task::yield_now().await;
    };
    assert_eq!(json_fact(&q, &pref), (value, item.card_hash));

    // the CLI's propose: its reply carries the fact the CLI's queue shows for that version
    let (ok, p) = fx.w.json(
        fx.pd.path(),
        &[
            "propose",
            "--title",
            "Plain notes",
            "--view",
            "cli",
            "--summary",
            "Plain notes.",
        ],
    );
    assert!(ok, "{p}");
    let cli_ref = p["ref"].as_str().unwrap().to_string();
    let (ok, q) = fx.w.json(fx.pd.path(), &["pending"]);
    assert!(ok, "{q}");
    let (cli_value, _) = json_fact(&q, &cli_ref);
    assert!(cli_value.starts_with(NOT_HELD), "{cli_value}");
    assert_eq!(
        p["instruction_coverage"],
        json!({"name": FACT, "value": cli_value}),
        "{p}"
    );
}
