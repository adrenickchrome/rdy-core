//! r6205 (D-FPHWP, D-YQPB6, D-A8N0E; O4, O10): every complete ruleset an instructions reply
//! delivers carries the caller's session value, derived from the serving project's secret; a
//! reload is classed current, old, unmatched, lost or first by the delivery marks of that actor
//! and run; person misses are counted in the meta project only. Each test compares the whole
//! delivered text, the engine's delivery marks, where each count went and the action's result.
use crate::mcp_kungfu::{OWNERS, STALE, Wire, advisories, claim};
use rdy_daemon::instructions::PersonReader;
use rdy_engine::engine::{Engine, Local};
use rdy_engine::instructions::{
    self, BOUNDS, Bounds, Caller, Contribution, LoadRequest, PersonHost,
};
use rdy_engine::instructions_config::PersonSource;
use rdy_engine::kungfu;
use rdy_engine::kungfu_counts::{FILE_NAME, Observation, Recorder};
use rdy_engine::kungfu_session::{
    MAX_HANDLE_BYTES, MAX_SESSION_HANDLES, MAX_SESSIONS, RulesetText, SECRET_NAME, SessionRegistry,
    SessionValues,
};
use rdy_engine::{Rdy, RdyError};
use rdy_mcp::claims::{MAX_SETTINGS, Registry};
use rdy_mcp::notify::NotifyHub;
use rdy_model::Role;
use rdy_qa::daemon::{Hosted, Served, human_command, short_tempdir};
use rdy_qa::fixtures::{land, write};
use rdy_qa::instructions::{Authored, Dir, Set, World, author};
use rdy_qa::mcp::{DEADLINE, McpClient};
use rdy_qa::mcp_http::{Endpoint, LEGACY, call, legacy, pairs};
use rdy_store::pio;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PROJECT_SETS: &[Set] = &[
    Set {
        name: "baseline",
        title: "Baseline",
        required: true,
        lead: Some("Read these before any task."),
        rules: &[
            (
                &["act:write"],
                "Write small changes.\n\nKeep one idea per change.",
            ),
            (&["area:nowhere"], "Cite a decision in every claim."),
        ],
    },
    Set {
        name: "testing",
        title: "Testing",
        required: false,
        lead: Some("Load this for test work."),
        rules: &[(&["type:claim"], "Run the tests first.")],
    },
];

const META_SETS: &[Set] = &[
    Set {
        name: "personal",
        title: "Personal",
        required: true,
        lead: Some("My rules in every project."),
        rules: &[(&["all"], "Answer in British English.")],
    },
    Set {
        name: "reviews",
        title: "Reviews",
        required: false,
        lead: None,
        rules: &[(
            &["act:review"],
            "Read the whole diff.\n\nThe last paragraph counts.",
        )],
    },
];

/// The words of a reload's warnings, written out here so that the test owns them.
const RELOAD_WRONG: &str = "This ruleset's kungfu value is not current.";
const RELOAD_LOST: &str = "This ruleset's kungfu value is missing after an earlier load.";
const RELOAD_FIX: &str = "Read the ruleset below and keep its kungfu value.";
/// The ordinary owned-tool warning of a value that is not current, as the base wrote it.
const TOOL_WRONG: &str =
    "This call's kungfu value is not current: your instructions may be out of date.";

/// The three built-in rulesets that own no tool.
const NON_OWNERS: [&str; 3] = ["as-built", "diagrams", "troubleshoot"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Miss {
    Lost,
    Wrong,
}

fn reload(miss: Miss, handle: &str) -> Value {
    let message = match miss {
        Miss::Lost => RELOAD_LOST,
        Miss::Wrong => RELOAD_WRONG,
    };
    json!({"code": "W_KUNGFU", "message": message, "fix": RELOAD_FIX, "ruleset": handle})
}

/// The `W_KUNGFU` entries of `v`, sorted by ruleset.
fn warned(v: &Value) -> Vec<Value> {
    let mut all = advisories(v);
    all.sort_by_key(|w| w["ruleset"].as_str().unwrap_or("").to_string());
    all
}

/// The reload warnings `misses` stand for, sorted by ruleset.
fn expect(misses: &[(Miss, &str)]) -> Vec<Value> {
    let mut all: Vec<Value> = misses.iter().map(|(m, h)| reload(*m, h)).collect();
    all.sort_by_key(|w| w["ruleset"].as_str().unwrap_or("").to_string());
    all
}

fn caller(actor: &str, run: Option<&str>) -> Caller {
    Caller {
        actor: actor.into(),
        run: run.map(Into::into),
    }
}

/// The stored ruleset's line, as D-FPHWP words it.
fn stored_line(value: &str) -> String {
    format!("Kungfu: {value}. Pass this value when you load this ruleset again.\n")
}

/// A built-in owner's line, as the base wrote it for a value.
fn owner_line(value: &str, tools: &[&str]) -> String {
    format!(
        "On every call to a tool in this ruleset, pass kungfu: \"{value}\". Tools: {}.\n",
        tools.join(", ")
    )
}

/// `rows` with `line` at the end of the final row: one LF first when the row has none.
fn ending(rows: &[(String, String)], line: &str) -> Vec<(String, String)> {
    let mut rows = rows.to_vec();
    let last = rows.last_mut().expect("a ruleset has rows");
    if !last.1.ends_with('\n') {
        last.1.push('\n');
    }
    last.1.push_str(line);
    rows
}

/// A stored ruleset's rows as delivered with `value`.
fn with_line(src: &RulesetText, value: &str) -> Vec<(String, String)> {
    ending(&src.rows, &stored_line(value))
}

/// Built-in ruleset `name`'s rows as delivered with `value`: an owner's final row ends with its
/// line; a non-owner's rows are its source.
fn builtin_rows(name: &str, value: &str) -> Vec<(String, String)> {
    let src = RulesetText::builtin(name).expect("a built-in ruleset");
    match kungfu::owner(name) {
        Some(o) => ending(&src.rows, &owner_line(value, &o.tools)),
        None => src.rows,
    }
}

/// The base's one static value of a built-in ruleset: the digest of its source texts.
fn static_value(src: &RulesetText) -> String {
    let mut h = Sha256::new();
    for (_, text) in &src.rows {
        h.update(text.as_bytes());
    }
    let sum = h.finalize();
    let hex: String = sum[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("kf-{hex}")
}

/// The `(id, text)` rows of ruleset `handle` in reply `v`, in reply order.
fn rows_of(v: &Value, handle: &str) -> Vec<(String, String)> {
    v["instructions"]
        .as_array()
        .unwrap_or_else(|| panic!("no instructions in {v}"))
        .iter()
        .filter(|r| r["ruleset"] == handle)
        .map(|r| {
            (
                r["id"].as_str().unwrap().to_string(),
                r["text"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// The distinct rulesets of `v`'s rows, in reply order.
fn delivered(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for r in v["instructions"].as_array().unwrap() {
        let s = r["ruleset"].as_str().unwrap().to_string();
        if !out.contains(&s) {
            out.push(s);
        }
    }
    out
}

/// Whether `handle` has a value: a built-in owner or a stored ruleset.
fn has_value(handle: &str) -> bool {
    match handle.strip_prefix("rdy:") {
        Some(name) => kungfu::owner(name).is_some(),
        None => true,
    }
}

/// The value the final row of `handle` states in `v`.
fn value_in(v: &Value, handle: &str) -> Option<String> {
    let rows = rows_of(v, handle);
    let text = &rows.last()?.1;
    let at = text.rfind("kf-")?;
    let s = text.get(at..at + kungfu::VALUE_BYTES)?;
    kungfu::is_value(s).then(|| s.to_string())
}

/// Every value `v` states, one per valued ruleset, in reply order.
fn values_in(v: &Value) -> Vec<String> {
    delivered(v)
        .iter()
        .filter(|h| has_value(h))
        .map(|h| value_in(v, h).unwrap_or_else(|| panic!("{h} has no value in {v}")))
        .collect()
}

/// `v`'s rows, menu and hint, every value masked: what a reply says apart from its values.
fn masked(v: &Value) -> Value {
    let re = regex::Regex::new(r"kf-[0-9a-f]{8}").unwrap();
    let pick = json!({"instructions": v["instructions"], "menu": v["menu"], "hint": v["hint"]});
    serde_json::from_str(&re.replace_all(&pick.to_string(), "kf-VALUE")).unwrap()
}

/// `(not_loaded, lost, wrong)` by ruleset of the session `actor`/`run` in `rec`.
fn tally(rec: &Recorder, actor: &str, run: Option<&str>) -> BTreeMap<String, (u64, u64, u64)> {
    let mut out: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for (k, c) in rec.rows() {
        if k.actor == actor && k.run.as_deref() == run {
            let t = out.entry(k.ruleset.clone()).or_default();
            t.0 += c.not_loaded;
            t.1 += c.lost;
            t.2 += c.wrong;
        }
    }
    out
}

/// Every ruleset key `rec` counts, over every session.
fn counted(rec: &Recorder) -> BTreeSet<String> {
    rec.rows().keys().map(|k| k.ruleset.clone()).collect()
}

fn tallied(pairs: &[(&str, (u64, u64, u64))]) -> BTreeMap<String, (u64, u64, u64)> {
    pairs.iter().map(|(k, t)| (k.to_string(), *t)).collect()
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

/// The stored ruleset `i` of `sets`, as `a` landed it under layer prefix `layer`.
fn source(layer: &str, a: &Authored, sets: &[Set], i: usize) -> RulesetText {
    RulesetText {
        handle: format!("{layer}:{}", a.docs[i]),
        rows: a.rules[i]
            .iter()
            .zip(sets[i].rules.iter())
            .map(|(id, (_, body))| (id.clone(), body.to_string()))
            .collect(),
    }
}

/// `Rdy::open` of `dir` once every earlier holder in this process has let it go. The deadline
/// is a hang guard.
async fn free_store(dir: &Path) -> Rdy {
    let start = Instant::now();
    loop {
        match Rdy::open(dir) {
            Ok(r) => return r,
            Err(e)
                if (e.code == "E_LOCKED" || e.code == "E_HELD_BY_READER")
                    && start.elapsed() < DEADLINE =>
            {
                // the dropped servers end on this runtime: give them the turn
                tokio::task::yield_now().await;
            }
            Err(e) => panic!("the store never came free: {e:?}"),
        }
    }
}

/// A project and a meta project, each with two stored rulesets (one required), in one isolated
/// world, with a recorder handle on each so that no count waits on a worker's start or stop.
struct Fx {
    w: World,
    pd: Dir,
    md: Dir,
    pa: Authored,
    ma: Authored,
    served: Recorder,
    meta: Recorder,
}

fn fx() -> Fx {
    let w = World::new();
    let (pd, md) = (w.project(), w.project());
    let pa = author(pd.path(), "Small changes keep review cheap", PROJECT_SETS);
    let ma = author(md.path(), "One spelling in every reply", META_SETS);
    w.person(md.path());
    let served = Recorder::for_project(&pd.path().join(".rdy")).unwrap();
    let meta = Recorder::for_project(&md.path().join(".rdy")).unwrap();
    Fx {
        w,
        pd,
        md,
        pa,
        ma,
        served,
        meta,
    }
}

impl Fx {
    /// The real person reader of this world, in direct mode.
    fn reader(&self) -> PersonReader {
        let (platform, env) = self.w.path_env();
        PersonReader::direct(env!("CARGO_PKG_VERSION")).with_env(platform, env)
    }

    /// An in-process engine on the project with `host` and the marks `marks`, once the store is
    /// free.
    async fn engine_with(
        &self,
        host: Arc<dyn PersonHost>,
        marks: &Arc<SessionRegistry>,
    ) -> Arc<dyn Engine> {
        let start = Instant::now();
        loop {
            match Local::open(self.pd.path()) {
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

    async fn engine(&self, marks: &Arc<SessionRegistry>) -> Arc<dyn Engine> {
        self.engine_with(Arc::new(self.reader()), marks).await
    }

    fn p(&self, i: usize) -> String {
        format!("project:{}", self.pa.docs[i])
    }

    fn q(&self, i: usize) -> String {
        format!("person:{}", self.ma.docs[i])
    }

    fn project_src(&self, i: usize) -> RulesetText {
        source("project", &self.pa, PROJECT_SETS, i)
    }

    fn person_src(&self, i: usize) -> RulesetText {
        source("person", &self.ma, META_SETS, i)
    }

    /// The serving project's values.
    fn values(&self) -> SessionValues {
        SessionValues::open(&self.pd.path().join(".rdy")).expect("the project's secret")
    }
}

/// A fresh connection to `engine` on `hub`.
async fn wire(engine: &Arc<dyn Engine>, hub: &Arc<NotifyHub>, sid: u64) -> Wire {
    Wire::project(engine, hub, sid).await
}

#[tokio::test]
async fn r6205_stored_rulesets_have_session_values() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let load = json!({"load": [fx.p(1), fx.q(1)]});
    let mut c = wire(&engine, &hub, 1).await;
    let (err, v) = c
        .call("rdy_instructions", load.clone(), claim("agent:a", "r1"))
        .await;
    assert!(!err, "{v}");
    let sv = fx.values();
    let a1 = caller("agent:a", Some("r1"));
    let stored = [
        fx.project_src(0),
        fx.project_src(1),
        fx.person_src(0),
        fx.person_src(1),
    ];
    // each stored ruleset, whole, with one line stating the caller's value of its text; person
    // rules use the serving project's secret too
    let mut seen = BTreeSet::new();
    for src in &stored {
        let value = sv.value(&a1, src);
        assert_eq!(rows_of(&v, &src.handle), with_line(src, &value), "{v}");
        assert!(marks.was_held(&a1, &src.handle), "{}", src.handle);
        assert_eq!(marks.last_value(&a1, &src.handle), Some(value.clone()));
        assert!(seen.insert(value), "{} repeats a value", src.handle);
    }
    let boot = RulesetText::builtin("bootstrap").unwrap();
    let vb = sv.value(&a1, &boot);
    assert_eq!(rows_of(&v, "rdy:bootstrap"), builtin_rows("bootstrap", &vb));
    assert_eq!(marks.last_value(&a1, "rdy:bootstrap"), Some(vb));
    assert_eq!(
        delivered(&v),
        [
            "rdy:bootstrap".to_string(),
            fx.p(0),
            fx.p(1),
            fx.q(0),
            fx.q(1)
        ]
    );
    // a first delivery warns of nothing and counts nothing, anywhere
    assert!(advisories(&v).is_empty(), "{v}");
    assert!(counted(&fx.served).is_empty() && counted(&fx.meta).is_empty());

    // another actor and another run: the same text, each with values of its own
    for (n, (actor, run)) in [("agent:b", "r1"), ("agent:a", "r2")]
        .into_iter()
        .enumerate()
    {
        let mut c = wire(&engine, &hub, 2 + n as u64).await;
        let (err, o) = c
            .call("rdy_instructions", load.clone(), claim(actor, run))
            .await;
        assert!(!err, "{o}");
        assert_eq!(masked(&o), masked(&v));
        let who = caller(actor, Some(run));
        for src in &stored {
            let value = sv.value(&who, src);
            assert_ne!(Some(&value), marks.last_value(&a1, &src.handle).as_ref());
            assert_eq!(rows_of(&o, &src.handle), with_line(src, &value));
            assert_eq!(marks.last_value(&who, &src.handle), Some(value));
        }
        assert!(advisories(&o).is_empty(), "{o}");
    }
    assert!(counted(&fx.served).is_empty() && counted(&fx.meta).is_empty());
}

#[tokio::test]
async fn r6205_value_lines_keep_their_text() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let mut c = wire(&engine, &hub, 1).await;
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"full": true, "load": [fx.p(1)]}),
            claim("agent:a", "r1"),
        )
        .await;
    assert!(!err, "{v}");
    let sv = fx.values();
    let a1 = caller("agent:a", Some("r1"));
    let names = rdy_qa::guide_bundle::rulesets();
    assert_eq!(names.len(), 12);
    let mut without: Vec<&str> = vec![];
    for name in &names {
        let handle = format!("rdy:{name}");
        let src = RulesetText::builtin(name).unwrap();
        let got = rows_of(&v, &handle);
        match kungfu::owner(name) {
            Some(o) => {
                // every row but the last is its source; the last is the base's row with only
                // the value changed: the same bytes, the same length
                let value = sv.value(&a1, &src);
                let base = ending(&src.rows, &owner_line(&static_value(&src), &o.tools));
                assert_eq!(got.len(), src.rows.len(), "{handle}");
                assert_eq!(got[..got.len() - 1], base[..base.len() - 1], "{handle}");
                let (now, was) = (&got.last().unwrap().1, &base.last().unwrap().1);
                assert_eq!(now.len(), was.len(), "{handle}");
                let at = was.rfind("pass kungfu: \"").unwrap() + "pass kungfu: \"".len();
                assert_eq!(now[..at], was[..at], "{handle}");
                assert_eq!(&now[at..at + kungfu::VALUE_BYTES], value, "{handle}");
                assert_eq!(
                    now[at + kungfu::VALUE_BYTES..],
                    was[at + kungfu::VALUE_BYTES..],
                    "{handle}"
                );
                assert_eq!(got, builtin_rows(name, &value));
                assert_eq!(marks.last_value(&a1, &handle), Some(value));
            }
            None => {
                // no value and no line: the rows are the source, and nothing is marked
                assert_eq!(got, src.rows, "{handle}");
                assert!(!marks.was_held(&a1, &handle), "{handle}");
                without.push(name);
            }
        }
    }
    assert_eq!(without, NON_OWNERS);
    // a stored ruleset: exactly one line, at the end of its final row; earlier rows are source
    for src in [fx.project_src(0), fx.project_src(1), fx.person_src(0)] {
        let got = rows_of(&v, &src.handle);
        let lines: usize = got
            .iter()
            .map(|(_, t)| t.matches("Kungfu: kf-").count())
            .sum();
        assert_eq!(lines, 1, "{}", src.handle);
        assert_eq!(got, with_line(&src, &sv.value(&a1, &src)));
    }
    // the stored optional ruleset of the meta project was not asked for: neither text nor mark
    assert!(rows_of(&v, &fx.q(1)).is_empty());
    assert!(!marks.was_held(&a1, &fx.q(1)));
    assert!(advisories(&v).is_empty(), "{v}");
    assert!(counted(&fx.served).is_empty() && counted(&fx.meta).is_empty());
}

#[tokio::test]
async fn r6205_current_old_missing_and_full_delivery() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let mut engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let me = claim("agent:a", "r1");
    let a1 = caller("agent:a", Some("r1"));
    let (b, p, t, q) = ("rdy:bootstrap".to_string(), fx.p(0), fx.p(1), fx.q(0));
    let (b, p, t, q) = (b.as_str(), p.as_str(), t.as_str(), q.as_str());
    let sv = fx.values();
    let base = |src: &RulesetText| sv.value(&a1, src);
    let boot = RulesetText::builtin("bootstrap").unwrap();
    let mut c = wire(&engine, &hub, 1).await;

    // missing with no complete delivery: full text, no miss
    let (err, first) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{first}");
    assert_eq!(delivered(&first), [b, p, q]);
    assert_eq!(
        rows_of(&first, p),
        with_line(&fx.project_src(0), &base(&fx.project_src(0)))
    );
    assert_eq!(
        rows_of(&first, q),
        with_line(&fx.person_src(0), &base(&fx.person_src(0)))
    );
    assert_eq!(rows_of(&first, b), builtin_rows("bootstrap", &base(&boot)));
    assert!(advisories(&first).is_empty(), "{first}");
    for h in [b, p, q] {
        assert!(marks.was_held(&a1, h), "{h}");
    }
    let current = values_in(&first);
    assert_eq!(current.len(), 3);

    // every current value: full text again, no miss
    let (err, v) = c
        .call("rdy_instructions", json!({"kungfu": current}), me.clone())
        .await;
    assert!(!err);
    assert_eq!(v["instructions"], first["instructions"]);
    assert!(advisories(&v).is_empty(), "{v}");

    // missing after a complete delivery: full text, each delivered ruleset lost
    let (err, v) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err);
    assert_eq!(v["instructions"], first["instructions"]);
    assert_eq!(
        warned(&v),
        expect(&[(Miss::Lost, b), (Miss::Lost, p), (Miss::Lost, q)])
    );

    // an old value: the first rule changes, so its ruleset's value does; the old one is the
    // one last delivered, so it is wrong, with the new text and value
    let old_p = value_in(&first, p).unwrap();
    drop((c, engine));
    let edited = "Write small changes.\n\nKeep one idea per change.\n\nName the change.";
    {
        let mut r = free_store(fx.pd.path()).await;
        write(
            &mut r,
            "edit",
            json!([{"op": "update", "id": fx.pa.rules[0][0], "body": edited}]),
        )
        .unwrap();
        land(&mut r, "edit").unwrap();
        r.close().unwrap();
    }
    engine = fx.engine(&marks).await;
    let mut c = wire(&engine, &hub, 2).await;
    let mut now_p = fx.project_src(0);
    now_p.rows[0].1 = edited.to_string();
    let new_p = base(&now_p);
    assert_ne!(new_p, old_p);
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"kungfu": [current[0], old_p, current[2]]}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(rows_of(&v, p), with_line(&now_p, &new_p));
    assert_eq!(warned(&v), expect(&[(Miss::Wrong, p)]));
    assert_eq!(marks.last_value(&a1, p), Some(new_p.clone()));

    // a value no ruleset has: every requested ruleset left is wrong, the new load too
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"load": [t], "kungfu": [STALE]}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(
        rows_of(&v, t),
        with_line(&fx.project_src(1), &base(&fx.project_src(1)))
    );
    assert_eq!(
        warned(&v),
        expect(&[
            (Miss::Wrong, b),
            (Miss::Wrong, p),
            (Miss::Wrong, t),
            (Miss::Wrong, q)
        ])
    );
    // an invalid list is a value that matches nothing: the same, and the call goes on
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"load": [t], "kungfu": 5}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(delivered(&v), [b, p, t, q]);
    assert_eq!(
        warned(&v),
        expect(&[
            (Miss::Wrong, b),
            (Miss::Wrong, p),
            (Miss::Wrong, t),
            (Miss::Wrong, q)
        ])
    );

    // full: every built-in in full; the ones held before are lost, the new ones count nothing,
    // and the stored optional ruleset still needs its load
    let (err, full) = c
        .call("rdy_instructions", json!({"full": true}), me.clone())
        .await;
    assert!(!err, "{full}");
    let mut want: Vec<String> = rdy_qa::guide_bundle::rulesets()
        .iter()
        .map(|n| format!("rdy:{n}"))
        .collect();
    want.extend([p.to_string(), q.to_string()]);
    assert_eq!(delivered(&full), want);
    for name in rdy_qa::guide_bundle::rulesets() {
        let src = RulesetText::builtin(&name).unwrap();
        assert_eq!(
            rows_of(&full, &format!("rdy:{name}")),
            builtin_rows(&name, &base(&src)),
            "{name}"
        );
    }
    assert_eq!(
        warned(&full),
        expect(&[(Miss::Lost, b), (Miss::Lost, p), (Miss::Lost, q)])
    );
    for h in OWNERS {
        assert!(marks.was_held(&a1, h), "{h}");
    }
    // full with every current value: no miss
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"full": true, "kungfu": values_in(&full)}),
            me.clone(),
        )
        .await;
    assert!(!err);
    assert_eq!(v["instructions"], full["instructions"]);
    assert!(advisories(&v).is_empty(), "{v}");

    // the exact counts: built-in and project misses in the serving project, the person one in
    // the meta project and nowhere else
    assert_eq!(
        tally(&fx.served, "agent:a", Some("r1")),
        tallied(&[("bootstrap", (0, 2, 2)), (p, (0, 2, 3)), (t, (0, 0, 2)),])
    );
    assert_eq!(
        tally(&fx.meta, "agent:a", Some("r1")),
        tallied(&[(q, (0, 2, 2))])
    );
    // the overview's line says the serving project's totals; the call passes its value
    let vb = value_in(&full, b).unwrap();
    let (err, o) = c
        .call("rdy_overview", json!({"kungfu": vb}), me.clone())
        .await;
    assert!(!err, "{o}");
    assert!(advisories(&o).is_empty(), "{o}");
    assert_eq!(
        o["kungfu"],
        "kungfu: 0 not loaded, 4 lost, 7 wrong, in 1 sessions."
    );
}

#[tokio::test]
async fn r6205_menu_partial_and_failed_replies_mark_nothing() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let me = claim("agent:a", "r1");
    let a1 = caller("agent:a", Some("r1"));
    let mut c = wire(&engine, &hub, 1).await;

    // a refused call marks nothing and counts nothing, whatever values it passes
    let many: Vec<String> = (0..1025).map(|i| format!("d-{i:05}")).collect();
    for (args, code) in [
        (
            json!({"load": ["project:d-ZZZZZ"], "kungfu": [STALE]}),
            "E_NOT_FOUND",
        ),
        (json!({"load": ["team:x"]}), "E_BAD_INPUT"),
        (json!({"full": true, "load": many}), "E_LIMIT"),
    ] {
        let (err, e) = c.call("rdy_instructions", args, me.clone()).await;
        assert!(err, "{e}");
        assert_eq!(e["code"], code, "{e}");
        assert_eq!(marks.sessions(), 0, "{code}");
    }
    assert!(counted(&fx.served).is_empty() && counted(&fx.meta).is_empty());

    // the first complete reply has no earlier delivery: no miss, though a refused call passed a
    // value before it
    let (err, v) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{v}");
    assert!(advisories(&v).is_empty(), "{v}");
    // the menu names the optional rulesets; a menu entry is no delivery
    let menu: BTreeSet<String> = v["menu"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_string())
        .collect();
    let held: BTreeSet<String> = menu
        .iter()
        .filter(|h| marks.was_held(&a1, h))
        .cloned()
        .collect();
    assert!(menu.contains(&fx.p(1)) && menu.contains(&fx.q(1)), "{v}");
    assert_eq!(
        held,
        BTreeSet::from(["rdy:bootstrap".to_string(), fx.p(0), fx.q(0)])
    );
    for h in [fx.p(1), fx.q(1)] {
        assert!(rows_of(&v, &h).is_empty(), "{h}");
        assert_eq!(marks.last_value(&a1, &h), None);
    }
    // a built-in ruleset that owns no tool arrives whole and is still no delivery to mark
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"load": ["rdy:as-built"], "kungfu": values_in(&v)}),
            me.clone(),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(
        rows_of(&v, "rdy:as-built"),
        RulesetText::builtin("as-built").unwrap().rows
    );
    assert!(!marks.was_held(&a1, "rdy:as-built"));
    assert!(advisories(&v).is_empty(), "{v}");

    // a reply past its byte bound is refused whole: there is no delivery, so nothing to mark
    let state = engine.read();
    let root = engine.root();
    let reader = fx.reader();
    let tight = Bounds {
        reply_bytes: 2_000,
        ..BOUNDS
    };
    let e = instructions::deliver_valued_with(
        Some((&state, &root)),
        &LoadRequest::parse(&[fx.p(1)]).unwrap().with_full(true),
        &caller("agent:z", Some("z1")),
        Some(&reader),
        &fx.values(),
        &tight,
    )
    .unwrap_err();
    assert_eq!(e.code, "E_LIMIT");
    drop(state);
    assert!(!marks.was_held(&caller("agent:z", Some("z1")), "rdy:bootstrap"));
    // and the same caller's later complete reply is a first one
    let mut z = wire(&engine, &hub, 2).await;
    let (err, v) = z
        .call("rdy_instructions", json!({}), claim("agent:z", "z1"))
        .await;
    assert!(!err, "{v}");
    assert!(advisories(&v).is_empty(), "{v}");
    assert!(counted(&fx.served).is_empty() && counted(&fx.meta).is_empty());
}

#[tokio::test]
async fn r6205_person_counts_go_only_to_meta() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let me = claim("agent:a", "r1");
    let mut c = wire(&engine, &hub, 1).await;
    let (b, p, q) = ("rdy:bootstrap".to_string(), fx.p(0), fx.q(0));
    let (b, p, q) = (b.as_str(), p.as_str(), q.as_str());

    let (err, first) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{first}");
    let (err, again) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{again}");
    // the reload is whole, and warns of each ruleset in the same words, the person one too
    assert_eq!(again["instructions"], first["instructions"]);
    assert_eq!(
        warned(&again),
        expect(&[(Miss::Lost, b), (Miss::Lost, p), (Miss::Lost, q)])
    );
    // an ordinary miss stays the serving project's
    let (err, tags) = c.call("rdy_tags", json!({}), me.clone()).await;
    assert!(!err, "{tags}");
    assert_eq!(advisories(&tags).len(), 1, "{tags}");

    assert_eq!(
        tally(&fx.served, "agent:a", Some("r1")),
        tallied(&[
            ("bootstrap", (0, 1, 0)),
            (p, (0, 1, 0)),
            ("read", (1, 0, 0))
        ])
    );
    assert_eq!(
        tally(&fx.meta, "agent:a", Some("r1")),
        tallied(&[(q, (0, 1, 0))])
    );
    assert!(
        counted(&fx.served)
            .iter()
            .all(|k| !k.starts_with("person:"))
    );
    // on disk too: the project's file holds no person row, the meta project's holds it
    settle(&fx.served);
    settle(&fx.meta);
    let here = file_keys(fx.pd.path());
    assert!(here.contains(p) && here.contains("bootstrap"), "{here:?}");
    assert!(here.iter().all(|k| !k.starts_with("person:")), "{here:?}");
    assert_eq!(file_keys(fx.md.path()), BTreeSet::from([q.to_string()]));
    // the meta project counted it without its text or a value: its own count file has no kungfu
    // value and no rule text
    let meta_file = std::fs::read_to_string(fx.md.path().join(".rdy/run").join(FILE_NAME)).unwrap();
    assert!(!meta_file.contains("kf-") && !meta_file.contains("British"));
}

/// The person reader whose count request always fails, and which keeps what it was asked.
struct FailingCounts {
    inner: PersonReader,
    asked: Arc<Mutex<Vec<Vec<Observation>>>>,
}

impl PersonHost for FailingCounts {
    fn locate(&self) -> Result<PersonSource, RdyError> {
        self.inner.locate()
    }

    fn person_actor(&self, project: &Path) -> Result<String, RdyError> {
        self.inner.person_actor(project)
    }

    fn fetch(
        &self,
        meta: &Path,
        load: &LoadRequest,
        caller: &Caller,
    ) -> Result<Contribution, RdyError> {
        self.inner.fetch(meta, load, caller)
    }

    fn record(
        &self,
        _meta: &Path,
        _caller: &Caller,
        observations: &[Observation],
    ) -> Result<(), RdyError> {
        self.asked.lock().unwrap().push(observations.to_vec());
        Err(RdyError::new(
            rdy_engine::E_IO,
            "the meta project cannot count now",
            "retry",
        ))
    }
}

#[tokio::test]
async fn r6205_person_failure_does_not_change_the_action() {
    let fx = fx();
    let me = claim("agent:a", "r1");
    let a1 = caller("agent:a", Some("r1"));
    let q = fx.q(0);
    let q = q.as_str();

    // the same two calls through a reader whose count fails and through the real one
    let mut replies = vec![];
    let asked = Arc::new(Mutex::new(vec![]));
    for failing in [true, false] {
        let marks = Arc::new(SessionRegistry::new());
        let host: Arc<dyn PersonHost> = if failing {
            Arc::new(FailingCounts {
                inner: fx.reader(),
                asked: Arc::clone(&asked),
            })
        } else {
            Arc::new(fx.reader())
        };
        let engine = fx.engine_with(host, &marks).await;
        let hub = NotifyHub::new();
        let mut c = wire(&engine, &hub, 1).await;
        let (e1, first) = c.call("rdy_instructions", json!({}), me.clone()).await;
        let (e2, again) = c.call("rdy_instructions", json!({}), me.clone()).await;
        assert!(!e1 && !e2, "{first} {again}");
        // the marks are the same either way
        assert_eq!(marks.last_value(&a1, q), value_in(&again, q));
        replies.push((first, again));
        if failing {
            // the failure reached the reader once, with the one person miss and nothing else
            assert_eq!(
                *asked.lock().unwrap(),
                [vec![Observation {
                    ruleset: q.to_string(),
                    case: rdy_engine::kungfu_counts::Case::Lost
                }]]
            );
            assert!(counted(&fx.meta).is_empty());
        }
        drop((c, engine));
    }
    // the replies are the same, byte for byte: text, values and warnings
    assert_eq!(replies[0], replies[1]);
    assert_eq!(
        warned(&replies[0].1),
        expect(&[
            (Miss::Lost, "rdy:bootstrap"),
            (Miss::Lost, fx.p(0).as_str()),
            (Miss::Lost, q)
        ])
    );
    // the serving project counted both runs; the meta project only the real reader's
    assert_eq!(
        tally(&fx.served, "agent:a", Some("r1")),
        tallied(&[("bootstrap", (0, 2, 0)), (fx.p(0).as_str(), (0, 2, 0))])
    );
    assert_eq!(
        tally(&fx.meta, "agent:a", Some("r1")),
        tallied(&[(q, (0, 1, 0))])
    );
}

#[tokio::test]
async fn r6205_reconnect_restart_and_no_run_are_defined() {
    let fx = fx();
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let me = claim("agent:a", "r1");
    let (b, p, q) = ("rdy:bootstrap".to_string(), fx.p(0), fx.q(0));
    let (b, p, q) = (b.as_str(), p.as_str(), q.as_str());

    let mut one = wire(&engine, &hub, 1).await;
    let (err, first) = one.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{first}");
    let values = values_in(&first);
    drop(one);
    // a reconnect shares the engine's marks: the reload is lost, with the same values
    let mut two = wire(&engine, &hub, 2).await;
    let (err, v) = two.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err);
    assert_eq!(v["instructions"], first["instructions"]);
    assert_eq!(
        warned(&v),
        expect(&[(Miss::Lost, b), (Miss::Lost, p), (Miss::Lost, q)])
    );

    // no run: a session of its own, with values of its own
    let bare = caller("agent:a", None);
    let mut alone = wire(&engine, &hub, 3).await;
    let (err, v) = alone
        .call(
            "rdy_session",
            json!({"actor": "agent:a", "role": "reader"}),
            json!({}),
        )
        .await;
    assert!(!err, "{v}");
    let (err, v) = alone.call("rdy_instructions", json!({}), json!({})).await;
    assert!(!err, "{v}");
    assert!(advisories(&v).is_empty(), "{v}");
    let sv = fx.values();
    assert_eq!(
        rows_of(&v, p),
        with_line(&fx.project_src(0), &sv.value(&bare, &fx.project_src(0)))
    );
    for (now, before) in values_in(&v).iter().zip(&values) {
        assert_ne!(now, before);
    }
    assert!(marks.was_held(&bare, p));
    let counts = tally(&fx.served, "agent:a", Some("r1"));
    assert_eq!(counts, tallied(&[("bootstrap", (0, 1, 0)), (p, (0, 1, 0))]));
    assert!(tally(&fx.served, "agent:a", None).is_empty());

    // a restart has marks of its own: the same secret gives the same values, and the first
    // reload after it is a first delivery, so it counts nothing
    drop((two, alone, engine, marks));
    let fresh = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&fresh).await;
    let hub = NotifyHub::new();
    let mut back = wire(&engine, &hub, 4).await;
    let (err, v) = back.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{v}");
    assert_eq!(v["instructions"], first["instructions"]);
    assert_eq!(values_in(&v), values);
    assert!(advisories(&v).is_empty(), "{v}");
    assert_eq!(tally(&fx.served, "agent:a", Some("r1")), counts);
    assert_eq!(
        tally(&fx.meta, "agent:a", Some("r1")),
        tallied(&[(q, (0, 1, 0))])
    );
}

#[tokio::test]
async fn r6205_limits_do_not_evict_functional_claims() {
    let fx = fx();
    let start = Instant::now();
    let at = Arc::new(Mutex::new(start));
    let clock = Arc::clone(&at);
    let marks = Arc::new(SessionRegistry::with_clock(Arc::new(move || {
        *clock.lock().unwrap()
    })));
    // the engine's marks are full of advisory sessions, the oldest first
    let x = |n: usize| caller(&format!("agent:x{n:04}"), Some("x"));
    for n in 0..MAX_SESSIONS {
        *at.lock().unwrap() = start + Duration::from_millis(n as u64);
        marks.mark_delivered(&x(n), "rdy:bootstrap", STALE);
    }
    *at.lock().unwrap() = start + Duration::from_secs(60);
    // the claims registry is full of functional settings
    let key = |n: usize| (format!("agent:f{n:04}"), Some("f".to_string()));
    let claims = Registry::new();
    for n in 0..MAX_SETTINGS {
        claims
            .save(&key(n), format!("v{n}"), Role::Reader, None)
            .unwrap();
    }
    let hub = NotifyHub::with_claims(claims);
    let engine = fx.engine(&marks).await;
    let sv = fx.values();
    let t = fx.project_src(1);

    // a delivery to a claimed session makes room by the oldest advisory session alone
    let f0 = caller("agent:f0000", Some("f"));
    let mut c = wire(&engine, &hub, 1).await;
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"load": [t.handle]}),
            claim("agent:f0000", "f"),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(rows_of(&v, &t.handle), with_line(&t, &sv.value(&f0, &t)));
    assert_eq!(marks.sessions(), MAX_SESSIONS);
    assert!(marks.was_held(&f0, &t.handle));
    assert!(!marks.was_held(&x(0), "rdy:bootstrap"));
    assert!(marks.was_held(&x(1), "rdy:bootstrap"));
    assert_eq!(hub.claims().len(), MAX_SETTINGS);
    for n in 0..MAX_SETTINGS {
        let s = hub.claims().get(&key(n)).unwrap();
        assert_eq!(
            (s.view.as_deref(), s.role),
            (Some(format!("v{n}").as_str()), Some(Role::Reader))
        );
    }

    // a session full of handles: the delivery goes out whole, and its new rulesets are not
    // marked, so a reload with no value counts no miss
    let f1 = caller("agent:f0001", Some("f"));
    // These synthetic handles cannot alias generated project:d-* rulesets. A collision here
    // would be a real earlier delivery and must warn, not be hidden by the capacity check.
    for n in 0..MAX_SESSION_HANDLES {
        marks.mark_delivered(&f1, &format!("project:pressure-{n:05}"), STALE);
    }
    assert_eq!(marks.sessions(), MAX_SESSIONS);
    // x1 was inspected above (and touched); x2 is now the oldest advisory session.
    assert!(!marks.was_held(&x(2), "rdy:bootstrap"));
    assert!(marks.was_held(&x(1), "rdy:bootstrap"));
    assert_eq!(marks.handles(), MAX_SESSIONS + 2 + MAX_SESSION_HANDLES);
    assert!(!marks.was_held(&f1, &t.handle));
    let mut c = wire(&engine, &hub, 2).await;
    for _ in 0..2 {
        let (err, v) = c
            .call(
                "rdy_instructions",
                json!({"load": [t.handle]}),
                claim("agent:f0001", "f"),
            )
            .await;
        assert!(!err, "{v}");
        assert_eq!(rows_of(&v, &t.handle), with_line(&t, &sv.value(&f1, &t)));
        assert!(advisories(&v).is_empty(), "{v}");
        assert!(!marks.was_held(&f1, &t.handle));
        assert!(!marks.was_held(&f1, "rdy:bootstrap"));
    }
    assert!(tally(&fx.served, "agent:f0001", Some("f")).is_empty());
    assert_eq!(hub.claims().len(), MAX_SETTINGS);
    for n in 0..MAX_SETTINGS {
        let s = hub.claims().get(&key(n)).unwrap();
        assert_eq!(
            (s.view.as_deref(), s.role),
            (Some(format!("v{n}").as_str()), Some(Role::Reader))
        );
    }

    // A genuine mark for exactly the generated handle still causes a lost warning; do not
    // silence collisions globally just to make the full-session case pass.
    let collision = caller("agent:f0003", Some("f"));
    marks.mark_delivered(&collision, &t.handle, STALE);
    assert!(marks.was_held(&collision, &t.handle));
    let mut c = wire(&engine, &hub, 3).await;
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"load": [t.handle]}),
            claim("agent:f0003", "f"),
        )
        .await;
    assert!(!err, "{v}");
    assert_eq!(
        rows_of(&v, &t.handle),
        with_line(&t, &sv.value(&collision, &t))
    );
    assert_eq!(warned(&v), expect(&[(Miss::Lost, &t.handle)]));
    assert_eq!(hub.claims().len(), MAX_SETTINGS);
    assert_eq!(marks.sessions(), MAX_SESSIONS);
    assert!(marks.was_held(&f1, "project:pressure-00000"));

    // a handle keeps its mark up to the longest load id, and past it makes none
    let room = caller("agent:f0002", Some("f"));
    let longest = format!(
        "project:{}",
        "d".repeat(MAX_HANDLE_BYTES - "project:".len())
    );
    assert_eq!(longest.len(), MAX_HANDLE_BYTES);
    marks.mark_delivered(&room, &longest, STALE);
    assert_eq!(marks.last_value(&room, &longest).as_deref(), Some(STALE));
    let past = format!("{longest}d");
    marks.mark_delivered(&room, &past, STALE);
    assert!(!marks.was_held(&room, &past));
}

/// Copies the tree at `from` into `to`, every file and directory private to this account, as rdy
/// makes them.
fn copy(from: &Path, to: &Path) {
    for e in std::fs::read_dir(from).unwrap() {
        let path = e.unwrap().path();
        let dest = to.join(path.file_name().unwrap());
        if path.is_dir() {
            pio::create_private_dir(&dest).unwrap();
            copy(&path, &dest);
        } else {
            let mut f = pio::open_no_follow(
                pio::private_file(OpenOptions::new().write(true).create_new(true)),
                &dest,
            )
            .unwrap();
            f.write_all(&std::fs::read(&path).unwrap()).unwrap();
            f.sync_all().unwrap();
        }
    }
}

#[test]
fn r6403_copied_secret_is_private() {
    let (s, _pa) = served_project();
    let two = short_tempdir();
    copy(s.dir.path(), two.path());
    let rel = Path::new(".rdy/run").join(SECRET_NAME);
    let copied = std::fs::File::open(two.path().join(&rel)).unwrap();
    let who = pio::privacy(&copied).unwrap();
    assert!(who.mine && who.private, "the copied secret is not private");
    assert_eq!(
        std::fs::read(two.path().join(&rel)).unwrap(),
        std::fs::read(s.dir.path().join(&rel)).unwrap()
    );
}

/// The rows of the built-in and project rulesets of `v`: what every transport of one project
/// serves alike, whatever person layer its process finds.
fn served_rows(v: &Value) -> Vec<Value> {
    v["instructions"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["layer"] != "person")
        .cloned()
        .collect()
}

/// `rdy --json <args>` outside every project in `cwd`, as `actor`/`run`.
fn outside(cwd: &Path, env: &[(String, String)], args: &[&str]) -> Value {
    let mut cmd = rdy_qa::fixtures::rdy_command();
    cmd.arg("--json")
        .args(args)
        .env_remove("RDY_NO_DAEMON")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("RDY_ACTOR", "agent:a")
        .env("RDY_RUN", "a1")
        .current_dir(cwd);
    let out = rdy_qa::fixtures::output_within(&mut cmd, Duration::from_secs(120)).expect("rdy ran");
    assert!(
        out.status.success(),
        "rdy {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("JSON")
}

/// `(not_loaded, lost, wrong)` by ruleset of `actor`'s rows in `rdy status --json`.
fn status_rows(s: &Served, actor: &str) -> BTreeMap<String, (u64, u64, u64)> {
    let out = s.rdy(&["--json", "status"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    let mut all: BTreeMap<String, (u64, u64, u64)> = BTreeMap::new();
    for r in v["kungfu_counts"].as_array().into_iter().flatten() {
        if r["actor"] == actor {
            let t = all
                .entry(r["ruleset"].as_str().unwrap().to_string())
                .or_default();
            t.0 += r["not_loaded"].as_u64().unwrap();
            t.1 += r["lost"].as_u64().unwrap();
            t.2 += r["wrong"].as_u64().unwrap();
        }
    }
    all
}

/// The project of the transport tests: the project sets, and its secret made, so that every copy
/// holds the same ids and the same secret.
fn served_project() -> (Served, Authored) {
    let s = Served::new();
    let a = author(
        s.dir.path(),
        "Small changes keep review cheap",
        PROJECT_SETS,
    );
    SessionValues::open(&s.dir.path().join(".rdy")).unwrap();
    (s, a)
}

#[test]
fn r6205_cli_stdio_http_and_projectless_agree() {
    // The in-process HTTP host reads the ambient person layer. Run this fixture in its own
    // process so neither another test nor the invoking account can supply that layer.
    if std::env::var_os("RDY_R6205_ISOLATED").is_none() {
        let home = short_tempdir();
        let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
        cmd.args([
            &rdy_qa::test_name!("r6205_cli_stdio_http_and_projectless_agree"),
            "--exact",
            "--nocapture",
        ])
        .env("RDY_R6205_ISOLATED", "1");
        rdy_qa::fixtures::isolate_person(&mut cmd, home.path(), &home.path().join(".config"));
        let out = rdy_qa::fixtures::output_within(&mut cmd, Duration::from_secs(120))
            .expect("isolated fixture ran");
        assert!(
            out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("1 passed; 0 failed"),
            "isolated fixture: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        return;
    }
    let (s, pa) = served_project();
    let two = short_tempdir();
    copy(s.dir.path(), two.path());
    std::fs::write(
        two.path().join(".rdy/local.yaml"),
        "serve:\n  mcp_http: true\n",
    )
    .unwrap();
    let sv = SessionValues::open(&s.dir.path().join(".rdy")).unwrap();
    let a1 = caller("agent:a", Some("a1"));
    let (b, p, t) = (
        "rdy:bootstrap".to_string(),
        format!("project:{}", pa.docs[0]),
        format!("project:{}", pa.docs[1]),
    );
    let (b, p, t) = (b.as_str(), p.as_str(), t.as_str());
    let tsrc = source("project", &pa, PROJECT_SETS, 1);
    let load = ["instructions", "--load", t];

    // the CLI, as the agent: the same text and values; it takes no value and warns of nothing
    let cli = |s: &Served| -> Value {
        let mut args = vec!["--json"];
        args.extend(load);
        let out = s.rdy_as("agent:a", Some("a1"), &args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let c1 = cli(&s);
    assert_eq!(delivered(&c1)[..3], [b, p, t]);
    assert_eq!(rows_of(&c1, t), with_line(&tsrc, &sv.value(&a1, &tsrc)));
    let boot = RulesetText::builtin("bootstrap").unwrap();
    assert_eq!(
        rows_of(&c1, b),
        builtin_rows("bootstrap", &sv.value(&a1, &boot))
    );
    let c2 = cli(&s);
    assert_eq!(c2, c1);
    assert!(advisories(&c2).is_empty(), "{c2}");

    // stdio, through the same daemon: the same reply; the CLI's delivery is the daemon's mark,
    // so a reload with no value is lost, and one with the values is not
    let mut c = McpClient::start_proxy(&s).raw();
    assert!(
        c.call(
            "rdy_session",
            json!({"actor": "agent:a", "run": "a1", "role": "reader"})
        )
        .is_ok()
    );
    let current = values_in(&c1);
    let stdio = c
        .call("rdy_instructions", json!({"load": [t], "kungfu": current}))
        .ok();
    assert!(advisories(&stdio).is_empty(), "{stdio}");
    assert_eq!(served_rows(&stdio), served_rows(&c1));
    let lost = c.call("rdy_instructions", json!({"load": [t]})).ok();
    assert_eq!(served_rows(&lost), served_rows(&c1));
    let misses: Vec<Value> = warned(&lost)
        .into_iter()
        .filter(|w| !w["ruleset"].as_str().unwrap().starts_with("person:"))
        .collect();
    assert_eq!(
        misses,
        expect(&[(Miss::Lost, b), (Miss::Lost, p), (Miss::Lost, t)])
    );
    // those misses are the project's, exactly, and reach its own count file; each status
    // request is the pace of the wait, and the deadline a hang guard
    let start = Instant::now();
    loop {
        let st = status_rows(&s, "agent:a");
        let keys = file_keys(s.dir.path());
        if keys.contains(t) && keys.contains(p) && keys.contains("bootstrap") {
            assert_eq!(
                st,
                tallied(&[("bootstrap", (0, 1, 0)), (p, (0, 1, 0)), (t, (0, 1, 0))])
            );
            break;
        }
        assert!(
            start.elapsed() < DEADLINE,
            "the counts never reached the file: {keys:?}"
        );
    }
    drop(c);

    // MCP HTTP over a copy with the same secret: the same rows and values; its own marks make
    // this its first delivery
    let hosted = Hosted::start_in(two);
    let url = hosted
        .run
        .as_ref()
        .expect("running")
        .shared()
        .site_info
        .get()
        .and_then(|i| i.url.clone().ok())
        .expect("the site listens");
    let token = std::fs::read_to_string(hosted.dir.path().join(".rdy/run/mcp-token")).unwrap();
    let ep = Endpoint::of(&url, token.trim_end());
    let (err, http) = ep
        .post(
            &pairs(&legacy(LEGACY[0])),
            &call(
                1,
                "rdy_instructions",
                json!({"load": [t]}),
                rdy_qa::mcp_http::claim("agent:a", "a1"),
            ),
        )
        .tool();
    assert!(!err, "{http}");
    assert_eq!(served_rows(&http), served_rows(&c1));
    assert!(advisories(&http).is_empty(), "{http}");
    drop(hosted);

    // outside every project: the projectless server and the CLI deliver the same built-in text
    // with their process's own values, never the project's and never a fixed one
    let away = short_tempdir();
    let env = s.env_pairs();
    let o1 = outside(away.path(), &env, &["instructions", "--load", "rdy:write"]);
    let o2 = outside(away.path(), &env, &["instructions", "--load", "rdy:write"]);
    assert_eq!(masked(&o1), masked(&o2));
    let write_src = RulesetText::builtin("write").unwrap();
    for o in [&o1, &o2] {
        assert_eq!(delivered(o)[..2], ["rdy:bootstrap", "rdy:write"]);
        let v = value_in(o, "rdy:write").unwrap();
        assert_ne!(v, sv.value(&a1, &write_src));
        assert_ne!(v, static_value(&write_src));
    }
    assert_ne!(value_in(&o1, "rdy:write"), value_in(&o2, "rdy:write"));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let home = tempfile::tempdir().unwrap();
        let hub = NotifyHub::new();
        let mut pl = Wire::projectless(away.path(), home.path(), &hub).await;
        let (err, v) = pl
            .call(
                "rdy_instructions",
                json!({"load": ["rdy:write"]}),
                claim("agent:a", "a1"),
            )
            .await;
        assert!(!err, "{v}");
        let mine = SessionValues::ephemeral().unwrap();
        assert_eq!(
            rows_of(&v, "rdy:write"),
            builtin_rows("write", &mine.value(&a1, &write_src))
        );
        assert_eq!(
            masked(&json!({"instructions": rows_of(&v, "rdy:write")})),
            masked(&json!({"instructions": rows_of(&o1, "rdy:write")}))
        );
        // a reload with the values is current; without them it is lost
        let (_, again) = pl
            .call(
                "rdy_instructions",
                json!({"load": ["rdy:write"], "kungfu": values_in(&v)}),
                claim("agent:a", "a1"),
            )
            .await;
        assert!(advisories(&again).is_empty(), "{again}");
        let (_, lost) = pl
            .call(
                "rdy_instructions",
                json!({"load": ["rdy:write"]}),
                claim("agent:a", "a1"),
            )
            .await;
        assert_eq!(
            warned(&lost),
            expect(&[(Miss::Lost, "rdy:bootstrap"), (Miss::Lost, "rdy:write")])
        );
    });
}

#[tokio::test]
async fn r6205_no_static_value_fallback() {
    let fx = fx();
    let other = fx.w.project();
    author(
        other.path(),
        "Small changes keep review cheap",
        PROJECT_SETS,
    );
    let me = claim("agent:a", "r1");
    let a1 = caller("agent:a", Some("r1"));
    let boot = RulesetText::builtin("bootstrap").unwrap();
    let read = RulesetText::builtin("read").unwrap();

    // two projects, the same caller and the same built-in text: two values, neither the base's
    let marks = Arc::new(SessionRegistry::new());
    let engine = fx.engine(&marks).await;
    let hub = NotifyHub::new();
    let mut c = wire(&engine, &hub, 1).await;
    let (err, here) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{here}");
    let theirs: Arc<dyn Engine> = Arc::new(
        Local::open(other.path())
            .unwrap()
            .with_person_host(Arc::new(fx.reader())),
    );
    let mut d = wire(&theirs, &hub, 2).await;
    let (err, there) = d.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{there}");
    let (vh, vt) = (
        value_in(&here, "rdy:bootstrap").unwrap(),
        value_in(&there, "rdy:bootstrap").unwrap(),
    );
    assert_ne!(vh, vt);
    assert_eq!(vh, fx.values().value(&a1, &boot));
    for v in [&vh, &vt] {
        assert_ne!(v, &static_value(&boot));
    }
    // the base's static value is no value at all: an owned tool warns of it as not current
    let (err, tags) = c
        .call(
            "rdy_tags",
            json!({"kungfu": static_value(&read)}),
            me.clone(),
        )
        .await;
    assert!(!err, "{tags}");
    assert_eq!(
        advisories(&tags),
        [json!({"code": "W_KUNGFU", "message": TOOL_WRONG,
            "fix": "Call rdy_instructions {load: [\"rdy:read\"]} and re-read it before you go on.",
            "ruleset": "rdy:read"})]
    );
    // nor is another project's value: a reload with it is wrong for every ruleset
    let (err, v) = c
        .call(
            "rdy_instructions",
            json!({"kungfu": values_in(&there)}),
            me.clone(),
        )
        .await;
    assert!(!err);
    assert_eq!(v["instructions"], here["instructions"]);
    assert_eq!(
        warned(&v),
        expect(&[
            (Miss::Wrong, "rdy:bootstrap"),
            (Miss::Wrong, fx.p(0).as_str()),
            (Miss::Wrong, fx.q(0).as_str())
        ])
    );
    drop((c, d, engine, theirs));

    // a secret that cannot be read refuses the delivery, boundedly, and marks nothing; an
    // ordinary tool still runs, and with no value service it is not judged
    let broken = fx.w.project();
    let run = broken.path().join(".rdy/run");
    std::fs::create_dir_all(&run).unwrap();
    rdy_qa::platform::set_mode(&run, 0o700).unwrap();
    let secret = run.join(SECRET_NAME);
    std::fs::write(&secret, [7u8; 31]).unwrap();
    rdy_qa::platform::set_mode(&secret, 0o600).unwrap();
    let marks = Arc::new(SessionRegistry::new());
    let engine: Arc<dyn Engine> = Arc::new(
        Local::open(broken.path())
            .unwrap()
            .with_person_host(Arc::new(fx.reader()))
            .with_instruction_sessions(Arc::clone(&marks)),
    );
    let rec = Recorder::for_project(&broken.path().join(".rdy")).unwrap();
    let mut c = wire(&engine, &hub, 3).await;
    let (err, e) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(err, "{e}");
    assert_eq!(
        (&e["code"], &e["message"], &e["fix"]),
        (
            &json!("E_IO"),
            &json!("cannot read the private kungfu secret"),
            &json!("repair .rdy/run/kungfu-secret, then load the ruleset again")
        )
    );
    assert!(!e.to_string().contains("0707"), "{e}");
    assert_eq!(marks.sessions(), 0);
    for args in [json!({}), json!({"kungfu": STALE})] {
        let (err, tags) = c.call("rdy_tags", args, me.clone()).await;
        assert!(!err, "{tags}");
        assert!(advisories(&tags).is_empty(), "{tags}");
    }
    assert!(counted(&rec).is_empty());
    // a repaired secret serves at once: nothing kept the refusal
    std::fs::remove_file(&secret).unwrap();
    let (err, v) = c.call("rdy_instructions", json!({}), me.clone()).await;
    assert!(!err, "{v}");
    assert_eq!(std::fs::read(&secret).unwrap().len(), 32);
    let fixed = SessionValues::open(&broken.path().join(".rdy")).unwrap();
    assert_eq!(value_in(&v, "rdy:bootstrap"), Some(fixed.value(&a1, &boot)));
    assert!(marks.was_held(&a1, "rdy:bootstrap"));
}

/// Every file under `dir`, with its bytes.
fn tree_bytes(dir: &Path, out: &mut Vec<(PathBuf, Vec<u8>)>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            tree_bytes(&p, out);
        } else if let Ok(b) = std::fs::read(&p) {
            out.push((p, b));
        }
    }
}

fn holds(bytes: &[u8], needle: &[u8]) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle)
}

#[test]
fn r6205_counts_and_secrets_stay_out_of_dump_clone() {
    let (s, pa) = served_project();
    let marker = "agent:kfsecretmark";
    let t = format!("project:{}", pa.docs[1]);
    let tsrc = source("project", &pa, PROJECT_SETS, 1);
    let who = caller(marker, Some("m1"));
    // a delivery, then a reload with no value: a stored ruleset's miss in the project's file
    let mut c = McpClient::start_proxy(&s).raw();
    assert!(
        c.call(
            "rdy_session",
            json!({"actor": marker, "run": "m1", "role": "reader"})
        )
        .is_ok()
    );
    let first = c.call("rdy_instructions", json!({"load": [t]})).ok();
    let original = SessionValues::open(&s.dir.path().join(".rdy")).unwrap();
    let value = original.value(&who, &tsrc);
    assert_eq!(rows_of(&first, &t), with_line(&tsrc, &value));
    let again = c.call("rdy_instructions", json!({"load": [t]})).ok();
    assert!(warned(&again).contains(&reload(Miss::Lost, &t)), "{again}");
    drop(c);
    // each status request is the pace of the wait, and the deadline a hang guard
    let start = Instant::now();
    while !file_keys(s.dir.path()).contains(&t) {
        assert!(
            start.elapsed() < DEADLINE,
            "the count never reached the file"
        );
        status_rows(&s, marker);
    }
    let secret = std::fs::read(s.dir.path().join(".rdy/run").join(SECRET_NAME)).unwrap();
    assert_eq!(secret.len(), 32);
    let hex: String = secret.iter().map(|b| format!("{b:02x}")).collect();
    // what only the count file and the secret hold: the session's actor is the store's too,
    // since its session settings live there
    let banned: [(&str, &[u8]); 5] = [
        ("kungfu", b"kungfu"),
        ("a count row", b"not_loaded"),
        ("the secret", &secret),
        ("the secret in hex", hex.as_bytes()),
        ("a value", value.as_bytes()),
    ];

    // the store holds no count and no secret
    let mut files = vec![];
    tree_bytes(&s.dir.path().join(".rdy/store"), &mut files);
    assert!(!files.is_empty());
    for (path, b) in &files {
        for (what, n) in banned {
            assert!(!holds(b, n), "{what} in {}", path.display());
        }
    }
    // the dump holds neither; a load and a clone from it carry neither, and get a secret of
    // their own when they first deliver
    let scratch = short_tempdir();
    let file = scratch.path().join("p.rdydump");
    let o = s.rdy(&["dump", "--out", file.to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let dump = std::fs::read(&file).unwrap();
    for (what, n) in banned {
        assert!(!holds(&dump, n), "{what} in the dump");
    }
    s.stop();
    let env = s.env_pairs();
    let loaded = scratch.path().join("loaded");
    std::fs::create_dir(&loaded).unwrap();
    let out = human_command(
        &loaded,
        &env,
        &["--no-daemon", "load", file.to_str().unwrap()],
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let cloned = scratch.path().join("cloned");
    let out = human_command(
        scratch.path(),
        &env,
        &[
            "--no-daemon",
            "clone",
            file.to_str().unwrap(),
            cloned.to_str().unwrap(),
        ],
    )
    .output()
    .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for (what, dir) in [("load", &loaded), ("clone", &cloned)] {
        let run = dir.join(".rdy/run");
        assert!(
            !run.join(FILE_NAME).exists(),
            "{what} carried the count file"
        );
        assert!(!run.join(SECRET_NAME).exists(), "{what} carried the secret");
        let mut all = vec![];
        tree_bytes(&dir.join(".rdy"), &mut all);
        for (path, b) in &all {
            for (needle, n) in banned {
                assert!(!holds(b, n), "{what}: {needle} in {}", path.display());
            }
        }
        let theirs = SessionValues::open(&dir.join(".rdy")).unwrap();
        assert_ne!(theirs.value(&who, &tsrc), value, "{what}");
    }
}
