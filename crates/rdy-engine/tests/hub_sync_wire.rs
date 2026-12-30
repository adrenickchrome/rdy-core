//! scc8 (D-H0BZN, D-N8PR2, D-4XHPH): the sync wire's steps against rdyhub's frozen wire
//! fixtures. Fixture v1 covers discovery, state (the publish-upload form, no views), known (push
//! form) and put; fixture v2 adds state with named views, known's pull form, get, write and the
//! outcome lookup; fixture v3a adds the held write reply and the held outcomes; fixture v4 adds
//! the view write's cases; fixture v5 adds the dump step (D-7CDEQ) and the restore's writes.
//! Every test drives the real HTTPS wire against loopback TLS fixtures with
//! generated CAs; the exchange-level pins run the sync service over the fake hub of
//! `support/sync_env.rs`. Each fixture is a byte copy of the hub's file; its SHA-256 is pinned.
mod common;
#[path = "support/hub_tls.rs"]
mod hub_tls;
#[path = "support/sync_env.rs"]
mod sync_env;

use hub_tls::{Recorded, Reply, Server};
use rdy_engine::Engine;
use rdy_engine::hub_http::HttpHubTransport;
use rdy_engine::hub_publish_wire::{
    KNOWN_REPLY_BYTES, MAX_JSON_DEPTH, MAX_KNOWN_KEYS, ObjectPut, REPLY_BYTES, SYNC_MEDIA_TYPE,
    UploadContext,
};
use rdy_engine::hub_sync::{PullRequest, check_minimum};
use rdy_engine::hub_sync_wire::{
    DumpRequest, GateSettings, GetRequest, HttpSyncWire, HubRequest, KnownPull, LookupOutcome,
    MAX_STATE_VIEWS, PackReason, ProposeGate, SETTINGS_MEMBERS, SyncStateRequest, SyncWire,
    WRITE_REQUEST_BYTES, WriteFailure, WriteKind, WriteOutcome, WriteRequest as SyncWrite,
    WriteTag, decode_settings,
};
use rdy_engine::hub_types::{Origin, OriginFence, RequestClaim, Secret};
use rdy_engine::render_inputs::RenderInputs;
use rdy_engine::{
    E_BAD_INPUT, E_BAD_RECORD, E_LIMIT, E_STORE_FORMAT, E_UPSTREAM_ORIGIN, E_UPSTREAM_PROTOCOL,
    E_UPSTREAM_REFUSED, E_UPSTREAM_UNCERTAIN, RdyError, Session, SessionKind,
};
use rdy_model::{Hash, Role};
use rdy_store::kinds;
use rdy_store::object_refs::ObjectKey;
use rdy_store::sync_stream::{HISTORY_FORMAT, StreamPurpose};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpListener;
use std::sync::{Arc, OnceLock};

const ACCESS: &str = "rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf";
const FIXTURE: &[u8] = include_bytes!("../../rdy-qa/fixtures/sync/sync-client-wire-v1.json");
const FIXTURE_SHA256: &str = "528c089621be86f2e6ff5705366b18f0e8a803a7f562556385e6743b167a3cbd";
const FIXTURE_V2: &[u8] = include_bytes!("../../rdy-qa/fixtures/sync/sync-client-wire-v2.json");
const FIXTURE_V2_SHA256: &str = "0c4d2f19b16d9db61dcd4cb2431e55664766b1637633212e563a12472a1ef82e";
/// rdyhub's fixture v3a (d6c1bded): the held write reply and the held outcomes.
const FIXTURE_V3A: &[u8] = include_bytes!("../../rdy-qa/fixtures/sync/sync-client-wire-v3a.json");
const FIXTURE_V3A_SHA256: &str = "1c9411835e338c95fab56d51f6df9cafe7616a00a0eb296396ca15006e615b7b";
/// rdyhub's fixture v4 (d6c1bded): the view write's cases; its known pull reply gives the
/// pull cursor as `<cursor-with-repo-id>`.
const FIXTURE_V4: &[u8] = include_bytes!("../../rdy-qa/fixtures/sync/sync-client-wire-v4.json");
const FIXTURE_V4_SHA256: &str = "d8dad2c73da96c1672e2b2b8053a4ada0139b2e469f158c8a58050e39d51efa6";
const FIXTURE_V5: &[u8] = include_bytes!("../../rdy-qa/fixtures/sync/sync-client-wire-v5.json");
const FIXTURE_V5_SHA256: &str = "cddf08298930e2cb3479ff3d51834ba5b85462145fbad7aa76e844854ce361ac";
const PUSH: &str = "0123456789abcdefghjkmnpqrs";
const REPO_PATH: &str = "/acme/docs";

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

/// The fixture's claim: actor `agent:ana/claude`, run `run-ana`.
fn claim() -> RequestClaim {
    RequestClaim::from_session(&Session {
        actor: "agent:ana/claude".into(),
        run: Some("run-ana".into()),
        role: Role::Writer,
        kind: SessionKind::Agent,
    })
    .unwrap()
}

/// One sync wire to the install `install`, with `pinned` pinned and every server in `trusted`
/// trusted.
struct Hub {
    install: Origin,
    ca: std::path::PathBuf,
    wire: HttpSyncWire,
    _dir: tempfile::TempDir,
}

impl Hub {
    fn new(install: &Server, pinned: &[&Server], trusted: &[&Server]) -> Hub {
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        let pem: String = std::iter::once(install)
            .chain(trusted.iter().copied())
            .map(|s| s.ca_pem())
            .collect();
        std::fs::write(&ca, pem).unwrap();
        let origin = Origin::parse(install.origin()).unwrap();
        let pins: Vec<Origin> = pinned
            .iter()
            .map(|s| Origin::parse(s.origin()).unwrap())
            .collect();
        let fence = OriginFence::new(origin.clone(), pins).unwrap();
        Hub {
            install: origin,
            ca,
            wire: HttpSyncWire::new(HttpHubTransport::new(fence).unwrap()),
            _dir: dir,
        }
    }

    fn cx_with(&self, base: Option<String>) -> UploadContext {
        UploadContext {
            install: self.install.clone(),
            sync_base: base,
            ca_file: Some(self.ca.clone()),
            claim: claim(),
            bearer: Secret::new(ACCESS),
            zstd: false,
        }
    }

    fn cx(&self) -> UploadContext {
        self.cx_with(Some(format!("{}/sync{REPO_PATH}", self.install)))
    }
}

/// One call to `server` with `reply` queued: its result and the one request the hub read.
fn served<T: std::fmt::Debug>(
    server: &mut Server,
    reply: Reply,
    call: impl FnOnce() -> T,
) -> (T, Recorded) {
    let before = server.requests().len();
    server.reply(reply);
    server.accept_n(1);
    let r = call();
    let log = server.requests();
    assert_eq!(log.len(), before + 1, "one request per call: {r:?}");
    (r, log.last().unwrap().clone())
}

/// A call that must not connect at all.
fn unsent<T: std::fmt::Debug>(servers: &[&Server], call: impl FnOnce() -> T) -> T {
    let before: Vec<usize> = servers.iter().map(|s| s.accepted()).collect();
    let r = call();
    let after: Vec<usize> = servers.iter().map(|s| s.accepted()).collect();
    assert_eq!(before, after, "no connection: {r:?}");
    r
}

#[track_caller]
fn err<T: std::fmt::Debug>(r: Result<T, RdyError>) -> RdyError {
    match r {
        Err(e) => e,
        Ok(v) => panic!("expected an error, got {v:?}"),
    }
}

fn key(kind: u8, n: u8) -> ObjectKey {
    ObjectKey {
        kind,
        hash: Hash::of(&[n]),
    }
}

/// A state reply: the fixture's empty repo, with `members` replacing or adding members.
fn state_reply(members: Value) -> String {
    let mut v = json!({
        "artifact_bytes": 201326592, "artifact_files": 32000, "audience": null,
        "batch_bytes": 1073741824, "batch_records": 1000000, "canon": null, "features": [],
        "min_rdy": null, "profile": null, "quarantine_seconds": 3600, "rdy": "0.53.0",
        "repo_id": null, "stream_read": [4], "stream_write": [4]
    });
    for (k, m) in members.as_object().unwrap() {
        v[k] = m.clone();
    }
    v.to_string()
}

fn object_keys(v: &Value) -> BTreeSet<String> {
    v.as_object().unwrap().keys().cloned().collect()
}

fn fixture() -> Value {
    serde_json::from_slice(FIXTURE).unwrap()
}

/// The fixture's steps named `step`, in order.
fn steps(f: &Value, step: &str) -> Vec<Value> {
    f["steps"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|s| s["step"] == step)
        .cloned()
        .collect()
}

/// The fixture's reply of `s` as a reply of the TLS fixture.
fn reply_of(s: &Value) -> Reply {
    let r = &s["reply"];
    assert_eq!(r["content_type"], "application/json");
    Reply::json(r["status"].as_u64().unwrap() as u16, &r["body"].to_string())
}

/// The request matches the fixture's method and path with query, and carries each fixture
/// header with the token normalized as the fixture's `about` says.
#[track_caller]
fn matches_request(got: &Recorded, s: &Value) {
    let want = &s["request"];
    assert_eq!(got.method, want["method"].as_str().unwrap());
    assert_eq!(got.target, want["path"].as_str().unwrap());
    for (name, value) in want["headers"].as_object().unwrap() {
        let value = value.as_str().unwrap().replace("<token>", ACCESS);
        assert_eq!(got.header(name), Some(value.as_str()), "{name}");
    }
}

/// The error the hub's fixture refusal `s` becomes: its code, message and fix, with the request
/// id notice (and a busy hub's wait).
#[track_caller]
fn matches_refusal(e: &RdyError, s: &Value) {
    let body = &s["reply"]["body"];
    assert_eq!(e.code, body["code"].as_str().unwrap());
    assert_eq!(e.message, body["message"].as_str().unwrap());
    assert_eq!(e.fix, body["fix"].as_str().unwrap());
    let id = format!("hub request {}", body["request_id"].as_str().unwrap());
    assert!(e.issues.iter().any(|i| i.message == id), "{:?}", e.issues);
    // a busy hub's wait comes with it
    if let Some(n) = body["retry_after"].as_u64() {
        let wait = format!("retry after {n} seconds");
        assert!(e.issues.iter().any(|i| i.message == wait), "{:?}", e.issues);
    }
}

fn sha256(b: &[u8]) -> String {
    Sha256::digest(b)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn fixture_v2() -> Value {
    serde_json::from_slice(FIXTURE_V2).unwrap()
}

/// An object key in the fixture's form.
fn key_of(v: &Value) -> ObjectKey {
    serde_json::from_value(v.clone()).unwrap()
}

/// A write of the fixture's write body `b`, with this client's gate values in place of the
/// fixture's nulls (open question Q2: the client sends its effective gate values), and the
/// body's tags.
fn write_of(b: &Value) -> SyncWrite {
    let render_inputs: RenderInputs = serde_json::from_value(b["render_inputs"].clone()).unwrap();
    let tags = b["tags"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| {
            assert_eq!(t["disagreements"], json!([]), "{t}");
            WriteTag {
                name: t["name"].as_str().unwrap().into(),
                disagreements: vec![],
            }
        })
        .collect();
    SyncWrite {
        expected: (!b["expected"].is_null()).then(|| key_of(&b["expected"])),
        gate: Some(GateSettings {
            coverage_gate: "off".into(),
            coverage_target: 0,
            decisions_home: None,
            pack_digest: Hash::of(b"the test's pack"),
            propose: ProposeGate {
                cadence: "break".into(),
                changes: 1,
            },
        }),
        kind: WriteKind::Landings,
        push: b["push"].as_str().unwrap().into(),
        render_inputs: Some(render_inputs),
        tags,
        view: None,
    }
}

/// The fixture's first write body: a valid write the tests reuse.
fn a_write() -> SyncWrite {
    let f = fixture_v2();
    write_of(&f["steps"][10]["request"]["body"])
}

#[track_caller]
fn refused<T: std::fmt::Debug>(r: Result<T, WriteFailure>) -> RdyError {
    match r {
        Err(WriteFailure::Refused(e)) => *e,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A body that is `v` without its member `name`.
fn without(v: &Value, name: &str) -> Value {
    let mut v = v.clone();
    v.as_object_mut().unwrap().remove(name);
    v
}

/// A loopback install origin on a port made at run time; nothing connects to it.
fn install() -> &'static str {
    static ORIGIN: OnceLock<String> = OnceLock::new();
    ORIGIN.get_or_init(|| {
        let held = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        format!("https://127.0.0.1:{}", held.local_addr().unwrap().port())
    })
}

fn fake_env(landings: usize) -> sync_env::Env {
    sync_env::env_with(install(), "# person settings\n", Some("shared"), landings)
}

/// Fixture v2 (8a2): every step the client sends, its request against the fixture's (headers
/// as a subset, the token normalized; the client sends stream format 4 alone), and every reply
/// the client decodes. The hub's refusals map as publish maps them, and `E_HUB_SHARE_OFF`, in
/// no table, is `E_UPSTREAM_REFUSED` with the code and the hub's message and fix (D-VYRZC). The
/// settings steps are a URL clone's settings read.
fn fixture_v2_steps() {
    assert_eq!(sha256(FIXTURE_V2), FIXTURE_V2_SHA256);
    let f = fixture_v2();
    assert_eq!(f["fixture"], "sync-client-wire");
    assert_eq!(f["version"], 2);
    assert_eq!(f["media_type"], SYNC_MEDIA_TYPE);
    let st: Vec<Value> = f["steps"].as_array().unwrap().clone();
    assert_eq!(st.len(), 35);
    let named: Vec<&str> = st.iter().map(|s| s["step"].as_str().unwrap()).collect();
    assert_eq!(
        named,
        [
            "discovery",
            "discovery",
            "state",
            "state",
            "state",
            "settings",
            "put",
            "write",
            "put",
            "known",
            "write",
            "outcome",
            "settings",
            "state",
            "known",
            "known",
            "get",
            "get",
            "write",
            "settings",
            "write",
            "outcome",
            "write",
            "write",
            "write",
            "outcome",
            "outcome",
            "outcome",
            "outcome",
            "write",
            "outcome",
            "write",
            "write",
            "write",
            "write"
        ]
    );
    // the cases the hub does not serve yet: six, each with its step, design and reason; the
    // client pins none of them here (rdyhub d84d2d96 serves the tag cases). Fixture v3a serves
    // the two held cases (scc8_wire_fixture_v3a_held_write_and_outcome)
    let not_served = f["not_served"].as_array().unwrap();
    let skipped: Vec<(&str, &str)> = not_served
        .iter()
        .map(|n| (n["step"].as_str().unwrap(), n["case"].as_str().unwrap()))
        .collect();
    assert_eq!(
        skipped.iter().map(|(s, _)| *s).collect::<Vec<_>>(),
        ["dump", "state", "write", "write", "write", "outcome"]
    );
    for n in not_served {
        for m in ["case", "design", "reason"] {
            assert!(!n[m].as_str().unwrap().is_empty(), "{n}");
        }
    }
    // the settings steps (5, 12, 19), a URL clone's settings read, are pinned below with every
    // other step
    let settings: Vec<usize> = (0..st.len()).filter(|i| named[*i] == "settings").collect();
    assert_eq!(settings, [5, 12, 19]);

    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let origin = s.origin().to_string();

    // discovery (0, 1)
    let cx = hub.cx_with(None);
    let path = |x: &Value| format!("{origin}{}", x["request"]["path"].as_str().unwrap());
    let (r, req) = served(&mut s, reply_of(&st[0]), || {
        hub.wire.discovery(&cx, &path(&st[0]))
    });
    matches_request(&req, &st[0]);
    let d = r.unwrap();
    assert_eq!(d.sync_base, format!("{origin}/sync{REPO_PATH}"));
    let (r, _) = served(&mut s, reply_of(&st[1]), || {
        hub.wire.discovery(&cx, &path(&st[1]))
    });
    matches_refusal(&err(r), &st[1]);

    // state (2, 3, 13; 4 decoded through the mock)
    let cx = hub.cx_with(Some(d.sync_base.clone()));
    let plain = SyncStateRequest::new(&cx.claim);
    let (r, req) = served(&mut s, reply_of(&st[2]), || hub.wire.state(&cx, &plain));
    matches_request(&req, &st[2]);
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    let want = &st[2]["request"]["body"];
    assert_eq!(object_keys(&sent), object_keys(want));
    for m in ["actor", "run", "site"] {
        assert_eq!(sent[m], want[m], "{m}");
    }
    // the client's formats are a subset of the fixture client's
    for m in ["stream_read", "stream_write"] {
        assert_eq!(sent[m], json!([HISTORY_FORMAT]));
        assert!(want[m].as_array().unwrap().contains(&json!(HISTORY_FORMAT)));
    }
    let state = r.unwrap();
    assert_eq!(
        (state.canon, state.min_rdy.as_deref()),
        (None, Some("0.59.0"))
    );
    assert!(state.repo_id.is_some());
    assert!(state.views.is_empty());
    let (r, _) = served(&mut s, reply_of(&st[3]), || hub.wire.state(&cx, &plain));
    matches_refusal(&err(r), &st[3]);
    let two = SyncStateRequest::new(&cx.claim).with_views(&["main".into(), "drafts".into()]);
    let (r, req) = served(&mut s, reply_of(&st[13]), || hub.wire.state(&cx, &two));
    matches_request(&req, &st[13]);
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(object_keys(&sent), object_keys(&st[13]["request"]["body"]));
    assert_eq!(sent["views"], st[13]["request"]["body"]["views"]);
    let state = r.unwrap();
    let seed = key_of(&st[13]["reply"]["body"]["canon"]);
    assert_eq!(state.canon, Some(seed.hash));
    assert_eq!(
        state
            .views
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>(),
        ["main", "drafts"]
    );
    assert!(
        state
            .views
            .iter()
            .all(|v| v.head.is_none() && v.root.is_none())
    );
    assert!(state.hub_views().is_empty());
    // 4: 257 names never leave; the hub's refusal of them maps as given
    let many: Vec<String> = (0..=MAX_STATE_VIEWS).map(|i| format!("v{i}")).collect();
    assert_eq!(
        many.len(),
        st[4]["request"]["body"]["views"].as_array().unwrap().len()
    );
    let over = SyncStateRequest::new(&cx.claim).with_views(&many);
    assert_eq!(
        err(unsent(&[&s], || hub.wire.state(&cx, &over))).code,
        E_LIMIT
    );
    let (r, _) = served(&mut s, reply_of(&st[4]), || hub.wire.state(&cx, &two));
    matches_refusal(&err(r), &st[4]);

    // put (6, 8): one binary batch under the push id in the query
    for i in [6, 8] {
        let put = &st[i];
        let p = put["request"]["path"].as_str().unwrap();
        let push = p.rsplit_once("push=").unwrap().1;
        let len = put["request"]["body"]["bytes"].as_u64().unwrap();
        let batch = vec![0u8; len as usize];
        let (r, req) = served(&mut s, reply_of(put), || {
            hub.wire.put(&cx, push, &mut &batch[..], len)
        });
        matches_request(&req, put);
        assert_eq!(req.body.len() as u64, len);
        let rep = &put["reply"]["body"];
        assert_eq!(
            r.unwrap(),
            ObjectPut {
                records: rep["records"].as_u64().unwrap(),
                bytes: rep["bytes"].as_u64().unwrap()
            }
        );
    }

    // known, push form (9)
    let k = &st[9];
    let keys: Vec<ObjectKey> = k["request"]["body"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(key_of)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let push = k["request"]["body"]["push"].as_str().unwrap();
    let (r, req) = served(&mut s, reply_of(k), || hub.wire.known(&cx, push, &keys));
    matches_request(&req, k);
    let missing: Vec<ObjectKey> = k["reply"]["body"]["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(key_of)
        .collect();
    assert_eq!(r.unwrap(), missing);

    // known, pull form (14, 15): the request is the fixture's; the page keeps the hub's order
    let pull_of = |b: &Value| KnownPull {
        cursor: None,
        after: (!b["after"].is_null()).then(|| key_of(&b["after"])),
        base: (!b["base"].is_null()).then(|| key_of(&b["base"])),
        purpose: StreamPurpose::CanonHistory,
        root: key_of(&b["root"]),
    };
    let k = &st[14];
    let pull = pull_of(&k["request"]["body"]);
    let (r, req) = served(&mut s, reply_of(k), || hub.wire.known_pull(&cx, &pull));
    matches_request(&req, k);
    assert_eq!(
        serde_json::from_slice::<Value>(&req.body).unwrap(),
        k["request"]["body"]
    );
    let page = r.unwrap();
    let listed = k["reply"]["body"]["keys"].as_array().unwrap();
    // each listed key also gives its record's size, which the page keeps beside the keys
    let order: Vec<ObjectKey> = listed
        .iter()
        .map(|k| key_of(&without(k, "bytes")))
        .collect();
    let sizes: BTreeMap<ObjectKey, u64> = order
        .iter()
        .zip(listed)
        .map(|(key, k)| (*key, k["bytes"].as_u64().unwrap()))
        .collect();
    assert_eq!(page.bytes, sizes);
    let mut sorted = order.clone();
    sorted.sort();
    assert_ne!(order, sorted, "the fixture's page is in export order");
    // the page gives the hub's pull cursor as it came (D-F1GAV)
    let cursor = k["reply"]["body"]["cursor"].as_str().unwrap();
    assert_eq!(page.cursor.as_deref(), Some(cursor));
    assert_eq!((page.keys, page.next), (order.clone(), None));
    let (r, _) = served(&mut s, reply_of(&st[15]), || {
        hub.wire
            .known_pull(&cx, &pull_of(&st[15]["request"]["body"]))
    });
    matches_refusal(&err(r), &st[15]);

    // get (16, 17): the request is the fixture's; the reply streams to the sink
    let g = &st[16];
    let b = &g["request"]["body"];
    let get_of = |b: &Value| GetRequest {
        cursor: None,
        keys: b["keys"].as_array().unwrap().iter().map(key_of).collect(),
        purpose: StreamPurpose::CanonHistory,
        root: key_of(&b["root"]),
    };
    let len = g["reply"]["body"]["bytes"].as_u64().unwrap();
    let batch = vec![7u8; len as usize];
    let reply = Reply::with_headers(
        200,
        &[
            "content-type: application/octet-stream".into(),
            format!("content-length: {len}"),
            "connection: close".into(),
        ],
        &batch,
    );
    let mut sink = Vec::new();
    let (r, req) = served(&mut s, reply, || {
        hub.wire.get(&cx, &get_of(b), &mut sink, len)
    });
    matches_request(&req, g);
    assert_eq!(serde_json::from_slice::<Value>(&req.body).unwrap(), *b);
    assert_eq!(r.unwrap(), len);
    assert_eq!(sink, batch);
    let (r, _) = served(&mut s, reply_of(&st[17]), || {
        hub.wire.get(
            &cx,
            &get_of(&st[17]["request"]["body"]),
            &mut Vec::new(),
            len,
        )
    });
    matches_refusal(&err(r), &st[17]);

    // write (10, 18): the fixture's body but the gate's values; the gate's members as given
    for i in [10, 18] {
        let w = &st[i];
        let b = &w["request"]["body"];
        let (r, req) = served(&mut s, reply_of(w), || hub.wire.write(&cx, &write_of(b)));
        matches_request(&req, w);
        let sent: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(without(&sent, "gate"), without(b, "gate"), "step {i}");
        assert_eq!(object_keys(&sent["gate"]), object_keys(&b["gate"]));
        assert_eq!(
            object_keys(&sent["gate"]["propose"]),
            BTreeSet::from(["cadence".into(), "changes".into()])
        );
        let rep = &w["reply"]["body"];
        let got = r.unwrap();
        assert_eq!(
            (got.outcome, got.tip, got.request, got.min_rdy_raised),
            (
                WriteOutcome::Taken,
                Some(key_of(&rep["tip"])),
                None,
                rep["min_rdy_raised"].as_bool().unwrap()
            )
        );
    }
    // the hub's refusals of a write (7, 20, 23): its words and request id
    for i in [7, 20, 23] {
        let e = refused(served(&mut s, reply_of(&st[i]), || hub.wire.write(&cx, &a_write())).0);
        matches_refusal(&e, &st[i]);
    }
    // 22 and 24: the client never sends such a write (inputs 33 deep do not form its render
    // inputs; a landings write with no gate is refused before sending); their replies decode as
    // given
    assert!(
        serde_json::from_value::<RenderInputs>(st[22]["request"]["body"]["render_inputs"].clone())
            .is_err()
    );
    let mut no_gate = a_write();
    no_gate.gate = None;
    match unsent(&[&s], || hub.wire.write(&cx, &no_gate)) {
        Err(WriteFailure::NotSent(e)) => assert_eq!(e.code, E_BAD_INPUT),
        other => panic!("{other:?}"),
    }
    for i in [22, 24] {
        let e = refused(served(&mut s, reply_of(&st[i]), || hub.wire.write(&cx, &a_write())).0);
        matches_refusal(&e, &st[i]);
    }
    // the pushed-tag writes (29, 31, 32; rdyhub d84d2d96), each in its own hub repo: taken,
    // the body the fixture's but the gate's values, every carried tag named once with no
    // disagreements (32 names v1.0.0, which the hub holds at that landing, and is taken)
    for (i, repo) in [(29, "docs"), (31, "fresh"), (32, "kept")] {
        let w = &st[i];
        let b = &w["request"]["body"];
        let tags: Vec<&str> = b["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(!tags.is_empty(), "step {i}");
        assert!(
            tags.windows(2).all(|w| w[0] < w[1]),
            "step {i}: once each, by name"
        );
        let rcx = hub.cx_with(Some(format!("{origin}/sync/acme/{repo}")));
        let (r, req) = served(&mut s, reply_of(w), || hub.wire.write(&rcx, &write_of(b)));
        matches_request(&req, w);
        let sent: Value = serde_json::from_slice(&req.body).unwrap();
        assert_eq!(without(&sent, "gate"), without(b, "gate"), "step {i}");
        let rep = &w["reply"]["body"];
        let got = r.unwrap();
        assert_eq!(
            (got.outcome, got.tip, got.request, got.min_rdy_raised),
            (
                WriteOutcome::Taken,
                Some(key_of(&rep["tip"])),
                None,
                rep["min_rdy_raised"].as_bool().unwrap()
            ),
            "step {i}"
        );
    }
    // 33: E_HUB_TAG_TAKEN keeps the hub's words and request id (the exchange gives it core's
    // code E_TAG_EXISTS)
    let press = hub.cx_with(Some(format!("{origin}/sync/acme/press")));
    let w = &st[33];
    let (r, req) = served(&mut s, reply_of(w), || {
        hub.wire.write(&press, &write_of(&w["request"]["body"]))
    });
    matches_request(&req, w);
    let e = refused(r);
    matches_refusal(&e, w);
    assert_eq!(e.code, "E_HUB_TAG_TAKEN");

    // 34: E_HUB_SHARE_OFF is in no table: core's code with the hub's code and words
    let e = refused(
        served(&mut s, reply_of(&st[34]), || {
            hub.wire.write(&cx, &a_write())
        })
        .0,
    );
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_UPSTREAM_REFUSED,
            "the hub refused the request with E_HUB_SHARE_OFF: \
             RdyHub does not offer Share",
            "ask RdyHub Support about Share"
        )
    );

    // outcome (11, 21, 25, 28, 30; refusals 26, 27)
    let tagged = key_of(&st[30]["reply"]["body"]["tip"]);
    for (i, want) in [
        (11, LookupOutcome::Taken { tip: seed }),
        (30, LookupOutcome::Taken { tip: tagged }),
        (
            21,
            LookupOutcome::Refused {
                code: "E_HUB_BEHIND".into(),
            },
        ),
        (25, LookupOutcome::Unknown),
        (
            28,
            LookupOutcome::Refused {
                code: "E_HUB_BUSY".into(),
            },
        ),
    ] {
        let o = &st[i];
        let push = o["request"]["body"]["push"].as_str().unwrap();
        let (r, req) = served(&mut s, reply_of(o), || hub.wire.outcome(&cx, push));
        matches_request(&req, o);
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap(),
            o["request"]["body"]
        );
        let got = r.unwrap();
        assert_eq!(got.outcome, want, "step {i}");
        assert_eq!(got.kind.as_deref(), o["reply"]["body"]["kind"].as_str());
        assert_eq!((got.view, got.request_state), (None, None));
    }
    for i in [26, 27] {
        let push = st[i]["request"]["body"]["push"].as_str().unwrap();
        let (r, _) = served(&mut s, reply_of(&st[i]), || hub.wire.outcome(&cx, push));
        matches_refusal(&err(r), &st[i]);
    }

    // settings (5, 12, 19): POST <sync base>/settings with {}; the hub's own members read, the
    // captured members kept whole as the hub gave them
    let cases: Vec<&str> = settings
        .iter()
        .map(|i| st[*i]["case"].as_str().unwrap().split(':').next().unwrap())
        .collect();
    assert_eq!(cases, ["none", "mismatch", "pack"]);
    for i in settings {
        let step = &st[i];
        let (r, req) = served(&mut s, reply_of(step), || hub.wire.settings(&cx));
        matches_request(&req, step);
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap(),
            json!({})
        );
        let rep = &step["reply"]["body"];
        let got = r.unwrap();
        let version = rep["rdy"]
            .as_str()
            .map(|v| semver::Version::parse(v).unwrap());
        assert_eq!(got.rdy, version, "step {i}");
        let reason = match rep["pack_reason"].as_str() {
            None => None,
            Some("none") => Some(PackReason::None),
            Some("mismatch") => Some(PackReason::Mismatch),
            Some(other) => panic!("step {i}: {other}"),
        };
        assert_eq!(got.pack_reason, reason, "step {i}");
        for (m, k) in [
            ("gate_source", got.gate_source),
            ("render_source", got.render_source),
        ] {
            assert_eq!(
                k,
                (!rep[m].is_null()).then(|| key_of(&rep[m])),
                "step {i} {m}"
            );
        }
        for m in SETTINGS_MEMBERS {
            assert_eq!(
                got.member(m),
                (!rep[m].is_null()).then_some(&rep[m]),
                "step {i} {m}"
            );
        }
        // every member the fixture names is read: the hub's own, rdy, and the captured ones
        let mut known: BTreeSet<String> = SETTINGS_MEMBERS.iter().map(|m| m.to_string()).collect();
        known.extend(["gate_source", "pack_reason", "rdy", "render_source"].map(String::from));
        assert_eq!(object_keys(rep), known, "step {i}");
    }
    // the cases: none holds no member; mismatch holds the gate and title but no pack; pack holds
    // the pack in full with no reason
    assert!(
        SETTINGS_MEMBERS
            .iter()
            .all(|m| st[5]["reply"]["body"][m].is_null())
    );
    assert!(st[12]["reply"]["body"]["pack"].is_null());
    assert!(st[12]["reply"]["body"]["coverage_gate"].is_string());
    assert!(st[19]["reply"]["body"]["pack"].is_object());
    assert!(st[19]["reply"]["body"]["pack_reason"].is_null());
    // a reply outside the form is a protocol failure
    let token = Secret::new(ACCESS);
    let base = st[5]["reply"]["body"].clone();
    let with = |m: &str, v: Value| {
        let mut b = base.clone();
        b[m] = v;
        b.to_string().into_bytes()
    };
    for bad in [
        with("pack_reason", json!("other")),
        with("pack", json!({})),
        with("rdy", json!("not a version")),
        with("rdy", json!(53)),
        with(
            "gate_source",
            json!({"hash": Hash::of(b"g").to_string(), "kind": 13}),
        ),
        b"[]".to_vec(),
    ] {
        assert_eq!(
            decode_settings(&bad, &token).unwrap_err().code,
            E_UPSTREAM_PROTOCOL
        );
    }
    let mut big = base.clone();
    big["description"] = json!("d".repeat(KNOWN_REPLY_BYTES));
    assert_eq!(
        decode_settings(big.to_string().as_bytes(), &token)
            .unwrap_err()
            .code,
        E_UPSTREAM_PROTOCOL
    );
    // a member this client does not know is left out
    let mut more = base.clone();
    more["added"] = json!({"x": 1});
    assert_eq!(
        decode_settings(more.to_string().as_bytes(), &token).unwrap(),
        decode_settings(base.to_string().as_bytes(), &token).unwrap()
    );
    assert_eq!(s.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------------------------

/// The four v1 steps against rdyhub's frozen fixture: discovery (both cases), state in the
/// publish-upload form (both cases), known in the push form (both cases) and put. The client's
/// requests carry the fixture's method, path, query, headers and member names; it decodes each
/// reply. Then fixture v2's steps (8a2): state with views, the pull form of known, get, write
/// and the outcome lookup, with its list of the cases the hub does not serve yet.
#[test]
fn scc8_wire_fixture_matches_state_known_get_put_write() {
    // v1 stays pinned beside v2
    assert_eq!(sha256(FIXTURE), FIXTURE_SHA256);
    let f = fixture();
    assert_eq!(f["fixture"], "sync-client-wire");
    assert_eq!(f["version"], 1);
    assert_eq!(f["media_type"], SYNC_MEDIA_TYPE);
    let served_steps: BTreeSet<&str> = f["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["step"].as_str().unwrap())
        .collect();
    assert_eq!(
        served_steps,
        BTreeSet::from(["discovery", "known", "put", "state"])
    );

    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let origin = s.origin().to_string();

    // discovery: a readable repo, then a missing one
    let [found, missing] = <[Value; 2]>::try_from(steps(&f, "discovery")).unwrap();
    let cx = hub.cx_with(None);
    let path = |st: &Value| format!("{origin}{}", st["request"]["path"].as_str().unwrap());
    let (r, req) = served(&mut s, reply_of(&found), || {
        hub.wire.discovery(&cx, &path(&found))
    });
    matches_request(&req, &found);
    assert!(req.body.is_empty());
    let d = r.unwrap();
    assert_eq!(d.sync_base, format!("{origin}/sync{REPO_PATH}"));
    assert_eq!(d.protocols, [1]);
    let (r, req) = served(&mut s, reply_of(&missing), || {
        hub.wire.discovery(&cx, &path(&missing))
    });
    matches_request(&req, &missing);
    matches_refusal(&err(r), &missing);

    // state: the publish-upload form, no views
    let cx = hub.cx_with(Some(d.sync_base.clone()));
    let request = SyncStateRequest::new(&cx.claim);
    let [empty, too_old] = <[Value; 2]>::try_from(steps(&f, "state")).unwrap();
    let (r, req) = served(&mut s, reply_of(&empty), || hub.wire.state(&cx, &request));
    matches_request(&req, &empty);
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    let want = &empty["request"]["body"];
    assert_eq!(object_keys(&sent), object_keys(want));
    assert_eq!(sent["actor"], want["actor"]);
    assert_eq!(sent["run"], want["run"]);
    assert_eq!(sent["site"], Value::Null);
    // the client's own values: this rdy and Plan A's format 4 (fixture v2 settles them)
    assert_eq!(sent["rdy"], rdy_engine::formats::formats().rdy);
    assert_eq!(sent["stream_read"], json!([HISTORY_FORMAT]));
    assert_eq!(sent["stream_write"], json!([HISTORY_FORMAT]));
    let st = r.unwrap();
    assert_eq!(
        (st.canon, st.repo_id, st.min_rdy.clone()),
        (None, None, None)
    );
    assert_eq!(st.quarantine_seconds, 86400);
    assert_eq!(
        (st.batch_bytes, st.batch_records),
        (1_073_741_824, 1_000_000)
    );
    assert_eq!(st.stream_read, [2]);
    let (r, req) = served(&mut s, reply_of(&too_old), || hub.wire.state(&cx, &request));
    matches_request(&req, &too_old);
    matches_refusal(&err(r), &too_old);

    // known, push form: the client sends its keys sorted and unique
    let [ok, bad] = <[Value; 2]>::try_from(steps(&f, "known")).unwrap();
    let want = &ok["request"]["body"];
    let keys: Vec<ObjectKey> = want["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| ObjectKey {
            kind: k["kind"].as_u64().unwrap() as u8,
            hash: k["hash"].as_str().unwrap().parse().unwrap(),
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let push = want["push"].as_str().unwrap();
    let (r, req) = served(&mut s, reply_of(&ok), || hub.wire.known(&cx, push, &keys));
    matches_request(&req, &ok);
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(object_keys(&sent), object_keys(want));
    assert_eq!(sent["push"], want["push"]);
    for k in sent["keys"].as_array().unwrap() {
        assert_eq!(
            object_keys(k),
            BTreeSet::from(["hash".into(), "kind".into()])
        );
    }
    assert_eq!(r.unwrap(), keys);
    // a push id of the wrong form: the client refuses it before sending, in the hub's words
    let bad_push = bad["request"]["body"]["push"].as_str().unwrap();
    let e = err(unsent(&[&s], || hub.wire.known(&cx, bad_push, &[])));
    let body = &bad["reply"]["body"];
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_BAD_INPUT,
            body["message"].as_str().unwrap(),
            body["fix"].as_str().unwrap()
        )
    );
    // the hub's refusal itself maps as the fixture gives it
    let (r, _) = served(&mut s, reply_of(&bad), || hub.wire.known(&cx, PUSH, &keys));
    matches_refusal(&err(r), &bad);

    // put: one binary batch under the push id
    let [put] = <[Value; 1]>::try_from(steps(&f, "put")).unwrap();
    let len = put["request"]["body"]["bytes"].as_u64().unwrap();
    let batch = vec![0u8; len as usize];
    let (r, req) = served(&mut s, reply_of(&put), || {
        hub.wire.put(&cx, PUSH, &mut &batch[..], len)
    });
    matches_request(&req, &put);
    assert_eq!(req.body.len() as u64, len);
    assert_eq!(
        r.unwrap(),
        ObjectPut {
            records: 10,
            bytes: 3555
        }
    );
    assert_eq!(s.finish(), 0);

    fixture_v2_steps();
}

/// D-H0BZN, D-5Y8Y1: no request leaves before discovery passes the origin fence, and every
/// later request (state, both known forms, put, get, write and outcome) goes to the fenced sync
/// base only.
#[test]
fn scc8_discovery_fence_precedes_every_request() {
    let mut a = Server::start();
    let pinned = Server::start();
    let other = Server::start();
    let hub = Hub::new(&a, &[&pinned], &[&pinned, &other]);
    let cx = hub.cx_with(None);

    // a remote on an unpinned origin: refused before any connection
    let e = err(unsent(&[&a, &other], || {
        hub.wire
            .discovery(&cx, &format!("{}{REPO_PATH}", other.origin()))
    }));
    assert_eq!(e.code, E_UPSTREAM_ORIGIN);

    // a sync base on an unpinned origin: refused, and that origin sees nothing
    let reply = format!(
        r#"{{"sync_base":"{}/sync","protocols":[1]}}"#,
        other.origin()
    );
    let at_a = format!("{}{REPO_PATH}", a.origin());
    let (r, _) = served(&mut a, Reply::json(200, &reply), || {
        hub.wire.discovery(&cx, &at_a)
    });
    assert_eq!(err(r).code, E_UPSTREAM_ORIGIN);
    assert_eq!(other.accepted(), 0);

    // no discovered sync base: state, known and put refuse before connecting
    let request = SyncStateRequest::new(&cx.claim);
    let servers = [&a, &pinned, &other];
    err(unsent(&servers, || hub.wire.state(&cx, &request)));
    err(unsent(&servers, || hub.wire.known(&cx, PUSH, &[key(1, 1)])));
    err(unsent(&servers, || {
        hub.wire.put(&cx, PUSH, &mut &b"x"[..], 1)
    }));
    // v2: the pull form, get, write and outcome too
    let root = key(kinds::LANDING, 1);
    let pull = KnownPull {
        cursor: None,
        after: None,
        base: None,
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    let get = GetRequest {
        cursor: None,
        keys: vec![key(1, 1)],
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    let write = a_write();
    err(unsent(&servers, || hub.wire.known_pull(&cx, &pull)));
    err(unsent(&servers, || {
        hub.wire.get(&cx, &get, &mut Vec::new(), 1 << 20)
    }));
    assert!(matches!(
        unsent(&servers, || hub.wire.write(&cx, &write)),
        Err(WriteFailure::NotSent(_))
    ));
    err(unsent(&servers, || hub.wire.outcome(&cx, PUSH)));

    // a sync base outside the fence that skipped discovery: refused before connecting
    let stray = hub.cx_with(Some(format!("{}/sync", other.origin())));
    let e = err(unsent(&servers, || hub.wire.state(&stray, &request)));
    assert_eq!(e.code, E_UPSTREAM_ORIGIN);
    let e = err(unsent(&servers, || {
        hub.wire.put(&stray, PUSH, &mut &b"x"[..], 1)
    }));
    assert_eq!(e.code, E_UPSTREAM_ORIGIN);
    for e in [
        err(unsent(&servers, || hub.wire.known_pull(&stray, &pull))),
        err(unsent(&servers, || {
            hub.wire.get(&stray, &get, &mut Vec::new(), 1 << 20)
        })),
        err(unsent(&servers, || hub.wire.outcome(&stray, PUSH))),
        match unsent(&servers, || hub.wire.write(&stray, &write)) {
            Err(WriteFailure::NotSent(e)) => *e,
            other => panic!("{other:?}"),
        },
    ] {
        assert_eq!(e.code, E_UPSTREAM_ORIGIN);
    }
    assert_eq!(a.finish(), 0);
}

/// D-N8PR2: discovery, state, both known forms, put, write and outcome replies ignore unknown
/// members, and a token in any key or string, ignored member or not, discards the reply (a
/// write's reply so discarded is uncertain).
#[test]
fn scc8_additive_replies_scan_hidden_tokens() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let base_cx = hub.cx_with(None);
    let cx = hub.cx();
    let request = SyncStateRequest::new(&cx.claim);
    let remote = format!("{}{REPO_PATH}", s.origin());
    let keys = [key(1, 1), key(1, 2)];
    let missing = format!(r#"{{"hash":"{}","kind":1}}"#, key(1, 2).hash);
    let replies = |extra: &str| {
        [
            format!(r#"{{"sync_base":"/sync{REPO_PATH}","protocols":[1]{extra}}}"#),
            {
                let mut v: Value = serde_json::from_str(&state_reply(json!({}))).unwrap();
                let added: Value = serde_json::from_str(&format!("{{\"_\":0{extra}}}")).unwrap();
                for (k, m) in added.as_object().unwrap() {
                    v[k] = m.clone();
                }
                v.to_string()
            },
            format!(r#"{{"missing":[{missing}]{extra}}}"#),
            format!(r#"{{"records":1,"bytes":1{extra}}}"#),
        ]
    };
    let run = |s: &mut Server, bodies: [String; 4]| -> Vec<Result<(), RdyError>> {
        let [d, st, k, p] = bodies;
        vec![
            served(s, Reply::json(200, &d), || {
                hub.wire.discovery(&base_cx, &remote).map(|_| ())
            })
            .0,
            served(s, Reply::json(200, &st), || {
                hub.wire.state(&cx, &request).map(|_| ())
            })
            .0,
            served(s, Reply::json(200, &k), || {
                hub.wire.known(&cx, PUSH, &keys).map(|_| ())
            })
            .0,
            served(s, Reply::json(200, &p), || {
                hub.wire.put(&cx, PUSH, &mut &b"x"[..], 1).map(|_| ())
            })
            .0,
        ]
    };
    // unknown members, deep and wide: ignored
    for r in run(
        &mut s,
        replies(r#","later":{"nested":[1,"text",{"k":null}]},"flag":true"#),
    ) {
        r.unwrap();
    }
    // the bearer or a token prefix in an ignored member's string, or as a key
    for extra in [
        format!(r#","note":"{ACCESS}""#),
        r#","note":{"deep":["rdyh_r_x"]}"#.to_string(),
        r#","rdyh_a_key":1"#.to_string(),
        r#","note":"rdyh_a_escaped""#.to_string(),
    ] {
        let got = run(&mut s, replies(&extra));
        let codes: Vec<&str> = got.iter().map(|r| err(r.clone()).code).collect();
        assert_eq!(
            codes,
            [
                E_UPSTREAM_PROTOCOL,
                E_UPSTREAM_PROTOCOL,
                E_UPSTREAM_PROTOCOL,
                E_UPSTREAM_UNCERTAIN
            ],
            "{extra}"
        );
    }

    // v2: the pull form's page, the write reply and the outcome reply
    let root = key(kinds::LANDING, 1);
    let pull = KnownPull {
        cursor: None,
        after: None,
        base: None,
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    let write = a_write();
    let v2 = |extra: &str| {
        [
            format!(r#"{{"keys":[],"next":null{extra}}}"#),
            format!(
                r#"{{"min_rdy_raised":false,"outcome":"taken","request":null,"tip":{{"hash":"{}","kind":4}}{extra}}}"#,
                root.hash
            ),
            format!(
                r#"{{"code":null,"kind":null,"outcome":"unknown","request":null,"request_state":null,"tip":null,"view":null{extra}}}"#
            ),
        ]
    };
    let run2 = |s: &mut Server, bodies: [String; 3]| -> Vec<Option<&'static str>> {
        let [k, w, o] = bodies;
        vec![
            served(s, Reply::json(200, &k), || hub.wire.known_pull(&cx, &pull))
                .0
                .err()
                .map(|e| e.code),
            match served(s, Reply::json(200, &w), || hub.wire.write(&cx, &write)).0 {
                Ok(_) => None,
                Err(WriteFailure::Uncertain) => Some(E_UPSTREAM_UNCERTAIN),
                Err(other) => panic!("{other:?}"),
            },
            served(s, Reply::json(200, &o), || hub.wire.outcome(&cx, PUSH))
                .0
                .err()
                .map(|e| e.code),
        ]
    };
    assert_eq!(
        run2(
            &mut s,
            v2(r#","later":{"nested":[1,"text",{"k":null}]},"flag":true"#)
        ),
        [None, None, None]
    );
    for extra in [
        format!(r#","note":"{ACCESS}""#),
        r#","note":{"deep":["rdyh_r_x"]}"#.to_string(),
        r#","rdyh_a_key":1"#.to_string(),
    ] {
        assert_eq!(
            run2(&mut s, v2(&extra)),
            [
                Some(E_UPSTREAM_PROTOCOL),
                Some(E_UPSTREAM_UNCERTAIN),
                Some(E_UPSTREAM_PROTOCOL)
            ],
            "{extra}"
        );
    }
    assert_eq!(s.finish(), 0);
}

/// D-4XHPH: a state `min_rdy` above this rdy stops the exchange, push or pull, before any known,
/// put, known pull or get request; the feature check reads the real feature registry, not an
/// empty list.
#[test]
fn scc8_minimum_stops_before_transfer() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let request = SyncStateRequest::new(&cx.claim);
    let (r, _) = served(
        &mut s,
        Reply::json(200, &state_reply(json!({"min_rdy": "999.0.0"}))),
        || hub.wire.state(&cx, &request),
    );
    let st = r.unwrap();
    let e = err(check_minimum(&st, "acme/docs"));
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_STORE_FORMAT,
            "hub repo acme/docs needs rdy 999.0.0",
            "update rdy to 999.0.0 or later"
        )
    );
    // this rdy, and an older one, pass
    let mut st = st;
    st.min_rdy = Some(rdy_engine::formats::formats().rdy);
    check_minimum(&st, "acme/docs").unwrap();
    st.min_rdy = Some("0.1.0".into());
    check_minimum(&st, "acme/docs").unwrap();
    st.min_rdy = None;
    check_minimum(&st, "acme/docs").unwrap();

    // every registered feature is known, whatever its class; an unknown incompatible one is not
    let registered: Vec<String> = rdy_store::format::registered_features()
        .into_iter()
        .map(|f| f.name.to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert!(!registered.is_empty());
    let features: Vec<Value> = registered
        .iter()
        .map(|n| json!({"name": n, "class": "incompatible"}))
        .collect();
    let (r, _) = served(
        &mut s,
        Reply::json(200, &state_reply(json!({"features": features}))),
        || hub.wire.state(&cx, &request),
    );
    assert_eq!(r.unwrap().features.len(), registered.len());
    let (r, _) = served(
        &mut s,
        Reply::json(
            200,
            &state_reply(
                json!({"features": [{"name": "zz-not-registered", "class": "incompatible"}]}),
            ),
        ),
        || hub.wire.state(&cx, &request),
    );
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(
        &mut s,
        Reply::json(
            200,
            &state_reply(
                json!({"features": [{"name": "zz-not-registered", "class": "compatible"}]}),
            ),
        ),
        || hub.wire.state(&cx, &request),
    );
    r.unwrap();
    // only the state requests reached the hub
    assert!(s.requests().iter().all(|r| r.target.ends_with("/state")));
    assert_eq!(s.finish(), 0);

    // the exchange: a pull stops after state too, before any known pull or get
    let e = fake_env(1);
    let fake = sync_env::Hub::new().with_state(|st| st.min_rdy = Some("999.0.0".into()));
    let x = err(sync_env::Sync::new(&e, &fake).pull(PullRequest::default()));
    assert_eq!(
        (x.code, x.message.as_str()),
        (E_STORE_FORMAT, "hub repo acme/docs needs rdy 999.0.0")
    );
    assert_eq!(fake.steps(), ["discovery", "state"]);
}

/// Bounds, redirects, type, size and status checks on every step: known takes at most 100,000
/// keys in at most 16,777,216 bytes; replies take 1,048,576 bytes (known's 16,777,216) and depth
/// 32; a pull page at most 100,000 distinct keys ending at `next`; a get reply at most its
/// limit (the hub's `batch_bytes`); a write body at most 16,777,216 bytes. A redirect is never
/// followed.
#[test]
fn scc8_wire_bounds_and_redirects_fail_closed() {
    let mut s = Server::start();
    let other = Server::start();
    let hub = Hub::new(&s, &[], &[&other]);
    let base_cx = hub.cx_with(None);
    let cx = hub.cx();
    let request = SyncStateRequest::new(&cx.claim);
    let remote = format!("{}{REPO_PATH}", s.origin());
    assert_eq!(MAX_KNOWN_KEYS, 100_000);
    assert_eq!(REPLY_BYTES, 1_048_576);
    assert_eq!(KNOWN_REPLY_BYTES, 16_777_216);
    assert_eq!(MAX_JSON_DEPTH, 32);

    // known: 100,001 keys never leave; unsorted keys never leave
    let many: Vec<ObjectKey> = (0..=MAX_KNOWN_KEYS as u32)
        .map(|i| ObjectKey {
            kind: 1,
            hash: Hash::of(&i.to_be_bytes()),
        })
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let e = err(unsent(&[&s], || hub.wire.known(&cx, PUSH, &many)));
    assert_eq!(e.code, E_LIMIT);
    let e = err(unsent(&[&s], || {
        hub.wire.known(&cx, PUSH, &[key(1, 2), key(1, 1)])
    }));
    assert_eq!(e.code, E_BAD_INPUT);
    // 100,000 keys go in one request within 16,777,216 bytes
    let (r, req) = served(&mut s, Reply::json(200, r#"{"missing":[]}"#), || {
        hub.wire.known(&cx, PUSH, &many[..MAX_KNOWN_KEYS])
    });
    assert_eq!(r.unwrap(), []);
    assert!(req.body.len() <= 16_777_216, "{}", req.body.len());

    // a reply one byte over its bound
    let pad = |n: usize| " ".repeat(n);
    let big = r#"{"sync_base":"/sync","protocols":[1]}"#;
    let over = format!("{big}{}", pad(REPLY_BYTES + 1 - big.len()));
    let (r, _) = served(&mut s, Reply::json(200, &over), || {
        hub.wire.discovery(&base_cx, &remote)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let st = state_reply(json!({}));
    let over = format!("{st}{}", pad(REPLY_BYTES + 1 - st.len()));
    let (r, _) = served(&mut s, Reply::json(200, &over), || {
        hub.wire.state(&cx, &request)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let k = r#"{"missing":[]}"#;
    let over = format!("{k}{}", pad(KNOWN_REPLY_BYTES + 1 - k.len()));
    let (r, _) = served(&mut s, Reply::json(200, &over), || {
        hub.wire.known(&cx, PUSH, &[key(1, 1)])
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let p = r#"{"records":1,"bytes":1}"#;
    let over = format!("{p}{}", pad(REPLY_BYTES + 1 - p.len()));
    let (r, _) = served(&mut s, Reply::json(200, &over), || {
        hub.wire.put(&cx, PUSH, &mut &b"x"[..], 1)
    });
    assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN);

    // depth 33 in an ignored member
    let deep = format!(
        "{}1{}",
        "[".repeat(MAX_JSON_DEPTH),
        "]".repeat(MAX_JSON_DEPTH)
    );
    let st = state_reply(json!({})).replacen('{', &format!("{{\"deep\":{deep},"), 1);
    let (r, _) = served(&mut s, Reply::json(200, &st), || {
        hub.wire.state(&cx, &request)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);

    // a wrong type, a missing member, a stray success status
    let (r, _) = served(
        &mut s,
        Reply::json(200, &state_reply(json!({"batch_bytes": "big"}))),
        || hub.wire.state(&cx, &request),
    );
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(&mut s, Reply::json(200, r#"{"records":1}"#), || {
        hub.wire.put(&cx, PUSH, &mut &b"x"[..], 1)
    });
    assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN);
    let (r, _) = served(&mut s, Reply::json(204, r#"{"missing":[]}"#), || {
        hub.wire.known(&cx, PUSH, &[key(1, 1)])
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    // a missing key the request did not name
    let stray = format!(
        r#"{{"missing":[{{"hash":"{}","kind":1}}]}}"#,
        key(1, 9).hash
    );
    let (r, _) = served(&mut s, Reply::json(200, &stray), || {
        hub.wire.known(&cx, PUSH, &[key(1, 1)])
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);

    // redirects: never followed, on every step
    let location = format!("location: {}/sync", other.origin());
    let redirect =
        || Reply::with_headers(302, &[location.clone(), "content-length: 0".into()], b"");
    let (r, _) = served(&mut s, redirect(), || hub.wire.discovery(&base_cx, &remote));
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(&mut s, redirect(), || hub.wire.state(&cx, &request));
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(&mut s, redirect(), || {
        hub.wire.known(&cx, PUSH, &[key(1, 1)])
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(&mut s, redirect(), || {
        hub.wire.put(&cx, PUSH, &mut &b"x"[..], 1)
    });
    assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN);
    // v2 bounds: a pull page over 100,000 keys; a get body over its limit; a write body over
    // 16,777,216 bytes never leaves; write and outcome replies over 1,048,576 bytes
    let root = key(kinds::LANDING, 1);
    let pull = KnownPull {
        cursor: None,
        after: None,
        base: None,
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    let page: Vec<Value> = (0..=MAX_KNOWN_KEYS as u32)
        .map(|i| json!({"hash": Hash::of(&i.to_be_bytes()).to_string(), "kind": 1}))
        .collect();
    let body = json!({"keys": page, "next": null}).to_string();
    assert!(body.len() <= KNOWN_REPLY_BYTES);
    let (r, _) = served(&mut s, Reply::json(200, &body), || {
        hub.wire.known_pull(&cx, &pull)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    // a page whose next is not its last key, or that repeats a key
    let k1 = json!({"hash": key(1, 1).hash.to_string(), "kind": 1});
    let k2 = json!({"hash": key(1, 2).hash.to_string(), "kind": 1});
    for bad in [
        json!({"keys": [k1, k2], "next": k1}),
        json!({"keys": [k1, k1], "next": null}),
    ] {
        let (r, _) = served(&mut s, Reply::json(200, &bad.to_string()), || {
            hub.wire.known_pull(&cx, &pull)
        });
        assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    }
    let get = GetRequest {
        cursor: None,
        keys: vec![key(1, 1)],
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    let octets = |n: usize| {
        Reply::with_headers(
            200,
            &[
                "content-type: application/octet-stream".into(),
                format!("content-length: {n}"),
                "connection: close".into(),
            ],
            &vec![1u8; n],
        )
    };
    let mut sink = Vec::new();
    let (r, _) = served(&mut s, octets(11), || {
        hub.wire.get(&cx, &get, &mut sink, 10)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    assert!(sink.len() <= 10);
    let (r, _) = served(&mut s, octets(10), || {
        hub.wire.get(&cx, &get, &mut Vec::new(), 10)
    });
    assert_eq!(r.unwrap(), 10);
    // the reply streams piece by piece, each piece written while the bytes so far are within
    // the limit: with one piece of room past a cap, a reply past the cap always shows its first
    // byte past the cap to the sink (the fetch splits a batch on it, final review F2)
    let piece = rdy_engine::hub_http::UPLOAD_BUFFER_BYTES;
    let cap = 100usize;
    let mut sink = Vec::new();
    let (r, _) = served(&mut s, octets(cap + 3 * piece), || {
        hub.wire.get(&cx, &get, &mut sink, (cap + piece) as u64)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    assert!(
        sink.len() > cap && sink.len() <= cap + piece,
        "{}",
        sink.len()
    );
    // a get of no key or of more than 100,000 keys never leaves
    let none = GetRequest {
        cursor: None,
        keys: vec![],
        ..get.clone()
    };
    assert_eq!(
        err(unsent(&[&s], || hub.wire.get(
            &cx,
            &none,
            &mut Vec::new(),
            10
        )))
        .code,
        E_LIMIT
    );
    // a write body past its bound: tags the hub lacks, each a long name
    assert_eq!(WRITE_REQUEST_BYTES, 16_777_216);
    let mut big = a_write();
    big.tags = (0..17)
        .map(|i| WriteTag {
            name: format!("{i}{}", "t".repeat(1 << 20)),
            disagreements: vec![],
        })
        .collect();
    match unsent(&[&s], || hub.wire.write(&cx, &big)) {
        Err(WriteFailure::NotSent(e)) => assert_eq!(e.code, E_LIMIT),
        other => panic!("{other:?}"),
    }
    let w = format!(
        r#"{{"min_rdy_raised":false,"outcome":"taken","request":null,"tip":{{"hash":"{}","kind":4}}}}"#,
        root.hash
    );
    let over = format!("{w}{}", pad(REPLY_BYTES + 1 - w.len()));
    match served(&mut s, Reply::json(200, &over), || {
        hub.wire.write(&cx, &a_write())
    })
    .0
    {
        Err(WriteFailure::Uncertain) => {}
        other => panic!("{other:?}"),
    }
    let o = r#"{"code":null,"kind":null,"outcome":"unknown","request":null,"request_state":null,"tip":null,"view":null}"#;
    let over = format!("{o}{}", pad(REPLY_BYTES + 1 - o.len()));
    let (r, _) = served(&mut s, Reply::json(200, &over), || {
        hub.wire.outcome(&cx, PUSH)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    // a held reply to a view write, a taken reply with no tip, a tip of another kind: uncertain
    let mut view = a_write();
    view.kind = WriteKind::View;
    view.gate = None;
    view.view = Some("drafts".into());
    for (req, body) in [
        (
            view.clone(),
            r#"{"min_rdy_raised":false,"outcome":"held","request":{"number":1,"version":1},"tip":null}"#.to_string(),
        ),
        (
            a_write(),
            r#"{"min_rdy_raised":false,"outcome":"taken","request":null,"tip":null}"#.to_string(),
        ),
        (
            a_write(),
            format!(
                r#"{{"min_rdy_raised":false,"outcome":"taken","request":null,"tip":{{"hash":"{}","kind":13}}}}"#,
                root.hash
            ),
        ),
    ] {
        match served(&mut s, Reply::json(200, &body), || hub.wire.write(&cx, &req)).0 {
            Err(WriteFailure::Uncertain) => {}
            other => panic!("{body}: {other:?}"),
        }
    }
    // an outcome with a request state outside open, landed and closed
    let o = r#"{"code":null,"kind":"landings","outcome":"held","request":{"number":1,"version":1},"request_state":"lost","tip":null,"view":null}"#;
    let (r, _) = served(&mut s, Reply::json(200, o), || hub.wire.outcome(&cx, PUSH));
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    // redirects: never followed on the v2 steps either
    let (r, _) = served(&mut s, redirect(), || hub.wire.known_pull(&cx, &pull));
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(&mut s, redirect(), || {
        hub.wire.get(&cx, &get, &mut Vec::new(), 10)
    });
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    let (r, _) = served(&mut s, redirect(), || hub.wire.outcome(&cx, PUSH));
    assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL);
    match served(&mut s, redirect(), || hub.wire.write(&cx, &a_write())).0 {
        Err(WriteFailure::Uncertain) => {}
        other => panic!("{other:?}"),
    }
    assert_eq!(other.accepted(), 0);
    assert_eq!(s.finish(), 0);
}

/// D-H0BZN "State": the request names the views of this exchange, in order, and at most 256 of
/// them, each once; the reply gives each named view's head and root (both view ops, or both
/// null) in that order and nothing else, and a push names only its selected views.
#[test]
fn scc8_state_captures_only_named_heads_and_bounds_256() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let names: Vec<String> = vec!["main".into(), "drafts".into()];
    let two = SyncStateRequest::new(&cx.claim).with_views(&names);
    let op = |n: u8| json!({"hash": Hash::of(&[n]).to_string(), "kind": kinds::VIEW_OP});
    let with_views = |views: Value| state_reply(json!({ "views": views }));
    let (r, req) = served(
        &mut s,
        Reply::json(
            200,
            &with_views(json!([
                {"name": "main", "head": op(2), "root": op(1)},
                {"name": "drafts", "head": null, "root": null}
            ])),
        ),
        || hub.wire.state(&cx, &two),
    );
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(sent["views"], json!(["main", "drafts"]));
    let st = r.unwrap();
    assert_eq!(st.view_head("main"), Some(Hash::of(&[2])));
    assert_eq!(st.view_head("drafts"), None);
    assert_eq!(st.view_head("other"), None);
    let hub_views = st.hub_views();
    assert_eq!(hub_views.len(), 1);
    assert_eq!(hub_views["main"].root, Hash::of(&[1]));
    // no views named: no member sent
    let plain = SyncStateRequest::new(&cx.claim);
    let (r, req) = served(&mut s, Reply::json(200, &state_reply(json!({}))), || {
        hub.wire.state(&cx, &plain)
    });
    r.unwrap();
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert!(sent.get("views").is_none());
    // replies outside the form: another order, a missing or extra view, half a head, another kind
    for views in [
        json!([{"name": "drafts", "head": null, "root": null}, {"name": "main", "head": null, "root": null}]),
        json!([{"name": "main", "head": null, "root": null}]),
        json!([
            {"name": "main", "head": null, "root": null},
            {"name": "drafts", "head": null, "root": null},
            {"name": "extra", "head": null, "root": null}
        ]),
        json!([{"name": "main", "head": op(2), "root": null}, {"name": "drafts", "head": null, "root": null}]),
        json!([
            {"name": "main", "head": {"hash": Hash::of(&[2]).to_string(), "kind": kinds::LANDING}, "root": op(1)},
            {"name": "drafts", "head": null, "root": null}
        ]),
    ] {
        let (r, _) = served(&mut s, Reply::json(200, &with_views(views.clone())), || {
            hub.wire.state(&cx, &two)
        });
        assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL, "{views}");
    }
    // 256 names go; 257, or a name twice, never leave
    assert_eq!(MAX_STATE_VIEWS, 256);
    let most: Vec<String> = (0..MAX_STATE_VIEWS).map(|i| format!("v{i}")).collect();
    let views: Vec<Value> = most
        .iter()
        .map(|n| json!({"name": n, "head": null, "root": null}))
        .collect();
    let (r, _) = served(&mut s, Reply::json(200, &with_views(json!(views))), || {
        hub.wire
            .state(&cx, &SyncStateRequest::new(&cx.claim).with_views(&most))
    });
    assert_eq!(r.unwrap().views.len(), MAX_STATE_VIEWS);
    let mut over = most.clone();
    over.push("one-more".into());
    let e = err(unsent(&[&s], || {
        hub.wire
            .state(&cx, &SyncStateRequest::new(&cx.claim).with_views(&over))
    }));
    assert_eq!(e.code, E_LIMIT);
    let twice: Vec<String> = vec!["main".into(), "main".into()];
    let e = err(unsent(&[&s], || {
        hub.wire
            .state(&cx, &SyncStateRequest::new(&cx.claim).with_views(&twice))
    }));
    assert_eq!(e.code, E_BAD_INPUT);
    assert_eq!(s.finish(), 0);

    // the exchange names only the push's selected views, and refuses 257 before any request
    let e = fake_env(1);
    sync_env::write_in(&e.engine, "alpha", "a1");
    sync_env::write_in(&e.engine, "beta", "b1");
    let fake = sync_env::Hub::new();
    let sync = sync_env::Sync::new(&e, &fake);
    sync.push(rdy_engine::hub_sync::PushRequest {
        views: vec!["beta".into()],
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        fake.states.lock().unwrap()[0].views,
        Some(vec!["beta".to_string()])
    );
    fake.clear();
    let x = err(sync.push(rdy_engine::hub_sync::PushRequest {
        views: over,
        ..Default::default()
    }));
    assert_eq!(x.code, E_LIMIT);
    assert!(fake.steps().is_empty());
}

/// D-H0BZN "Pull known": pages follow `next` until null and keep the hub's order; the first
/// pull sends no base, and a later one sends the store's fetched tip once the store holds it.
#[test]
fn scc8_known_pages_in_export_order_from_fetched_base() {
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    let later = sync_env::land_in(&hub_store, "later");
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    fake.state.lock().unwrap().canon = Some(later);
    *fake.page.lock().unwrap() = 2;
    let sync = sync_env::Sync::new(&e, &fake);
    sync.pull(PullRequest::default()).unwrap();
    let pulls = fake.pulls.lock().unwrap().clone();
    assert!(pulls.len() > 2, "{pulls:?}");
    let root = ObjectKey {
        kind: kinds::LANDING,
        hash: later,
    };
    assert!(pulls.iter().all(|p| p.root == root && p.base.is_none()));
    assert!(
        pulls
            .iter()
            .all(|p| p.purpose == StreamPurpose::CanonHistory)
    );
    // each page asks after the last key of the one before, in the hub's order
    let order = fake.history(StreamPurpose::CanonHistory, later, None);
    assert_eq!(pulls[0].after, None);
    for (i, p) in pulls.iter().enumerate().skip(1) {
        assert_eq!(p.after, Some(order[2 * i - 1]), "page {i}");
    }
    // the get asked for the keys this store lacked, in the hub's order
    let gets = fake.gets.lock().unwrap().clone();
    assert_eq!(gets.len(), 1);
    let read = e.engine.read();
    let held_before: Vec<ObjectKey> = order
        .iter()
        .filter(|k| !gets[0].keys.contains(k))
        .copied()
        .collect();
    let want: Vec<ObjectKey> = order
        .iter()
        .filter(|k| !held_before.contains(k))
        .copied()
        .collect();
    assert_eq!(gets[0].keys, want);
    assert!(read.reader().has_kind(kinds::LANDING, &later).unwrap());
    drop(read);
    assert_eq!(
        sync_env::canon_of(&e, "shared").unwrap().fetched,
        Some(later)
    );

    // the next pull sends the fetched tip as its base, and has nothing to get
    fake.clear();
    fake.pulls.lock().unwrap().clear();
    sync.pull(PullRequest::default()).unwrap();
    let pulls = fake.pulls.lock().unwrap().clone();
    assert_eq!(pulls[0].base, Some(root));
    assert!(!fake.steps().contains(&"get"));
}

/// D-H0BZN "Pull known": a key that reaches the hub before the cursor while a pull pages is not
/// in that pull; the next pull, from the fetched tip, fetches it.
#[test]
fn scc8_late_attachment_before_cursor_arrives_next_pull() {
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    let later = sync_env::land_in(&hub_store, "later");
    let hub_store = Arc::new(hub_store);
    let fake = Arc::new(sync_env::Hub::new());
    fake.serve(hub_store.read());
    fake.state.lock().unwrap().canon = Some(later);
    *fake.page.lock().unwrap() = 2;
    let tag_key: Arc<std::sync::Mutex<Option<ObjectKey>>> = Arc::default();
    {
        // at the first known pull, arm a second hook: before the second page, a tag on the hub
        // tip lands at the front of the hub's order, before the cursor
        let (fake2, store2, tag2) = (fake.clone(), hub_store.clone(), tag_key.clone());
        *fake.hook.lock().unwrap() = Some((
            "known_pull",
            Box::new(move |_| {
                let (fake3, store3, tag3) = (fake2.clone(), store2.clone(), tag2.clone());
                *fake2.hook.lock().unwrap() = Some((
                    "known_pull",
                    Box::new(move |_| {
                        let tag: Hash = rdy_engine::engine::with_writer_result(&*store3, |r| {
                            let v = r.tag(&sync_env::founder(), "v9.0.0", None, None)?;
                            Ok(v.tag.parse().unwrap())
                        })
                        .unwrap();
                        let k = ObjectKey {
                            kind: kinds::TAG,
                            hash: tag,
                        };
                        fake3.late.lock().unwrap().insert(k);
                        fake3.serve(store3.read());
                        *tag3.lock().unwrap() = Some(k);
                    }),
                ));
            }),
        ));
    }
    let sync = sync_env::Sync::new(&e, &fake);
    sync.pull(PullRequest::default()).unwrap();
    let tag = tag_key
        .lock()
        .unwrap()
        .expect("the tag landed during the pull");
    assert!(fake.pulls.lock().unwrap().len() > 2);
    assert!(
        !e.engine
            .read()
            .reader()
            .has_kind(kinds::TAG, &tag.hash)
            .unwrap()
    );
    assert!(!fake.gets.lock().unwrap()[0].keys.contains(&tag));

    // the next pull: from the fetched tip, the tag is all that is missing
    fake.clear();
    fake.gets.lock().unwrap().clear();
    sync.pull(PullRequest::default()).unwrap();
    let gets = fake.gets.lock().unwrap().clone();
    assert_eq!(gets.len(), 1);
    assert_eq!(gets[0].keys, [tag]);
    assert!(
        e.engine
            .read()
            .reader()
            .has_kind(kinds::TAG, &tag.hash)
            .unwrap()
    );
}

/// D-H0BZN "Get": each batch is checked before anything is taken. A batch of another purpose or
/// root, one past `batch_bytes`, or one that breaks the closure of a landing's snapshot delta
/// (SD1, kind 30) is refused, and the store takes nothing.
#[test]
fn scc8_get_checks_purpose_root_and_sd1_delta_closure() {
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    sync_env::write_in(&hub_store, "drafts", "draft-one");
    let later = sync_env::land_in(&hub_store, "later");
    let hub_read = hub_store.read();
    let batch = |purpose: StreamPurpose, root: Hash, known: &BTreeSet<ObjectKey>| {
        let mut out = Vec::new();
        rdy_engine::stream_export::write_history(&hub_read, purpose, root, None, known, &mut out)
            .unwrap();
        out
    };
    let nothing = BTreeSet::new();
    let view = hub_read.view_head("drafts").unwrap().head;
    // the hub's whole history above nothing, less only the tip: its landing needs the snapshot
    // its delta names, which the batch neither carries nor lists
    let all: BTreeSet<ObjectKey> = rdy_store::closure::history_closure_before(
        hub_read.reader(),
        StreamPurpose::CanonHistory,
        later,
        &BTreeSet::new(),
        None,
        hub_read.seq(),
    )
    .unwrap()
    .records
    .into_iter()
    .collect();
    let tip = ObjectKey {
        kind: kinds::LANDING,
        hash: later,
    };
    let less_tip: BTreeSet<ObjectKey> = all.iter().filter(|k| **k != tip).copied().collect();
    let cases: Vec<(&str, Vec<u8>, &str)> = vec![
        (
            "another purpose",
            batch(StreamPurpose::ViewHistory, view, &nothing),
            E_UPSTREAM_PROTOCOL,
        ),
        (
            "another root",
            batch(StreamPurpose::CanonHistory, e.landings[1], &nothing),
            E_UPSTREAM_PROTOCOL,
        ),
        (
            "the snapshot delta's closure",
            batch(StreamPurpose::CanonHistory, later, &less_tip),
            E_BAD_RECORD,
        ),
    ];
    for (case, bytes, code) in cases {
        let fake = sync_env::Hub::new();
        fake.serve(hub_store.read());
        fake.state.lock().unwrap().canon = Some(later);
        *fake.get_bytes.lock().unwrap() = Some(bytes);
        let x = err(sync_env::Sync::new(&e, &fake).pull(PullRequest::default()));
        assert_eq!(x.code, code, "{case}: {x:?}");
        if code == E_BAD_RECORD {
            assert!(
                x.message.contains("unlisted dependency 5:"),
                "{}",
                x.message
            );
        }
        assert!(
            !e.engine
                .read()
                .reader()
                .has_kind(kinds::LANDING, &later)
                .unwrap()
        );
        assert_eq!(sync_env::canon_of(&e, "shared"), None, "{case}");
    }
    // a batch past the hub's batch_bytes: the get's limit
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    fake.state.lock().unwrap().canon = Some(later);
    fake.state.lock().unwrap().batch_bytes = 64;
    let x = err(sync_env::Sync::new(&e, &fake).pull(PullRequest::default()));
    assert_eq!(x.code, E_UPSTREAM_PROTOCOL);
    assert!(
        !e.engine
            .read()
            .reader()
            .has_kind(kinds::LANDING, &later)
            .unwrap()
    );
    assert_eq!(sync_env::canon_of(&e, "shared"), None);
}

/// D-H0BZN "Get" (final review F2): a fetch batch keeps within both of the hub's limits. The
/// client cannot know a record's bytes before it fetches it, so it sizes each get from the
/// replies before it (TASK-3869), and a get whose reply still passes `batch_bytes` is split in
/// two and each half fetched in turn, down to one key; a history that
/// needs several byte-limited batches is fetched whole, canon and view alike (a URL clone fetches
/// through the same step). Each half is checked as every batch is; one key past the limit is
/// still refused (`scc8_get_checks_purpose_root_and_sd1_delta_closure`).
#[test]
fn scc8_fetch_splits_batches_past_batch_bytes() {
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    let mut later = e.landings[1];
    for i in 0..20 {
        later = sync_env::land_in(&hub_store, &format!("later-{i}"));
    }
    for i in 0..5 {
        sync_env::write_in(&hub_store, "drafts", &format!("draft-{i}"));
    }
    let hub_read = hub_store.read();
    let drafts = hub_read.view_head("drafts").unwrap().head;
    let drafts_root = hub_read
        .reader()
        .view_chain_root("drafts", &drafts)
        .unwrap();
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    {
        let mut st = fake.state.lock().unwrap();
        st.canon = Some(later);
        st.batch_bytes = 8_192;
        st.batch_records = 100_000;
    }
    fake.views
        .lock()
        .unwrap()
        .insert("drafts".into(), (drafts_root, drafts));
    let read = e.engine.read();
    let want = |purpose, root| -> Vec<ObjectKey> {
        fake.history(purpose, root, None)
            .into_iter()
            .filter(|k| !read.reader().has_kind(k.kind, &k.hash).unwrap())
            .collect()
    };
    let canon_want = want(StreamPurpose::CanonHistory, later);
    // the view fetch comes after canon's, which brought every record they share
    let view_want: Vec<ObjectKey> = want(StreamPurpose::ViewHistory, drafts)
        .into_iter()
        .filter(|k| !canon_want.contains(k))
        .collect();
    drop(read);
    // the whole history does not fit one batch of 8,192 bytes
    let mut whole = Vec::new();
    rdy_engine::stream_export::write_history(
        &hub_read,
        StreamPurpose::CanonHistory,
        later,
        None,
        &BTreeSet::new(),
        &mut whole,
    )
    .unwrap();
    assert!(whole.len() > 8_192, "{}", whole.len());

    // the sizer keeps these small records within the limit, so the first get of two or more
    // keys is padded past it: the halving fallback must split that group
    *fake.pad_get.lock().unwrap() = true;
    sync_env::Sync::new(&e, &fake)
        .pull(PullRequest {
            views: vec!["drafts".into()],
            ..PullRequest::default()
        })
        .unwrap();
    let gets = fake.gets.lock().unwrap().clone();
    let replies = fake.get_replies.lock().unwrap().clone();
    assert_eq!(gets.len(), replies.len());
    // the padded group's front half comes next, then its back half
    let over = replies
        .iter()
        .position(|(made, _)| *made > 8_192)
        .expect("a reply past batch_bytes");
    let group = &gets[over].keys;
    assert!(group.len() >= 2, "{group:?}");
    let (front, back) = group.split_at(group.len() / 2);
    assert_eq!(gets[over + 1].keys, front);
    assert_eq!(gets[over + 2].keys, back);
    assert_eq!(gets[over + 1].purpose, gets[over].purpose);
    assert_eq!(gets[over + 2].purpose, gets[over].purpose);
    assert!(replies[over + 1].0 <= 8_192 && replies[over + 2].0 <= 8_192);
    for (purpose, wanted) in [
        (StreamPurpose::CanonHistory, &canon_want),
        (StreamPurpose::ViewHistory, &view_want),
    ] {
        let mine: Vec<&GetRequest> = gets.iter().filter(|g| g.purpose == purpose).collect();
        // the gets whose replies kept within the limit ask for every wanted key once, in the
        // hub's order (each group sized from the replies before it, TASK-3869)
        let kept: Vec<ObjectKey> = gets
            .iter()
            .zip(&replies)
            .filter(|(g, (made, _))| g.purpose == purpose && *made <= 8_192)
            .flat_map(|(g, _)| g.keys.clone())
            .collect();
        assert_eq!(kept, *wanted, "{purpose:?}");
        let asked: BTreeSet<ObjectKey> = mine.iter().flat_map(|g| g.keys.clone()).collect();
        let wanted_set: BTreeSet<ObjectKey> = wanted.iter().copied().collect();
        assert_eq!(asked, wanted_set, "{purpose:?}");
        // bounded: each split halves a group, so at most 2n - 1 gets
        assert!(mine.len() < 2 * wanted.len(), "{purpose:?}: {}", mine.len());
        assert!(mine.iter().all(|g| !g.keys.is_empty()));
    }
    assert!(
        gets.iter()
            .filter(|g| g.purpose == StreamPurpose::CanonHistory)
            .count()
            > 2,
        "{gets:?}"
    );
    let read = e.engine.read();
    assert!(read.reader().has_kind(kinds::LANDING, &later).unwrap());
    for k in canon_want.iter().chain(&view_want) {
        assert!(read.reader().has_kind(k.kind, &k.hash).unwrap(), "{k:?}");
    }
    drop(read);
    assert_eq!(
        sync_env::canon_of(&e, "shared").unwrap().fetched,
        Some(later)
    );
    let v = e
        .engine
        .read()
        .reader()
        .sync_view("shared", "drafts")
        .unwrap()
        .unwrap();
    assert_eq!(v.fetched, Some(drafts));
}

/// TASK-3869: a fetch whose history is several times `batch_bytes` sizes each get from the
/// bytes per key its earlier replies measured, so no get passes the limit and no reply is read
/// and dropped. Every get's reply is within `batch_bytes`, the client reads each one once, and the
/// gets stay near the fewest the limit allows.
#[test]
fn fg1_fetch_sizes_gets_within_batch_bytes() {
    const CAP: u64 = 32_768;
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    let mut later = e.landings[1];
    for i in 0..120 {
        later = sync_env::land_in(&hub_store, &format!("fg1-later-{i}"));
    }
    let hub_read = hub_store.read();
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    {
        let mut st = fake.state.lock().unwrap();
        st.canon = Some(later);
        st.batch_bytes = CAP;
        st.batch_records = 100_000;
    }
    let mut whole = Vec::new();
    rdy_engine::stream_export::write_history(
        &hub_read,
        StreamPurpose::CanonHistory,
        later,
        None,
        &BTreeSet::new(),
        &mut whole,
    )
    .unwrap();
    let whole = whole.len() as u64;
    assert!(whole > 4 * CAP, "{whole}");

    sync_env::Sync::new(&e, &fake)
        .pull(PullRequest::default())
        .unwrap();
    let replies = fake.get_replies.lock().unwrap().clone();
    let gets = replies.len() as u64;
    let refused = replies.iter().filter(|(made, _)| *made > CAP).count();
    let made: u64 = replies.iter().map(|(m, _)| m).sum();
    let read: u64 = replies.iter().map(|(_, r)| r).sum();
    println!(
        "FG1 gets={gets} refused={refused} produced={made} read={read} history={whole} cap={CAP}"
    );
    assert_eq!(refused, 0, "{replies:?}");
    assert_eq!(made, read, "{replies:?}");
    // no more gets than replies of a third of the limit would need, and two more
    assert!(
        gets <= whole.div_ceil(CAP / 3) + 2,
        "{gets} gets: {replies:?}"
    );
    assert_eq!(
        sync_env::canon_of(&e, "shared").unwrap().fetched,
        Some(later)
    );
    assert!(
        e.engine
            .read()
            .reader()
            .has_kind(kinds::LANDING, &later)
            .unwrap()
    );
}

/// A fake hub whose canon, after `e`'s landings, ends in one landing of 2,000 small docs: over
/// 2,000 small records. Returns the hub, its tip and the keeper of its store.
fn many_records_hub(e: &sync_env::Env) -> (sync_env::Hub, Hash, (tempfile::TempDir, usize)) {
    let (dir, hub_store) = sync_env::copy_project(e);
    let ops: Vec<Value> = (0..2_000)
        .map(|i| {
            let name = format!("many-{i}");
            json!({"op": "create", "type": "doc",
                   "fields": {"name": name, "title": name, "doc_type": "page"}})
        })
        .collect();
    let tip: Hash = rdy_engine::engine::with_writer_result(&hub_store, move |r| {
        r.write(
            &sync_env::writer(),
            rdy_engine::WriteRequest {
                view: "work".into(),
                ops: serde_json::from_value(Value::Array(ops)).unwrap(),
                justification: None,
                message: "many".into(),
            },
        )?;
        let p = r.propose(
            &sync_env::writer(),
            "work",
            "batch",
            Some(common::TEST_SUMMARY),
        )?;
        common::confirm_exceptions(r, &sync_env::founder(), &p);
        Ok(r.land(&sync_env::founder(), &p.id)?.parse().unwrap())
    })
    .unwrap();
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    fake.state.lock().unwrap().canon = Some(tip);
    let records = fake.history(StreamPurpose::CanonHistory, tip, None).len();
    assert!(records >= 2_000, "{records}");
    (fake, tip, (dir, records))
}

/// The URL clone of `e`'s hub repo over `fake`, which sends no canon state: the whole history
/// comes before Ready.
fn clone_whole(e: &sync_env::Env, fake: &sync_env::Hub) -> Result<(), RdyError> {
    let dest = tempfile::tempdir().unwrap();
    let api = sync_env::NoApi::default();
    let clock = sync_env::Clock::at(sync_env::T0);
    rdy_engine::clone::clone_url_via(
        &sync_env::writer(),
        &e.url,
        &dest.path().join("clone"),
        &e.user_file,
        &api,
        &clock,
        fake,
        None,
    )
    .map(drop)
}

/// The record bytes of every key of the canon history at `tip`, as `fake` names them.
fn history_bytes(fake: &sync_env::Hub, tip: Hash) -> BTreeMap<ObjectKey, u64> {
    let read = fake.store.lock().unwrap().clone().unwrap();
    sync_env::record_bytes(&read, StreamPurpose::CanonHistory, tip, None)
}

/// A known step that gives each record's bytes: a clone packs its gets by their sum, so a
/// history of over 2,000 small records that fills little more than one batch takes one or two
/// gets, each group's bytes within the target (four fifths of `batch_bytes`).
#[test]
fn r6609_known_bytes_pack_groups() {
    let e = fake_env(1);
    let (fake, tip, (_dir, records)) = many_records_hub(&e);
    let bytes = history_bytes(&fake, tip);
    assert_eq!(bytes.len(), records);
    let total: u64 = bytes.values().sum();
    // the history does not fit the target of one batch of its own size, and fits two
    let batch_bytes = total;
    fake.state.lock().unwrap().batch_bytes = batch_bytes;
    *fake.row_bytes.lock().unwrap() = Some(|b| b);

    clone_whole(&e, &fake).unwrap();

    let gets = fake.gets.lock().unwrap().clone();
    let replies = fake.get_replies.lock().unwrap().clone();
    assert!(
        (1..=2).contains(&gets.len()),
        "{} gets: {replies:?}",
        gets.len()
    );
    assert!(
        replies.iter().all(|(made, _)| *made <= batch_bytes),
        "{replies:?}"
    );
    for g in &gets {
        let sum: u64 = g.keys.iter().map(|k| bytes[k]).sum();
        assert!(sum <= batch_bytes / 5 * 4, "{sum} of {batch_bytes}");
    }
    let asked: Vec<ObjectKey> = gets.iter().flat_map(|g| g.keys.clone()).collect();
    assert_eq!(asked.len(), records);
    assert_eq!(
        asked.iter().copied().collect::<BTreeSet<_>>(),
        bytes.keys().copied().collect::<BTreeSet<_>>()
    );
}

/// A known step that names a record larger than a batch may be is a bad reply, refused before
/// any get.
#[test]
fn r6609_known_bytes_past_the_batch_cap_are_a_bad_reply() {
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    let later = sync_env::land_in(&hub_store, "r6609-over");
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    fake.state.lock().unwrap().canon = Some(later);
    *fake.row_bytes.lock().unwrap() = Some(|_| u64::MAX);
    let e_ = sync_env::Sync::new(&e, &fake)
        .pull(PullRequest::default())
        .unwrap_err();
    assert_eq!(e_.code, E_UPSTREAM_PROTOCOL);
    assert!(fake.gets.lock().unwrap().is_empty());
}

/// A known step that gives no bytes: the first key of an unseen kind counts 64 KiB, and a
/// group's estimate is at most 16 times the largest reply so far.
#[test]
fn r6609_no_bytes_starts_at_64_kib_and_grows_16x() {
    const START: u64 = 65_536;
    let e = fake_env(1);
    let (fake, tip, (_dir, records)) = many_records_hub(&e);
    let bytes = history_bytes(&fake, tip);

    // at the hub's default batch the first group takes one key per 64 KiB of the target
    let batch_bytes = fake.state.lock().unwrap().batch_bytes;
    clone_whole(&e, &fake).unwrap();
    let first = fake.gets.lock().unwrap()[0].keys.len();
    let per_target = usize::try_from(batch_bytes / 5 * 4 / START).unwrap();
    assert_eq!(first, per_target.min(records));

    // a target of 360,000 bytes, which the history's largest records still fit one at a time:
    // five unseen keys
    const CAP: u64 = 450_000;
    const FRAME: u64 = 37;
    fake.gets.lock().unwrap().clear();
    fake.get_replies.lock().unwrap().clear();
    fake.state.lock().unwrap().batch_bytes = CAP;
    clone_whole(&e, &fake).unwrap();
    let gets = fake.gets.lock().unwrap().clone();
    let replies = fake.get_replies.lock().unwrap().clone();
    let target = CAP / 5 * 4;
    assert_eq!(gets[0].keys.len() as u64, target / START);
    // the history starts with a long run of one kind of small records, so the next group's
    // estimate is bounded by 16 times the first reply: it holds as many keys as that allows,
    // each the mean payload of the first reply's records and one frame header, above the
    // reply's own bytes
    let kind = gets[0].keys[0].kind;
    let asked = || gets[..2].iter().flat_map(|g| &g.keys);
    assert!(asked().all(|k| k.kind == kind), "{:?}", &gets[..2]);
    let reply = replies[0].0;
    let records = gets[0].keys.len() as u64;
    let framed: u64 = gets[0].keys.iter().map(|k| bytes[k]).sum();
    let per = (framed - records * FRAME).div_ceil(records) + FRAME;
    let allowed = ((16 * reply).min(target) - (reply - framed)) / per;
    assert_eq!(gets[1].keys.len() as u64, allowed, "{replies:?}");
    assert!(allowed > 8 * records, "{allowed}");
}

/// D-H0BZN "State": hub canon's tip reads from a landing's object key (Share on) and from a hex
/// hash (Share off) alike; a key of another kind, or a malformed one, is a protocol failure.
#[test]
fn scc8_state_canon_reads_object_key_and_hex_forms() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let request = SyncStateRequest::new(&cx.claim);
    let tip = Hash::of(b"hub tip");
    let repo = json!("397fd4b98bae3dfed53504ef0e4f9d91");
    for canon in [
        json!({"hash": tip.to_string(), "kind": kinds::LANDING}),
        json!(tip.to_string()),
    ] {
        let (r, _) = served(
            &mut s,
            Reply::json(200, &state_reply(json!({"canon": canon, "repo_id": repo}))),
            || hub.wire.state(&cx, &request),
        );
        assert_eq!(r.unwrap().canon, Some(tip), "{canon}");
    }
    for canon in [
        json!({"hash": tip.to_string(), "kind": kinds::VIEW_OP}),
        json!({"hash": tip.to_string()}),
        json!({"hash": "not hex", "kind": kinds::LANDING}),
        json!("not hex"),
        json!(4),
    ] {
        let (r, _) = served(
            &mut s,
            Reply::json(200, &state_reply(json!({"canon": canon, "repo_id": repo}))),
            || hub.wire.state(&cx, &request),
        );
        assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL, "{canon}");
    }
    assert_eq!(s.finish(), 0);
}

/// Fixture v3a (rdyhub 972e7867; D-PGQZM, D-H67EN): the held forms. Step 0, the write held as a
/// new landing request (i-B40VF): the client sends the fixture's body (its gate values aside)
/// and reads `held` with the request and the unchanged hub tip. Steps 1 and 2, the outcome of a
/// held push (i-6YB7Y): `held` with its request, kind and tip, and `request_state` `open` or
/// `closed`. Each decoded outcome then drives a pull over the fake hub: `open` keeps `held`,
/// `closed` (the request closed with no landing) clears it. Fixture v3a lists the dump step as
/// not served; fixture v5 serves it (scc8_wire_fixture_v5_dump_and_restore).
#[test]
fn scc8_wire_fixture_v3a_held_write_and_outcome() {
    assert_eq!(sha256(FIXTURE_V3A), FIXTURE_V3A_SHA256);
    let f: Value = serde_json::from_slice(FIXTURE_V3A).unwrap();
    assert_eq!(f["fixture"], "sync-client-wire");
    assert_eq!(f["version"], "3a");
    assert_eq!(f["media_type"], SYNC_MEDIA_TYPE);
    let st: Vec<Value> = f["steps"].as_array().unwrap().clone();
    let named: Vec<&str> = st.iter().map(|s| s["step"].as_str().unwrap()).collect();
    assert_eq!(named, ["write", "outcome", "outcome"]);
    let not_served: Vec<&str> = f["not_served"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["step"].as_str().unwrap())
        .collect();
    assert_eq!(not_served, ["dump"]);

    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();

    // 0: the held write reply
    let w = &st[0];
    let b = &w["request"]["body"];
    let (r, req) = served(&mut s, reply_of(w), || hub.wire.write(&cx, &write_of(b)));
    matches_request(&req, w);
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(without(&sent, "gate"), without(b, "gate"));
    assert_eq!(object_keys(&sent["gate"]), object_keys(&b["gate"]));
    let rep = &w["reply"]["body"];
    let got = r.unwrap();
    assert_eq!(
        (got.outcome, got.tip, got.request, got.min_rdy_raised),
        (
            WriteOutcome::Held,
            Some(key_of(&rep["tip"])),
            Some(HubRequest {
                number: 1,
                version: 1
            }),
            false
        )
    );
    assert_eq!(got.tip, Some(key_of(&b["expected"])), "the hub tip stays");

    // 1, 2: the held outcomes, open and closed with no landing
    let mut replies = Vec::new();
    for (i, number, state) in [(1, 1, "open"), (2, 2, "closed")] {
        let o = &st[i];
        let push = o["request"]["body"]["push"].as_str().unwrap();
        let (r, req) = served(&mut s, reply_of(o), || hub.wire.outcome(&cx, push));
        matches_request(&req, o);
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap(),
            o["request"]["body"]
        );
        let got = r.unwrap();
        assert_eq!(
            got.outcome,
            LookupOutcome::Held {
                request: HubRequest { number, version: 1 },
                tip: Some(key_of(&o["reply"]["body"]["tip"])),
            },
            "step {i}"
        );
        assert_eq!(got.kind.as_deref(), Some("landings"));
        assert_eq!(got.view, None);
        assert_eq!(got.request_state.as_deref(), Some(state));
        replies.push((state, got));
    }
    assert_eq!(s.finish(), 0);

    // each decoded outcome, as the fake hub's answer for a held push: open keeps held, closed
    // clears it; applied stays at the hub tip
    for (state, reply) in replies {
        let e = fake_env(2);
        let tip = e.landings[0];
        let fake = sync_env::Hub::new().with_state(|x| x.canon = Some(tip));
        fake.plan_write(
            1,
            sync_env::WritePlan::Held {
                number: 9,
                version: 1,
            },
        );
        sync_env::push(&e, &fake, None).unwrap();
        let held = sync_env::canon_of(&e, "shared").unwrap().held.unwrap();
        fake.outcomes
            .lock()
            .unwrap()
            .insert(held.push.clone(), reply);
        let (_dir, hub_store) = sync_env::copy_project(&e);
        fake.serve(hub_store.read());
        let pulled = sync_env::Sync::new(&e, &fake)
            .pull(PullRequest::default())
            .unwrap();
        assert!(pulled.warnings.is_empty());
        let c = sync_env::canon_of(&e, "shared").unwrap();
        let want = (state == "open").then_some(held);
        assert_eq!((c.applied, c.held), (Some(tip), want), "{state}");
    }
}

// ---------------------------------------------------------------------------------------------
// Fixture v4: the view write's cases
// ---------------------------------------------------------------------------------------------

/// The repo id the test gives in place of the fixture's `<repo-id>`.
const REPO_ID: &str = "0123456789abcdef0123456789abcdef";

/// The client's view write of the fixture's body `b`: every member as given, its render inputs
/// among them and no gate.
fn view_write_of(b: &Value) -> SyncWrite {
    assert_eq!(b["kind"], "view", "{b}");
    assert_eq!(b["tags"], json!([]), "{b}");
    SyncWrite {
        expected: (!b["expected"].is_null()).then(|| key_of(&b["expected"])),
        gate: None,
        kind: WriteKind::View,
        push: b["push"].as_str().unwrap().into(),
        render_inputs: Some(serde_json::from_value(b["render_inputs"].clone()).unwrap()),
        tags: vec![],
        view: b["view"].as_str().map(str::to_string),
    }
}

/// Fixture v4 (rdyhub 7976dd4c; D-H0BZN): the view write's cases, every step in the hub's order.
/// Each request is the fixture's by method, path, query, headers and body (a binary body by its
/// length; the canon push's gate values and the client's stream formats aside), and each reply
/// decodes: the canon push's put and write; the view puts; a new view, a second push, a close and
/// an undo of the close, each taken with the view's head; the hub's refusals of a view write that
/// is behind and of another root under the same name, with its words and request id; the two view
/// outcomes; the state of a view the hub repo holds and of one it does not; and the view history's
/// pull page and get. The client never sends a view write with gate settings: it refuses one
/// before any request, and the hub's refusal of it maps as given.
#[test]
fn r67017_wire_fixture_v4_view_writes() {
    assert_eq!(sha256(FIXTURE_V4), FIXTURE_V4_SHA256);
    let f: Value = serde_json::from_slice(FIXTURE_V4).unwrap();
    assert_eq!(f["fixture"], "sync-client-wire");
    assert_eq!(f["version"], 4);
    assert_eq!(f["media_type"], SYNC_MEDIA_TYPE);
    let not_served: Vec<&str> = f["not_served"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["step"].as_str().unwrap())
        .collect();
    assert_eq!(not_served, ["dump", "write"]);
    let st: Vec<Value> = f["steps"].as_array().unwrap().clone();
    let named: Vec<&str> = st.iter().map(|s| s["step"].as_str().unwrap()).collect();
    assert_eq!(
        named,
        [
            "put", "write", "put", "write", "write", "write", "write", "write", "write", "write",
            "outcome", "outcome", "state", "known", "get"
        ]
    );

    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();

    // 0, 2: the batches of the canon push and of the first view push
    for i in [0, 2] {
        let put = &st[i];
        let p = put["request"]["path"].as_str().unwrap();
        let push = p.rsplit_once("push=").unwrap().1;
        let len = put["request"]["body"]["bytes"].as_u64().unwrap();
        let batch = vec![0u8; len as usize];
        let (r, req) = served(&mut s, reply_of(put), || {
            hub.wire.put(&cx, push, &mut &batch[..], len)
        });
        matches_request(&req, put);
        assert_eq!(req.body.len() as u64, len, "step {i}");
        let rep = &put["reply"]["body"];
        assert_eq!(
            r.unwrap(),
            ObjectPut {
                records: rep["records"].as_u64().unwrap(),
                bytes: rep["bytes"].as_u64().unwrap()
            },
            "step {i}"
        );
    }

    // 1: the canon push, taken; 3 to 6: the view's writes, taken: new, second push, close, undo
    for i in [1, 3, 4, 5, 6] {
        let w = &st[i];
        let b = &w["request"]["body"];
        let write = if i == 1 {
            write_of(b)
        } else {
            view_write_of(b)
        };
        let (r, req) = served(&mut s, reply_of(w), || hub.wire.write(&cx, &write));
        matches_request(&req, w);
        let sent: Value = serde_json::from_slice(&req.body).unwrap();
        if i == 1 {
            assert_eq!(without(&sent, "gate"), without(b, "gate"));
            assert_eq!(object_keys(&sent["gate"]), object_keys(&b["gate"]));
        } else {
            assert_eq!(sent, *b, "step {i}");
        }
        let rep = &w["reply"]["body"];
        let got = r.unwrap();
        assert_eq!(
            (got.outcome, got.tip, got.request, got.min_rdy_raised),
            (
                WriteOutcome::Taken,
                Some(key_of(&rep["tip"])),
                None,
                rep["min_rdy_raised"].as_bool().unwrap()
            ),
            "step {i}"
        );
        let kind = if i == 1 {
            kinds::LANDING
        } else {
            kinds::VIEW_OP
        };
        assert_eq!(got.tip.map(|t| t.kind), Some(kind), "step {i}");
    }

    // 7, 8: a view write behind the hub's head, and another root under the view's name: the
    // hub's words and request id
    for (i, code) in [(7, "E_HUB_BEHIND"), (8, "E_HUB_VIEW_EXISTS")] {
        let w = &st[i];
        let b = &w["request"]["body"];
        let (r, req) = served(&mut s, reply_of(w), || {
            hub.wire.write(&cx, &view_write_of(b))
        });
        matches_request(&req, w);
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap(),
            *b,
            "step {i}"
        );
        let e = refused(r);
        assert_eq!(e.code, code, "step {i}");
        matches_refusal(&e, w);
    }

    // 9: a view write with gate settings never leaves; the hub's refusal of one maps as given
    let w = &st[9];
    let b = &w["request"]["body"];
    assert!(b["gate"].is_object(), "{b}");
    let mut gated = view_write_of(b);
    gated.gate = a_write().gate;
    match unsent(&[&s], || hub.wire.write(&cx, &gated)) {
        Err(WriteFailure::NotSent(e)) => assert_eq!(e.code, E_BAD_INPUT),
        other => panic!("{other:?}"),
    }
    gated.gate = None;
    let e = refused(served(&mut s, reply_of(w), || hub.wire.write(&cx, &gated)).0);
    assert_eq!(e.code, "E_HUB_VALIDATION");
    matches_refusal(&e, w);

    // 10, 11: the outcomes of the new view's push, taken, and of the push that was behind
    let new_view = key_of(&st[3]["reply"]["body"]["tip"]);
    for (i, want) in [
        (10, LookupOutcome::Taken { tip: new_view }),
        (
            11,
            LookupOutcome::Refused {
                code: "E_HUB_BEHIND".into(),
            },
        ),
    ] {
        let o = &st[i];
        let push = o["request"]["body"]["push"].as_str().unwrap();
        let (r, req) = served(&mut s, reply_of(o), || hub.wire.outcome(&cx, push));
        matches_request(&req, o);
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap(),
            o["request"]["body"]
        );
        let got = r.unwrap();
        assert_eq!(got.outcome, want, "step {i}");
        assert_eq!(
            (got.kind.as_deref(), got.view.as_deref(), got.request_state),
            (Some("view"), Some("draft"), None),
            "step {i}"
        );
    }

    // 12: state with a view the hub repo holds, at the undo's head, and one it does not
    let step: Value = serde_json::from_str(&st[12].to_string().replace("<repo-id>", REPO_ID))
        .expect("the state step");
    let want = &step["request"]["body"];
    let views = ["draft".to_string(), "other".to_string()];
    let request = SyncStateRequest::new(&cx.claim).with_views(&views);
    let (r, req) = served(&mut s, reply_of(&step), || hub.wire.state(&cx, &request));
    matches_request(&req, &step);
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(object_keys(&sent), object_keys(want));
    for m in ["actor", "run", "site", "views"] {
        assert_eq!(sent[m], want[m], "{m}");
    }
    // the client's formats are a subset of the fixture client's
    for m in ["stream_read", "stream_write"] {
        assert_eq!(sent[m], json!([HISTORY_FORMAT]));
        assert!(want[m].as_array().unwrap().contains(&json!(HISTORY_FORMAT)));
    }
    let state = r.unwrap();
    let rep = &step["reply"]["body"];
    assert_eq!(
        state.canon,
        Some(key_of(&st[1]["reply"]["body"]["tip"]).hash)
    );
    assert_eq!(
        state.repo_id.map(|r| r.to_string()).as_deref(),
        Some(REPO_ID)
    );
    assert_eq!(state.min_rdy.as_deref(), rep["min_rdy"].as_str());
    check_minimum(&state, "acme/docs").unwrap();
    let head = key_of(&st[6]["reply"]["body"]["tip"]).hash;
    assert_eq!(
        state
            .views
            .iter()
            .map(|v| (v.name.as_str(), v.head, v.root))
            .collect::<Vec<_>>(),
        [
            (
                "draft",
                Some(head),
                Some(key_of(&rep["views"][0]["root"]).hash)
            ),
            ("other", None, None)
        ]
    );
    assert_eq!(state.hub_views().keys().collect::<Vec<_>>(), ["draft"]);
    assert_eq!(
        (state.view_head("draft"), state.view_head("other")),
        (Some(head), None)
    );

    // 13: the first page of the view's history at its head, with no base, in the hub's order
    let k = &st[13];
    let b = &k["request"]["body"];
    assert!(b["after"].is_null() && b["base"].is_null(), "{b}");
    let pull = KnownPull {
        cursor: None,
        after: None,
        base: None,
        purpose: StreamPurpose::ViewHistory,
        root: key_of(&b["root"]),
    };
    assert_eq!(pull.root.hash, head);
    // the file normalizes the reply's cursor, which holds the repo id: a cursor of this length
    // stands in for it
    assert_eq!(k["reply"]["body"]["cursor"], "<cursor-with-repo-id>");
    let cursor = rdy_engine::hub_cursor::encode_cursor(&[7u8; 93]);
    let mut k = k.clone();
    k["reply"]["body"]["cursor"] = json!(cursor);
    let k = &k;
    let (r, req) = served(&mut s, reply_of(k), || hub.wire.known_pull(&cx, &pull));
    matches_request(&req, k);
    assert_eq!(serde_json::from_slice::<Value>(&req.body).unwrap(), *b);
    let order: Vec<ObjectKey> = k["reply"]["body"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(key_of)
        .collect();
    let page = r.unwrap();
    assert_eq!(page.cursor.as_deref(), Some(cursor.as_str()));
    assert_eq!((page.keys, page.next), (order.clone(), None));

    // 14: the get of that page's keys; the reply streams to the sink
    let g = &st[14];
    let b = &g["request"]["body"];
    let get = GetRequest {
        cursor: None,
        keys: b["keys"].as_array().unwrap().iter().map(key_of).collect(),
        purpose: StreamPurpose::ViewHistory,
        root: key_of(&b["root"]),
    };
    assert_eq!(get.keys, order);
    assert_eq!(g["reply"]["content_type"], "application/octet-stream");
    let len = g["reply"]["body"]["bytes"].as_u64().unwrap();
    let batch = vec![7u8; len as usize];
    let mut sink = Vec::new();
    let (r, req) = served(&mut s, binary(&batch), || {
        hub.wire.get(&cx, &get, &mut sink, len)
    });
    matches_request(&req, g);
    assert_eq!(serde_json::from_slice::<Value>(&req.body).unwrap(), *b);
    assert_eq!(r.unwrap(), len);
    assert_eq!(sink, batch);
    assert_eq!(s.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// Fixture v5: the dump step (D-7CDEQ) and the restore's writes (D-J3YA0)
// ---------------------------------------------------------------------------------------------

/// The dump id the tests send in place of the fixture's `<dump>`: printable ASCII the client
/// never parses.
const DUMP_ID: &str = "dmp_01J9 x/y?z=1";

fn fixture_v5() -> Value {
    serde_json::from_slice(FIXTURE_V5).unwrap()
}

/// The fixture's request `s` with its `<dump>` in path and body as `id`.
fn with_dump(s: &Value, id: &str) -> Value {
    serde_json::from_str(&s.to_string().replace("<dump>", id)).unwrap()
}

/// A binary reply of `body`, as the dump step's success.
fn binary(body: &[u8]) -> Reply {
    Reply::with_headers(
        200,
        &[
            "content-type: application/octet-stream".into(),
            format!("content-length: {}", body.len()),
            "connection: close".into(),
        ],
        body,
    )
}

/// The client's write of the fixture's restore or view write body `b`: every member as given.
fn restore_write_of(b: &Value) -> SyncWrite {
    assert!(b["gate"].is_null() && b["render_inputs"].is_null(), "{b}");
    SyncWrite {
        expected: (!b["expected"].is_null()).then(|| key_of(&b["expected"])),
        gate: None,
        kind: match b["kind"].as_str().unwrap() {
            "restore" => WriteKind::Restore,
            "view" => WriteKind::View,
            other => panic!("{other}"),
        },
        push: b["push"].as_str().unwrap().into(),
        render_inputs: None,
        tags: b["tags"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| WriteTag {
                name: t["name"].as_str().unwrap().into(),
                disagreements: vec![],
            })
            .collect(),
        view: b["view"].as_str().map(str::to_string),
    }
}

/// Fixture v5 (rdyhub b5ccd503; D-7CDEQ, D-H0BZN, D-J3YA0): the dump of a hub repo and the
/// restore from a dump, with nothing left not served. The dump step: the state step first (its
/// additive members ignored, D-N8PR2), then `POST <base>/dump` with the id as given and the sync
/// headers; the binary body streams to the sink whole; another account's dump is the hub's
/// `E_HUB_NOT_FOUND`. The hub operations `dumps.create` and `dumps.show` are the hub's API, which
/// the client does not call. The restore's steps: each put and write body is the client's
/// encoding of the fixture's, member for member (a restore and its view writes send no gate and
/// no render inputs), each reply decodes, and the refusals keep the hub's words, request id and
/// wait.
#[test]
fn scc8_wire_fixture_v5_dump_and_restore() {
    assert_eq!(sha256(FIXTURE_V5), FIXTURE_V5_SHA256);
    let f = fixture_v5();
    assert_eq!(f["fixture"], "sync-client-wire");
    assert_eq!(f["version"], 5);
    assert_eq!(f["media_type"], SYNC_MEDIA_TYPE);
    assert_eq!(
        f["not_served"],
        json!([]),
        "v5 serves every case v4 left out"
    );
    let st: Vec<Value> = f["steps"].as_array().unwrap().clone();
    let named: Vec<&str> = st.iter().map(|s| s["step"].as_str().unwrap()).collect();
    assert_eq!(
        named,
        [
            "state",
            "dumps.create",
            "dumps.show",
            "dump",
            "dump",
            "put",
            "write",
            "write",
            "outcome",
            "write",
            "write",
            "write",
            "put",
            "write"
        ]
    );
    // the hub's API steps: no sync path, so no client step sends them
    for i in [1, 2] {
        assert!(
            st[i]["request"]["path"]
                .as_str()
                .unwrap()
                .starts_with("/api/v1/")
        );
    }

    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();

    // 0: state, the client's request; the reply's members beyond the client's are ignored
    let plain = SyncStateRequest::new(&cx.claim);
    let (r, req) = served(&mut s, reply_of(&st[0]), || hub.wire.state(&cx, &plain));
    matches_request(&req, &st[0]);
    let state = r.unwrap();
    let rep = &st[0]["reply"]["body"];
    assert_eq!(state.canon, Some(key_of(&rep["canon"]).hash));
    assert_eq!(
        state.repo_id.map(|r| r.to_string()).as_deref(),
        rep["repo_id"].as_str()
    );
    assert_eq!(state.min_rdy.as_deref(), Some("0.59.0"));
    check_minimum(&state, "acme/docs").unwrap();

    // 3: the dump step; the id is sent as given, the body streams to the sink
    let d = with_dump(&st[3], DUMP_ID);
    let len = d["reply"]["body"]["bytes"].as_u64().unwrap();
    let body: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let request = DumpRequest {
        dump: DUMP_ID.into(),
    };
    let mut sink = Vec::new();
    let (r, req) = served(&mut s, binary(&body), || {
        hub.wire.dump(&cx, &request, &mut sink, u64::MAX)
    });
    assert_eq!(req.method, "POST");
    assert_eq!(req.target, "/sync/acme/docs/dump");
    for (name, value) in d["request"]["headers"].as_object().unwrap() {
        let value = value.as_str().unwrap().replace("<token>", ACCESS);
        assert_eq!(req.header(name), Some(value.as_str()), "{name}");
    }
    assert_eq!(
        serde_json::from_slice::<Value>(&req.body).unwrap(),
        d["request"]["body"]
    );
    assert_eq!(r.unwrap(), len);
    assert_eq!(sink, body);
    assert_eq!(d["reply"]["content_type"], "application/octet-stream");

    // 4: another account's dump is the hub's E_HUB_NOT_FOUND, with its words and request id
    let refusal = with_dump(&st[4], DUMP_ID);
    let mut sink = Vec::new();
    let (r, _) = served(&mut s, reply_of(&refusal), || {
        hub.wire.dump(&cx, &request, &mut sink, u64::MAX)
    });
    matches_refusal(&err(r), &refusal);
    assert!(sink.is_empty());

    // 5, 12: a restore's batch put under its push id; 12 is the hub's refusal of another project
    let put = &st[5];
    let p = put["request"]["path"].as_str().unwrap();
    let push = p.rsplit_once("push=").unwrap().1;
    let len = put["request"]["body"]["bytes"].as_u64().unwrap();
    let batch = vec![0u8; len as usize];
    let (r, req) = served(&mut s, reply_of(put), || {
        hub.wire.put(&cx, push, &mut &batch[..], len)
    });
    assert_eq!(req.target, p.replace("/acme/empty/", "/acme/docs/"));
    let rep = &put["reply"]["body"];
    assert_eq!(
        r.unwrap(),
        ObjectPut {
            records: rep["records"].as_u64().unwrap(),
            bytes: rep["bytes"].as_u64().unwrap()
        }
    );
    let other = &st[12];
    let p = other["request"]["path"].as_str().unwrap();
    let push = p.rsplit_once("push=").unwrap().1;
    let len = other["request"]["body"]["bytes"].as_u64().unwrap();
    let (r, _) = served(&mut s, reply_of(other), || {
        hub.wire
            .put(&cx, push, &mut &vec![0u8; len as usize][..], len)
    });
    matches_refusal(&err(r), other);

    // 6, 7, 9, 10, 11: the restore's writes and its view writes, taken
    for i in [6, 7, 9, 10, 11] {
        let w = &st[i];
        let b = &w["request"]["body"];
        let (r, req) = served(&mut s, reply_of(w), || {
            hub.wire.write(&cx, &restore_write_of(b))
        });
        for (name, value) in w["request"]["headers"].as_object().unwrap() {
            let value = value.as_str().unwrap().replace("<token>", ACCESS);
            assert_eq!(req.header(name), Some(value.as_str()), "step {i}: {name}");
        }
        assert_eq!(
            serde_json::from_slice::<Value>(&req.body).unwrap(),
            *b,
            "step {i}"
        );
        let rep = &w["reply"]["body"];
        let got = r.unwrap();
        assert_eq!(
            (got.outcome, got.tip, got.request, got.min_rdy_raised),
            (
                WriteOutcome::Taken,
                Some(key_of(&rep["tip"])),
                None,
                rep["min_rdy_raised"].as_bool().unwrap()
            ),
            "step {i}"
        );
    }
    // 8: the outcome of the restore into content: taken, of the kind restore
    let o = &st[8];
    let push = o["request"]["body"]["push"].as_str().unwrap();
    let (r, req) = served(&mut s, reply_of(o), || hub.wire.outcome(&cx, push));
    assert_eq!(
        serde_json::from_slice::<Value>(&req.body).unwrap(),
        o["request"]["body"]
    );
    let got = r.unwrap();
    assert_eq!(
        got.outcome,
        LookupOutcome::Taken {
            tip: key_of(&o["reply"]["body"]["tip"])
        }
    );
    assert_eq!(got.kind.as_deref(), Some("restore"));
    // 13: a restore while the install is read-only: the hub's words, request id and wait
    let w = &st[13];
    let e = refused(
        served(&mut s, reply_of(w), || {
            hub.wire
                .write(&cx, &restore_write_of(&w["request"]["body"]))
        })
        .0,
    );
    matches_refusal(&e, w);
    assert_eq!(s.finish(), 0);
}

/// scc8 (D-7CDEQ): the dump fetch runs discovery and the state step first, then the dump step
/// with the id unchanged, on the machine's sign-in (the sync service's credential, never a
/// token of the call), and places the checked file. Over the real wire, a dump step whose sync
/// base is outside the origin fence never connects.
#[test]
fn scc8_dump_fixture_runs_state_before_dump() {
    let e = fake_env(2);
    let (dir, file) = dump_file(&e, "project.rdydump");
    let bytes = std::fs::read(&file).unwrap();
    let fake = sync_env::Hub::new().with_state(|x| x.repo_id = Some(sync_env::repo_of(&e)));
    fake.dumps
        .lock()
        .unwrap()
        .insert(DUMP_ID.into(), bytes.clone());
    let out = dir.path().join("fetched.rdydump");
    let sync = sync_env::Sync::new(&e, &fake);
    let reader = Session::agent("agent:reader".into(), Some("run-r".into()), Role::Reader).unwrap();
    let got = sync
        .service()
        .fetch_dump(&e.engine, &reader, None, DUMP_ID, &out)
        .unwrap();
    assert_eq!(fake.steps(), ["discovery", "state", "dump"]);
    assert_eq!(*fake.dump_ids.lock().unwrap(), [DUMP_ID]);
    assert!(fake.calls().iter().all(|c| c.bearer == sync_env::access()));
    assert_eq!(std::fs::read(&out).unwrap(), bytes);
    assert_eq!(got.bytes, bytes.len() as u64);
    assert_eq!(got.repo_id, sync_env::repo_of(&e));
    assert_eq!(got.out, out.display().to_string());

    // the real wire: a sync base outside the fence is refused before any connection
    let a = Server::start();
    let other = Server::start();
    let hub = Hub::new(&a, &[], &[&other]);
    let cx = hub.cx_with(Some(format!("{}/sync{REPO_PATH}", other.origin())));
    let request = DumpRequest {
        dump: DUMP_ID.into(),
    };
    let e = err(unsent(&[&a, &other], || {
        hub.wire.dump(&cx, &request, &mut Vec::new(), u64::MAX)
    }));
    assert_eq!(e.code, E_UPSTREAM_ORIGIN);
    // an id outside 1 to 256 printable ASCII bytes never leaves
    let cx = hub.cx();
    for bad in [
        String::new(),
        "x".repeat(257),
        "tab\there".into(),
        "é".into(),
    ] {
        let request = DumpRequest { dump: bad };
        let e = err(unsent(&[&a], || {
            hub.wire.dump(&cx, &request, &mut Vec::new(), u64::MAX)
        }));
        assert_eq!(e.code, E_BAD_INPUT);
    }
}

/// scc8 (D-7CDEQ, D-4XHPH): a hub `min_rdy` above this rdy, and a remote whose hub repo holds
/// another project, stop after the state step: no dump step is sent and no file or partial file
/// is made.
#[test]
fn scc8_dump_minimum_and_remote_repo_checks_precede_body() {
    let e = fake_env(1);
    let (dir, file) = dump_file(&e, "project.rdydump");
    let bytes = std::fs::read(&file).unwrap();
    let out = dir.path().join("fetched.rdydump");
    let other_repo = sync_env::repo_of(&fake_env(1));
    for (hub, code) in [
        (
            sync_env::Hub::new().with_state(|x| {
                x.repo_id = Some(sync_env::repo_of(&e));
                x.min_rdy = Some("999.0.0".into());
            }),
            E_STORE_FORMAT,
        ),
        (
            sync_env::Hub::new().with_state(|x| x.repo_id = Some(other_repo)),
            "E_REPO_MISMATCH",
        ),
    ] {
        hub.dumps
            .lock()
            .unwrap()
            .insert(DUMP_ID.into(), bytes.clone());
        let sync = sync_env::Sync::new(&e, &hub);
        let r = sync
            .service()
            .fetch_dump(&e.engine, &sync_env::agent(), None, DUMP_ID, &out);
        assert_eq!(err(r).code, code);
        assert_eq!(hub.steps(), ["discovery", "state"], "{code}");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1, "{code}");
    }
}

/// scc8 (D-47HVF, D-7CDEQ): the hub's refusal of a dump that does not exist, that is not ready or
/// that another account started is the same `E_HUB_NOT_FOUND` (fixture v5), mapped as publish
/// maps it with the hub's words and request id; the fetch then places nothing and leaves no
/// partial file.
#[test]
fn scc8_dump_hub_refusals_keep_mapping() {
    let f = fixture_v5();
    let refusal = with_dump(&f["steps"][4], DUMP_ID);
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let request = DumpRequest {
        dump: DUMP_ID.into(),
    };
    for case in ["missing", "not ready", "another account's"] {
        let (r, _) = served(&mut s, reply_of(&refusal), || {
            hub.wire.dump(&cx, &request, &mut Vec::new(), u64::MAX)
        });
        let e = err(r);
        assert_eq!(e.code, "E_HUB_NOT_FOUND", "{case}");
        matches_refusal(&e, &refusal);
    }
    assert_eq!(s.finish(), 0);

    // through the service: the refusal passes as given, and nothing is placed
    let e = fake_env(1);
    let dir = sync_env::private_dir();
    let out = dir.path().join("fetched.rdydump");
    let fake = sync_env::Hub::new().with_state(|x| x.repo_id = Some(sync_env::repo_of(&e)));
    let sync = sync_env::Sync::new(&e, &fake);
    let r = sync
        .service()
        .fetch_dump(&e.engine, &sync_env::agent(), None, DUMP_ID, &out);
    let got = err(r);
    let want = sync_env::dump_not_found(DUMP_ID);
    assert_eq!(
        (&got.code, &got.message, &got.fix),
        (&want.code, &want.message, &want.fix)
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

/// A full dump of `e`'s project in a new private directory.
fn dump_file(e: &sync_env::Env, name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = sync_env::private_dir();
    let file = dir.path().join(name);
    e.engine.read().dump(&file).unwrap();
    (dir, file)
}

// ---------------------------------------------------------------------------------------------
// r59013: get replies may be zstd
// ---------------------------------------------------------------------------------------------

/// One zstd frame of `body` with its content size and checksum, as a put makes it, whether or not
/// it is smaller than the body.
fn zstd_of(body: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    enc.include_checksum(true).unwrap();
    enc.set_pledged_src_size(Some(body.len() as u64)).unwrap();
    enc.write_all(body).unwrap();
    enc.finish().unwrap()
}

/// A reply of `body` with the coding `coding` (none: identity).
fn coded(status: u16, coding: Option<&str>, body: &[u8]) -> Reply {
    let mut headers = vec![
        "content-type: application/octet-stream".to_string(),
        format!("content-length: {}", body.len()),
        "connection: close".to_string(),
    ];
    if let Some(c) = coding {
        headers.push(format!("content-encoding: {c}"));
    }
    Reply::with_headers(status, &headers, body)
}

/// The complete error of a reply that does not match the client contract.
#[track_caller]
fn assert_protocol(e: &RdyError) {
    assert_eq!(e.code, E_UPSTREAM_PROTOCOL);
    assert_eq!(
        e.message,
        "the hub reply does not match the client contract"
    );
    assert_eq!(e.fix, "check that this rdy version supports the hub's API");
    assert!(e.issues.is_empty(), "{:?}", e.issues);
}

/// D-N8PR2, D-SEGWK: a get offers `Accept-Encoding: zstd` and nothing else changes in its
/// request; an old hub that sends identity is served as before, and a zstd reply counts and
/// delivers its decoded bytes. A dump makes no offer, and the other steps send no header.
#[test]
fn r59013_get_requests_zstd_and_accepts_identity() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let root = key(kinds::LANDING, 1);
    let get = GetRequest {
        cursor: None,
        keys: vec![key(1, 1), key(1, 2)],
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    let dump = DumpRequest {
        dump: "dmp_00000000000000000000000001".into(),
    };
    let batch: Vec<u8> = (0..70_000u32).map(|i| (i % 7) as u8).collect();
    let wire = zstd_of(&batch);
    assert!(wire.len() < batch.len() / 10);

    // an old hub ignores the offer and sends identity: the bytes as they come
    let mut sink = Vec::new();
    let (r, old) = served(&mut s, coded(200, None, &batch), || {
        hub.wire.get(&cx, &get, &mut sink, batch.len() as u64)
    });
    assert_eq!(r.unwrap(), batch.len() as u64);
    assert_eq!(sink, batch);
    assert_eq!(old.method, "POST");
    assert_eq!(old.target, "/sync/acme/docs/objects/get");
    assert_eq!(old.header("accept-encoding"), Some("zstd"));
    assert_eq!(
        old.headers
            .iter()
            .filter(|(n, _)| n == "accept-encoding")
            .count(),
        1
    );
    assert_eq!(old.header("content-encoding"), None, "the request's body");
    // and says identity in so many words
    let mut sink = Vec::new();
    let (r, _) = served(&mut s, coded(200, Some("identity"), &batch), || {
        hub.wire.get(&cx, &get, &mut sink, batch.len() as u64)
    });
    assert_eq!(r.unwrap(), batch.len() as u64);
    assert_eq!(sink, batch);

    // a hub that takes the offer: the decoded bytes, and their count, not the wire's
    let mut sink = Vec::new();
    let (r, new) = served(&mut s, coded(200, Some("zstd"), &wire), || {
        hub.wire.get(&cx, &get, &mut sink, batch.len() as u64)
    });
    assert_eq!(r.unwrap(), batch.len() as u64);
    assert_eq!(sink, batch);
    assert_ne!(batch.len(), wire.len());
    assert_eq!(new.head.replace("zstd", ""), old.head.replace("zstd", ""));
    assert_eq!(new.body, old.body, "the request body is unchanged");
    // the limit counts decoded bytes: a limit under the batch refuses it
    let mut sink = Vec::new();
    let (r, _) = served(&mut s, coded(200, Some("zstd"), &wire), || {
        hub.wire.get(&cx, &get, &mut sink, batch.len() as u64 - 1)
    });
    assert_protocol(&err(r));
    assert!(sink.len() < batch.len());

    // the same request but for the offer: the fixture's get step sent no other header
    let names = |r: &Recorded| -> Vec<String> {
        r.headers
            .iter()
            .map(|(n, _)| n.clone())
            .filter(|n| n != "accept-encoding")
            .collect()
    };

    // a dump makes no offer, takes identity, and refuses a coded reply it did not ask for
    let mut sink = Vec::new();
    let (r, d) = served(&mut s, binary(&batch), || {
        hub.wire.dump(&cx, &dump, &mut sink, u64::MAX)
    });
    assert_eq!(r.unwrap(), batch.len() as u64);
    assert_eq!(sink, batch);
    assert_eq!(d.header("accept-encoding"), None);
    assert_eq!(
        names(&d),
        names(&old),
        "get and dump differ by the offer alone"
    );
    let mut sink = Vec::new();
    let (r, _) = served(&mut s, coded(200, Some("zstd"), &wire), || {
        hub.wire.dump(&cx, &dump, &mut sink, u64::MAX)
    });
    assert_protocol(&err(r));
    assert!(sink.is_empty());

    // no other step offers a coding
    let (_, k) = served(
        &mut s,
        Reply::json(200, r#"{"keys":[],"next":null}"#),
        || {
            hub.wire.known_pull(
                &cx,
                &KnownPull {
                    cursor: None,
                    after: None,
                    base: None,
                    purpose: StreamPurpose::CanonHistory,
                    root,
                },
            )
        },
    );
    assert_eq!(k.header("accept-encoding"), None);
    let (_, p) = served(
        &mut s,
        Reply::json(200, r#"{"records":1,"bytes":1}"#),
        || hub.wire.put(&cx, PUSH, &mut &b"x"[..], 1),
    );
    assert_eq!(p.header("accept-encoding"), None);
    let (_, o) = served(&mut s, Reply::json(200, "{}"), || {
        hub.wire.outcome(&cx, PUSH)
    });
    assert_eq!(o.header("accept-encoding"), None);
    assert_eq!(s.finish(), 0);
}

/// A body of `n` bytes that does not compress.
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

/// The get's errors when its reply is a frame outside the contract: each is the old protocol
/// error, complete, with no bytes counted as a batch.
#[test]
fn r59013_wire_refusals_are_the_protocol_error() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let get = GetRequest {
        cursor: None,
        keys: vec![key(1, 1)],
        purpose: StreamPurpose::CanonHistory,
        root: key(kinds::LANDING, 1),
    };
    let plain = noise(40_000);
    let good = zstd_of(&plain);
    let mut sum = good.clone();
    let last = sum.len() - 1;
    sum[last] ^= 1;
    let mut tail = good.clone();
    tail.extend_from_slice(b"tail");
    let big = zstd_of(&vec![0u8; 4 << 20]);
    let cases: Vec<(&str, Reply)> = vec![
        ("unknown coding", coded(200, Some("gzip"), &good)),
        ("a list", coded(200, Some("zstd, identity"), &good)),
        (
            "truncated",
            coded(200, Some("zstd"), &good[..good.len() - 9]),
        ),
        ("checksum", coded(200, Some("zstd"), &sum)),
        ("trailing", coded(200, Some("zstd"), &tail)),
        ("expansion", coded(200, Some("zstd"), &big)),
        ("a coded refusal", coded(400, Some("zstd"), &good)),
    ];
    for (case, reply) in cases {
        let mut sink = Vec::new();
        let (r, _) = served(&mut s, reply, || {
            hub.wire.get(&cx, &get, &mut sink, 1 << 20)
        });
        assert_protocol(&err(r));
        assert!(sink.len() <= 1 << 20, "{case}");
    }
    assert_eq!(s.finish(), 0);
}

/// A get over the wire that serves each batch as the hub's own export, coded as zstd through the
/// real HTTPS wire, and everything else from the fake hub.
struct ZstdRelay<'a> {
    fake: &'a sync_env::Hub,
    http: Hub,
    server: std::sync::Mutex<Server>,
    /// When there, the one write goes over HTTP and gets this answer.
    write_answer: std::sync::Mutex<Option<Reply>>,
}

impl SyncWire for ZstdRelay<'_> {
    fn discovery(
        &self,
        cx: &UploadContext,
        remote: &str,
    ) -> Result<rdy_engine::hub_publish_wire::Discovery, RdyError> {
        self.fake.discovery(cx, remote)
    }

    fn state(
        &self,
        cx: &UploadContext,
        request: &SyncStateRequest,
    ) -> Result<rdy_engine::hub_sync_wire::SyncState, RdyError> {
        self.fake.state(cx, request)
    }

    fn known(
        &self,
        cx: &UploadContext,
        push: &str,
        keys: &[ObjectKey],
    ) -> Result<Vec<ObjectKey>, RdyError> {
        self.fake.known(cx, push, keys)
    }

    fn put(
        &self,
        cx: &UploadContext,
        push: &str,
        body: &mut dyn std::io::Read,
        len: u64,
    ) -> Result<ObjectPut, RdyError> {
        self.fake.put(cx, push, body, len)
    }

    fn known_pull(
        &self,
        cx: &UploadContext,
        request: &KnownPull,
    ) -> Result<rdy_engine::hub_sync_wire::KnownPage, RdyError> {
        self.fake.known_pull(cx, request)
    }

    fn get(
        &self,
        cx: &UploadContext,
        request: &GetRequest,
        sink: &mut dyn std::io::Write,
        limit: u64,
    ) -> Result<u64, RdyError> {
        let mut plain = Vec::new();
        self.fake.get(cx, request, &mut plain, u64::MAX)?;
        {
            let mut s = self.server.lock().unwrap();
            s.reply(coded(200, Some("zstd"), &zstd_of(&plain)));
            s.accept_n(1);
        }
        self.http.wire.get(&self.http.cx(), request, sink, limit)
    }

    fn write(
        &self,
        cx: &UploadContext,
        request: &SyncWrite,
    ) -> Result<rdy_engine::hub_sync_wire::WriteReply, WriteFailure> {
        let Some(reply) = self.write_answer.lock().unwrap().take() else {
            return self.fake.write(cx, request);
        };
        let mut s = self.server.lock().unwrap();
        s.reply(reply);
        s.accept_n(1);
        self.http.wire.write(&self.http.cx(), request)
    }

    fn outcome(
        &self,
        cx: &UploadContext,
        push: &str,
    ) -> Result<rdy_engine::hub_sync_wire::OutcomeReply, RdyError> {
        self.fake.outcome(cx, push)
    }

    fn settings(
        &self,
        cx: &UploadContext,
    ) -> Result<rdy_engine::hub_sync_wire::SettingsBundle, RdyError> {
        self.fake.settings(cx)
    }

    fn dump(
        &self,
        cx: &UploadContext,
        request: &DumpRequest,
        sink: &mut dyn std::io::Write,
        limit: u64,
    ) -> Result<u64, RdyError> {
        self.fake.dump(cx, request, sink, limit)
    }
}

/// A pull from the fake hub's history whose gets come as zstd through the wire.
fn pull_through_zstd(
    e: &sync_env::Env,
    fake: &sync_env::Hub,
) -> (Result<rdy_engine::hub_sync::PullOutcome, RdyError>, usize) {
    let server = Server::start();
    let relay = ZstdRelay {
        fake,
        http: Hub::new(&server, &[], &[]),
        server: std::sync::Mutex::new(server),
        write_answer: Default::default(),
    };
    let sync = sync_env::Sync::new(e, fake);
    let service = rdy_engine::hub_sync::SyncService::new(
        &e.project,
        &e.user_file,
        &sync.api,
        &sync.clock,
        &relay,
        &sync.renderer,
    );
    let r = service.pull(&e.engine, &sync_env::founder(), PullRequest::default());
    let server = relay.server.into_inner().unwrap();
    let seen = server.requests();
    assert!(
        seen.iter()
            .all(|q| q.header("accept-encoding") == Some("zstd")),
        "every get offers zstd"
    );
    assert_eq!(server.finish(), 0);
    (r, seen.len())
}

/// D-SEGWK: a batch that arrives as zstd is the batch: the same checks run on the decoded bytes,
/// so a good history lands as it does with identity replies, and a wrong object hash, an invalid
/// block or a bad trailer inside a correct frame fails with the error the same bytes give
/// without zstd, at the same position, with nothing placed.
#[test]
fn r59013_bad_record_inside_good_zstd_still_fails() {
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    for i in 0..6 {
        sync_env::write_in(&hub_store, "drafts", &format!("draft-{i}"));
    }
    let later = sync_env::land_in(&hub_store, "later");
    let hub_read = hub_store.read();
    let mut whole = Vec::new();
    rdy_engine::stream_export::write_history(
        &hub_read,
        StreamPurpose::CanonHistory,
        later,
        None,
        &BTreeSet::new(),
        &mut whole,
    )
    .unwrap();

    // each bad batch: the error is the identity error, whichever the coding
    let flip = |at: usize| {
        let mut b = whole.clone();
        b[at] ^= 0x55;
        b
    };
    let mut bad: Vec<(&str, Vec<u8>)> = vec![
        ("a flipped byte early", flip(whole.len() / 5)),
        ("a flipped byte late", flip(whole.len() - whole.len() / 5)),
        ("a bad trailer", whole[..whole.len() - 3].to_vec()),
        ("a byte past the trailer", {
            let mut b = whole.clone();
            b.push(0);
            b
        }),
        ("not a batch", b"not a stream of records".to_vec()),
    ];
    // a batch of another purpose, whose records are right
    let view = hub_read.view_head("drafts").unwrap().head;
    let mut other = Vec::new();
    rdy_engine::stream_export::write_history(
        &hub_read,
        StreamPurpose::ViewHistory,
        view,
        None,
        &BTreeSet::new(),
        &mut other,
    )
    .unwrap();
    bad.push(("another purpose", other));
    let mut codes = BTreeSet::new();
    for (case, bytes) in bad {
        let plain = {
            let fake = sync_env::Hub::new();
            fake.serve(hub_store.read());
            fake.state.lock().unwrap().canon = Some(later);
            *fake.get_bytes.lock().unwrap() = Some(bytes.clone());
            let x = err(sync_env::Sync::new(&e, &fake).pull(PullRequest::default()));
            assert_eq!(sync_env::canon_of(&e, "shared"), None, "{case}");
            x
        };
        let zstd = {
            let fake = sync_env::Hub::new();
            fake.serve(hub_store.read());
            fake.state.lock().unwrap().canon = Some(later);
            *fake.get_bytes.lock().unwrap() = Some(bytes);
            let (r, gets) = pull_through_zstd(&e, &fake);
            assert_eq!(gets, 1, "{case}: the first batch ends the pull");
            assert_eq!(sync_env::canon_of(&e, "shared"), None, "{case}");
            assert!(
                !e.engine
                    .read()
                    .reader()
                    .has_kind(kinds::LANDING, &later)
                    .unwrap(),
                "{case}"
            );
            err(r)
        };
        assert_eq!(
            (&zstd.code, &zstd.message, &zstd.fix),
            (&plain.code, &plain.message, &plain.fix),
            "{case}"
        );
        codes.insert(plain.code);
    }
    // the checker reached its own errors, not only the wire's
    assert!(codes.contains(E_BAD_RECORD), "{codes:?}");

    // the good history, as zstd, into the same engine: it lands, as an identity pull of it does
    let fake = sync_env::Hub::new();
    fake.serve(hub_store.read());
    fake.state.lock().unwrap().canon = Some(later);
    let (r, gets) = pull_through_zstd(&e, &fake);
    r.unwrap();
    assert!(gets >= 1);
    assert_eq!(
        sync_env::canon_of(&e, "shared").unwrap().fetched,
        Some(later)
    );
    let want = fake.history(StreamPurpose::CanonHistory, later, None);
    let got = e.engine.read();
    for k in &want {
        assert!(got.reader().has_kind(k.kind, &k.hash).unwrap(), "{k:?}");
    }
    drop(got);
}

/// The guards of a streamed get that a coding does not touch: a refusal is identity JSON that the
/// token scan still reads, the wrong status and a redirect keep their errors, and a lost
/// connection stays a transport failure. The fixtures' faults are deterministic replies, never a
/// clock.
#[test]
fn r59013_error_token_and_deadline_guards_remain() {
    let f = fixture_v2();
    let st = f["steps"].as_array().unwrap();
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let get = GetRequest {
        cursor: None,
        keys: vec![key(1, 1)],
        purpose: StreamPurpose::CanonHistory,
        root: key(kinds::LANDING, 1),
    };
    let call = |s: &mut Server, reply: Reply| {
        let mut sink = Vec::new();
        let (r, _) = served(s, reply, || hub.wire.get(&cx, &get, &mut sink, 1 << 20));
        (r, sink)
    };

    // the hub's refusal, identity JSON, is read as ever
    let (r, sink) = call(&mut s, reply_of(&st[17]));
    matches_refusal(&err(r), &st[17]);
    assert!(sink.is_empty());
    // with the token (or a token prefix) in a member the client ignores, the body is discarded
    let body = st[17]["reply"]["body"].clone();
    for extra in [
        json!({"note": ACCESS}),
        json!({"note": {"deep": ["rdyh_r_x"]}}),
        json!({"rdyh_a_key": 1}),
    ] {
        let mut v = body.clone();
        for (k, m) in extra.as_object().unwrap() {
            v[k] = m.clone();
        }
        let status = st[17]["reply"]["status"].as_u64().unwrap() as u16;
        let (r, sink) = call(&mut s, Reply::json(status, &v.to_string()));
        assert_protocol(&err(r));
        assert!(sink.is_empty());
    }
    // a coded refusal is not read, and does not echo its bytes
    let coded_refusal = zstd_of(body.to_string().as_bytes());
    let status = st[17]["reply"]["status"].as_u64().unwrap() as u16;
    let (r, _) = call(&mut s, coded(status, Some("zstd"), &coded_refusal));
    assert_protocol(&err(r));
    // the wrong success status, and a redirect
    for status in [201u16, 202, 204] {
        let (r, sink) = call(&mut s, coded(status, None, b"batch"));
        assert_eq!(err(r).code, E_UPSTREAM_PROTOCOL, "{status}");
        assert!(sink.is_empty());
    }
    let (r, sink) = call(
        &mut s,
        Reply::with_headers(
            302,
            &[
                "location: https://elsewhere.invalid/".to_string(),
                "content-length: 0".to_string(),
                "connection: close".to_string(),
            ],
            b"",
        ),
    );
    assert_protocol(&err(r));
    assert!(sink.is_empty());
    // a connection that dies before the reply, and one that dies in it
    let (r, _) = call(&mut s, Reply::Close);
    let e = err(r);
    assert_eq!(e.code, rdy_engine::upstream_transport().code);
    let good = zstd_of(&noise(10_000));
    let (r, _) = call(
        &mut s,
        Reply::with_headers(
            200,
            &[
                "content-encoding: zstd".to_string(),
                format!("content-length: {}", good.len() + 50),
                "connection: close".to_string(),
            ],
            &good,
        ),
    );
    assert_eq!(err(r).code, rdy_engine::upstream_transport().code);
    assert_eq!(s.finish(), 0);
}

/// A get that the hub refuses over its cap names the cap in the error object's `args` member as
/// `get_batch_bytes`, a decimal string of a u64 from 1. The wire reads that one member into
/// `hub_get_cap` for code `E_HUB_VALIDATION`; every other shape of `args`, a missing or null one
/// and another code leave it unset, and the refusal's code, message, fix and request id are what
/// they are without `args`.
#[test]
fn r59023_wire_reads_the_cap_marker_from_args() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let get = GetRequest {
        cursor: None,
        keys: vec![key(1, 1)],
        purpose: StreamPurpose::CanonHistory,
        root: key(kinds::LANDING, 1),
    };
    let message = "the records you asked for are larger than 41943040 bytes";
    let fix = "ask for fewer keys in each get";
    let body = |code: &str, args: Option<&str>| {
        let args = args.map(|a| format!(r#","args":{a}"#)).unwrap_or_default();
        format!(
            r#"{{"code":"{code}","message":"{message}","fix":"{fix}","issues":[],"request_id":"req_0001"{args}}}"#
        )
    };
    let marker = r#"{"get_batch_bytes":"41943040"}"#;
    let cases: [(&str, Option<&str>, Option<u64>); 17] = [
        ("E_HUB_VALIDATION", Some(marker), Some(41_943_040)),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":"1","other":"x"}"#),
            Some(1),
        ),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":"18446744073709551615"}"#),
            Some(u64::MAX),
        ),
        ("E_HUB_VALIDATION", None, None),
        ("E_HUB_VALIDATION", Some("null"), None),
        ("E_HUB_VALIDATION", Some(r#""41943040""#), None),
        ("E_HUB_VALIDATION", Some("41943040"), None),
        ("E_HUB_VALIDATION", Some("[]"), None),
        ("E_HUB_VALIDATION", Some("{}"), None),
        ("E_HUB_VALIDATION", Some(r#"{"get_batch_bytes":"0"}"#), None),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":"abc"}"#),
            None,
        ),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":"-5"}"#),
            None,
        ),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":"18446744073709551616"}"#),
            None,
        ),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":41943040}"#),
            None,
        ),
        (
            "E_HUB_VALIDATION",
            Some(r#"{"get_batch_bytes":null}"#),
            None,
        ),
        ("E_HUB_STREAM_INVALID", Some(marker), None),
        ("E_HUB_KEY_LIMIT", Some(marker), None),
    ];
    for (code, args, want) in cases {
        let (r, _) = served(&mut s, Reply::json(422, &body(code, args)), || {
            hub.wire.get(&cx, &get, &mut Vec::new(), 1 << 20)
        });
        let e = err(r);
        let name = format!("{code} {args:?}");
        assert_eq!(e.hub_get_cap, want, "{name}");
        // the same refusal as without `args`
        assert_eq!(e.code, code, "{name}");
        assert_eq!(
            (e.message.as_str(), e.fix.as_str()),
            (message, fix),
            "{name}"
        );
        assert!(
            e.issues.iter().any(|i| i.message == "hub request req_0001"),
            "{name}: {:?}",
            e.issues
        );
    }
    assert_eq!(s.finish(), 0);
}

/// A busy refusal of the outcome lookup keeps the hub's validated `retry_after` as typed
/// metadata beside the unchanged issue, and the metadata never reaches the serialized error. Every
/// reply the decoder refuses stays the protocol error: a missing, zero, string, negative or
/// over-limit wait, a duplicated member, a reply past the reply cap and a token echo. The
/// maximum wait survives whole; the polling clamp to 5 seconds is pinned in the library tests.
#[test]
fn r59016_retry_metadata_keeps_wire_guards() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let body = |retry: &str, message: &str| {
        format!(
            r#"{{"code":"E_HUB_BUSY","message":"{message}","fix":"wait","issues":[],"request_id":"req_0001"{retry}}}"#
        )
    };
    // valid: the typed wait and the issue beside the same words as before
    for n in [1u64, 7, 31_536_000] {
        let retry = format!(r#","retry_after":{n}"#);
        let (r, _) = served(&mut s, Reply::json(503, &body(&retry, "busy")), || {
            hub.wire.outcome(&cx, PUSH)
        });
        let e = err(r);
        assert_eq!(e.code, "E_HUB_BUSY");
        assert_eq!((e.message.as_str(), e.fix.as_str()), ("busy", "wait"));
        assert_eq!(e.upstream_retry_after, Some(n));
        let wait = format!("retry after {n} seconds");
        assert!(e.issues.iter().any(|i| i.message == wait), "{:?}", e.issues);
        assert!(
            e.issues.iter().any(|i| i.message == "hub request req_0001"),
            "{:?}",
            e.issues
        );
        // the serialized error is what it was before the metadata
        let sent = serde_json::to_value(&e).unwrap();
        assert!(sent.get("upstream_retry_after").is_none(), "{sent}");
        let mut bare = e.clone();
        bare.upstream_retry_after = None;
        assert_eq!(sent, serde_json::to_value(&bare).unwrap());
    }
    // refused: the body is discarded whole and no metadata survives
    let over = format!(
        "{}{}",
        body("", "busy"),
        " ".repeat(REPLY_BYTES + 1 - body("", "busy").len())
    );
    let echo = body(r#","retry_after":3"#, ACCESS);
    let cases: Vec<(&str, String)> = vec![
        ("missing", body("", "busy")),
        ("null", body(r#","retry_after":null"#, "busy")),
        ("zero", body(r#","retry_after":0"#, "busy")),
        ("string", body(r#","retry_after":"3""#, "busy")),
        ("negative", body(r#","retry_after":-1"#, "busy")),
        ("fraction", body(r#","retry_after":1.5"#, "busy")),
        ("over the limit", body(r#","retry_after":31536001"#, "busy")),
        (
            "duplicate",
            body(r#","retry_after":1,"retry_after":2"#, "busy"),
        ),
        ("oversized", over),
        ("token echo", echo),
    ];
    for (name, reply) in cases {
        let (r, _) = served(&mut s, Reply::json(503, &reply), || {
            hub.wire.outcome(&cx, PUSH)
        });
        let e = err(r);
        assert_eq!(e.code, E_UPSTREAM_PROTOCOL, "{name}");
        assert_eq!(e.upstream_retry_after, None, "{name}");
    }
    assert_eq!(s.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// r6805: the pull cursor (D-5Y276, rdyhub-design D-F1GAV)
// ---------------------------------------------------------------------------------------------

/// The cursor record of remote `shared` in `e`'s project, as the file holds it.
fn kept_cursor(e: &sync_env::Env) -> Option<String> {
    let rdy = e.project.join(".rdy");
    rdy_engine::hub_cursor::read(&rdy, "shared", &e.url, sync_env::repo_of(e))
}

/// A served hub that gives cursors, over a copy of `e`'s project with one more landing, and
/// known pages of `page` keys.
fn cursor_hub(
    e: &sync_env::Env,
    page: usize,
) -> (tempfile::TempDir, rdy_engine::Local, sync_env::Hub) {
    let (dir, store) = sync_env::copy_project(e);
    let later = sync_env::land_in(&store, "later");
    let fake = sync_env::Hub::new();
    fake.give_cursors();
    fake.serve(store.read());
    fake.state.lock().unwrap().canon = Some(later);
    *fake.page.lock().unwrap() = page;
    (dir, store, fake)
}

/// Lands one more doc on the hub's store and serves it as hub canon.
fn hub_lands(store: &rdy_engine::Local, fake: &sync_env::Hub, name: &str) -> Hash {
    let tip = sync_env::land_in(store, name);
    fake.serve(store.read());
    fake.state.lock().unwrap().canon = Some(tip);
    tip
}

/// r6805 (D-F1GAV): the cursor members of the known pull form and the get, as the wire sends
/// and reads them.
///
/// The requests are the fixture's with `cursor` added between `base` and `purpose` (and first in
/// a get), and without it when the client keeps none. The known reply's cursor is base64url with
/// no padding: core's 93 bytes are 124 characters. Omitted or null, the page carries none; a
/// padded, malformed, empty or oversized one is the hub's protocol error. Through the exchange:
/// a hub that gives none (an older one) never gets one; a kept cursor goes unchanged on every
/// page and get of the canon pull; pages that disagree on the cursor refuse the exchange and keep
/// the old cache; a well-encoded cursor the hub does not trust gives the full walk with no error;
/// and a hub that refuses the member (`E_HUB_BAD_INPUT`, a rollback) makes the client drop it and
/// pull once more in full.
#[test]
fn r6805_wire_cursor_contract() {
    use rdy_engine::hub_cursor::{MAX_CURSOR_CHARS, decode_cursor, encode_cursor};
    // the fixture's cursor: 124 characters, core's 93 bytes, cursor version 1
    let f = fixture_v2();
    let st = f["steps"].as_array().unwrap().clone();
    let k = &st[14];
    let fixture_cursor = k["reply"]["body"]["cursor"].as_str().unwrap().to_string();
    assert_eq!(fixture_cursor.len(), 124);
    let raw = decode_cursor(&fixture_cursor).unwrap();
    assert_eq!((raw.len(), raw[0]), (93, 1));
    assert_eq!(encode_cursor(&raw), fixture_cursor);

    // the request without and with the cursor, exactly
    let b = &k["request"]["body"];
    let root = key_of(&b["root"]);
    let mut pull = KnownPull {
        after: None,
        base: None,
        cursor: None,
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    // the client's own spelling of a key: kind, then hash
    let root_json = serde_json::to_string(&root).unwrap();
    assert_eq!(
        serde_json::to_string(&pull).unwrap(),
        format!(r#"{{"after":null,"base":null,"purpose":"canon_history","root":{root_json}}}"#)
    );
    assert_eq!(serde_json::to_value(&pull).unwrap(), *b);
    pull.cursor = Some(fixture_cursor.clone());
    assert_eq!(
        serde_json::to_string(&pull).unwrap(),
        format!(
            r#"{{"after":null,"base":null,"cursor":"{fixture_cursor}","purpose":"canon_history","root":{root_json}}}"#
        )
    );
    let get = GetRequest {
        cursor: Some(fixture_cursor.clone()),
        keys: vec![root],
        purpose: StreamPurpose::CanonHistory,
        root,
    };
    assert_eq!(
        serde_json::to_string(&get).unwrap(),
        format!(
            r#"{{"cursor":"{fixture_cursor}","keys":[{root_json}],"purpose":"canon_history","root":{root_json}}}"#
        )
    );
    let none = GetRequest {
        cursor: None,
        ..get.clone()
    };
    assert!(!serde_json::to_string(&none).unwrap().contains("cursor"));

    // over the wire: the request bodies as sent, and the reply members as read
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let (r, req) = served(&mut s, reply_of(k), || hub.wire.known_pull(&cx, &pull));
    matches_request(&req, k);
    let mut want = b.clone();
    want["cursor"] = json!(fixture_cursor);
    assert_eq!(serde_json::from_slice::<Value>(&req.body).unwrap(), want);
    assert_eq!(r.unwrap().cursor.as_deref(), Some(fixture_cursor.as_str()));
    let (r, req) = served(&mut s, binary(&[7]), || {
        hub.wire.get(&cx, &get, &mut Vec::new(), 1 << 20)
    });
    assert_eq!(r.unwrap(), 1);
    let mut want = serde_json::to_value(&none).unwrap();
    want["cursor"] = json!(fixture_cursor);
    assert_eq!(serde_json::from_slice::<Value>(&req.body).unwrap(), want);
    let page_with = |cursor: Option<Value>| {
        let mut body = k["reply"]["body"].clone();
        match cursor {
            Some(c) => body["cursor"] = c,
            None => {
                body.as_object_mut().unwrap().remove("cursor");
            }
        }
        Reply::json(200, &body.to_string())
    };
    let longest = "A".repeat(MAX_CURSOR_CHARS);
    for (case, cursor, want) in [
        ("omitted", None, Ok(None)),
        ("null", Some(Value::Null), Ok(None)),
        (
            "1024 characters",
            Some(json!(longest)),
            Ok(Some(longest.clone())),
        ),
        ("padded", Some(json!("AAE=")), Err(())),
        ("padding alone", Some(json!("AA==")), Err(())),
        ("not base64url", Some(json!("AA+/")), Err(())),
        ("a space", Some(json!("AA A")), Err(())),
        ("empty", Some(json!("")), Err(())),
        ("no bytes encode to it", Some(json!("AAAAA")), Err(())),
        (
            "1025 characters",
            Some(json!("A".repeat(MAX_CURSOR_CHARS + 1))),
            Err(()),
        ),
        ("a number", Some(json!(5)), Err(())),
    ] {
        let (r, _) = served(&mut s, page_with(cursor), || {
            hub.wire.known_pull(&cx, &pull)
        });
        match (r, want) {
            (Ok(page), Ok(c)) => assert_eq!(page.cursor, c, "{case}"),
            (Err(e), Err(())) => assert_eq!(e.code, E_UPSTREAM_PROTOCOL, "{case}"),
            (r, _) => panic!("{case}: {r:?}"),
        }
    }
    assert_eq!(s.finish(), 0);

    // an older hub gives no cursor: no request ever carries one, and nothing is kept
    let e = fake_env(2);
    let (_d, store, fake) = cursor_hub(&e, 2);
    *fake.cursors.lock().unwrap() = false;
    let sync = sync_env::Sync::new(&e, &fake);
    sync.pull(PullRequest::default()).unwrap();
    hub_lands(&store, &fake, "older");
    sync.pull(PullRequest::default()).unwrap();
    assert!(fake.sent_cursors().iter().all(Option::is_none));
    assert!(fake.gets.lock().unwrap().iter().all(|g| g.cursor.is_none()));
    assert_eq!(kept_cursor(&e), None);

    // a hub that gives one: the first pull sends none and keeps the hub's
    let e = fake_env(2);
    let (_d, store, fake) = cursor_hub(&e, 2);
    let sync = sync_env::Sync::new(&e, &fake);
    sync.pull(PullRequest::default()).unwrap();
    assert!(fake.sent_cursors().iter().all(Option::is_none));
    let first = kept_cursor(&e).expect("the complete pull kept the hub's cursor");
    assert_eq!(first.len(), 124);
    // the next pull pages: every page and get carries the kept cursor, unchanged
    hub_lands(&store, &fake, "next-a");
    hub_lands(&store, &fake, "next-b");
    fake.pulls.lock().unwrap().clear();
    fake.gets.lock().unwrap().clear();
    sync.pull(PullRequest::default()).unwrap();
    let sent = fake.sent_cursors();
    assert!(sent.len() > 1, "the pull pages: {sent:?}");
    assert!(sent.iter().all(|c| c.as_deref() == Some(first.as_str())));
    let gets = fake.gets.lock().unwrap().clone();
    assert!(!gets.is_empty());
    assert!(
        gets.iter()
            .all(|g| g.cursor.as_deref() == Some(first.as_str()))
    );
    let second = kept_cursor(&e).unwrap();
    assert_ne!(
        second, first,
        "the complete pull keeps the new snapshot's cursor"
    );

    // pages that disagree on the cursor, or on its presence, refuse the exchange; the old
    // cache stays
    for (n, other) in [(2, Some(encode_cursor(&[9u8; 93]))), (2, None)] {
        hub_lands(&store, &fake, &format!("disagree-{}", other.is_some()));
        let at = fake.steps().iter().filter(|s| **s == "known_pull").count();
        fake.page_cursors
            .lock()
            .unwrap()
            .insert(at + n, other.clone());
        let x = err(sync.pull(PullRequest::default()));
        assert_eq!(x.code, E_UPSTREAM_PROTOCOL, "{other:?}");
        assert_eq!(kept_cursor(&e).as_deref(), Some(second.as_str()));
        fake.page_cursors.lock().unwrap().clear();
    }
    let at = fake.steps().iter().filter(|s| **s == "known_pull").count();
    fake.page_cursors.lock().unwrap().insert(at + 1, None);
    let x = err(sync.pull(PullRequest::default()));
    assert_eq!(x.code, E_UPSTREAM_PROTOCOL, "absent, then present");
    assert_eq!(kept_cursor(&e).as_deref(), Some(second.as_str()));

    // a well-encoded cursor the hub does not trust: the full walk, with no error
    let untrusted = encode_cursor(&[3u8; 93]);
    let rdy = e.project.join(".rdy");
    rdy_engine::hub_cursor::record(&rdy, "shared", &e.url, sync_env::repo_of(&e), &untrusted)
        .unwrap();
    *fake.cursor_walks.lock().unwrap() = 0;
    fake.pulls.lock().unwrap().clear();
    sync.pull(PullRequest::default()).unwrap();
    assert_eq!(fake.sent_cursors()[0].as_deref(), Some(untrusted.as_str()));
    assert_eq!(
        *fake.cursor_walks.lock().unwrap(),
        0,
        "the hub walked in full"
    );
    let third = kept_cursor(&e).unwrap();
    assert_ne!(third, untrusted);

    // a cursor record that holds no wire cursor is none: the request omits the member
    std::fs::write(
        rdy_engine::hub_cursor::cursor_path(&rdy, "shared").unwrap(),
        serde_json::to_vec(&json!({
            "url": e.url, "repo": sync_env::repo_of(&e).to_string(), "cursor": "AAE=",
            "at": "2026-12-06T00:00:00Z"
        }))
        .unwrap(),
    )
    .unwrap();
    assert_eq!(kept_cursor(&e), None);
    hub_lands(&store, &fake, "malformed-kept");
    fake.pulls.lock().unwrap().clear();
    sync.pull(PullRequest::default()).unwrap();
    assert_eq!(fake.sent_cursors()[0], None);

    // a rollback: the hub refuses the member with E_HUB_BAD_INPUT. The client drops its cursor
    // and pulls once more in full; the hub now gives none, so none is kept
    let kept = kept_cursor(&e).unwrap();
    *fake.refuse_cursor.lock().unwrap() = true;
    *fake.cursors.lock().unwrap() = false;
    hub_lands(&store, &fake, "rolled-back");
    fake.pulls.lock().unwrap().clear();
    let out = sync.pull(PullRequest::default()).unwrap();
    assert!(out.fetched.is_some());
    let sent = fake.sent_cursors();
    assert_eq!(sent[0].as_deref(), Some(kept.as_str()));
    assert!(sent[1..].iter().all(Option::is_none), "{sent:?}");
    assert_eq!(kept_cursor(&e), None);
    assert_eq!(
        e.engine.read().canon_head(),
        fake.state.lock().unwrap().canon
    );
    // with nothing kept, the next pull sends none
    fake.pulls.lock().unwrap().clear();
    sync.pull(PullRequest::default()).unwrap();
    assert!(fake.sent_cursors().iter().all(Option::is_none));

    // the repeat is once: a refusal of the full pull is the pull's error
    *fake.cursors.lock().unwrap() = true;
    *fake.refuse_cursor.lock().unwrap() = false;
    hub_lands(&store, &fake, "again");
    sync.pull(PullRequest::default()).unwrap();
    let kept = kept_cursor(&e).unwrap();
    *fake.refuse_cursor.lock().unwrap() = true;
    hub_lands(&store, &fake, "twice");
    let at = fake.steps().iter().filter(|s| **s == "known_pull").count();
    fake.fail_at("known_pull", at + 2, sync_env::bad_cursor());
    fake.pulls.lock().unwrap().clear();
    let x = err(sync.pull(PullRequest::default()));
    assert_eq!(x.code, "E_HUB_BAD_INPUT");
    let asked = fake.steps().iter().filter(|s| **s == "known_pull").count() - at;
    assert_eq!(asked, 2, "the cursor's pull and one repeat");
    // the repeat's request was refused before the hub read it; the first carried the cursor
    assert_eq!(fake.sent_cursors(), [Some(kept)]);
    assert_eq!(kept_cursor(&e), None, "the refused cursor is dropped");
}

const FORCE_MESSAGE: &str =
    "A rule set blocks force pushes, with Block force pushes or with Require a landing request.";
const FORCE_FIX: &str = "Pull hub canon, or ask an owner.";

/// The body of a push that a rule set refuses, as hub v0.44.1 sends it (rdyhub-gate
/// `lead_refusal`): its issue has no `severity` and no `block`.
fn rule_refusal(code: &str) -> Reply {
    let body = json!({
        "code": code,
        "key": "publish-force-blocked",
        "args": {},
        "message": FORCE_MESSAGE,
        "fix": FORCE_FIX,
        "issues": [{
            "code": code,
            "key": "publish-force-blocked",
            "args": {},
            "message": FORCE_MESSAGE,
            "fix": FORCE_FIX,
            "rule_set": "rset_00000000000000000000000001",
            "name": "Protect canon",
            "rule": "block_force_pushes",
        }],
        "request_id": "req_0042",
    });
    Reply::json(403, &body.to_string())
}

/// The refusal of [`rule_refusal`] with the code `E_HUB_FORCE_BLOCKED`, as the caller gets it.
#[track_caller]
fn assert_force_blocked(e: &RdyError) {
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        ("E_HUB_FORCE_BLOCKED", FORCE_MESSAGE, FORCE_FIX)
    );
    assert_eq!(e.issues.len(), 2, "{e:?}");
    let i = &e.issues[0];
    assert_eq!(
        (i.code, i.message.as_str(), i.fix.as_str()),
        ("E_HUB_FORCE_BLOCKED", FORCE_MESSAGE, FORCE_FIX)
    );
    assert_eq!(
        (i.severity, i.block.clone()),
        (rdy_schema::Severity::Error, None)
    );
    assert_eq!(e.issues[1].message, "hub request req_0042");
}

/// A force push that the wire sends and the answer that it gets.
fn force_write(reply: Reply) -> RdyError {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let write = SyncWrite {
        kind: WriteKind::Force,
        ..a_write()
    };
    let (r, req) = served(&mut s, reply, || hub.wire.write(&cx, &write));
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(sent["kind"], "force");
    assert_eq!(s.finish(), 0);
    refused(r)
}

/// ISSUE-7858: a rule set's refusal of a force push is a refusal, not an uncertain write.
#[test]
fn r7858_a_rule_sets_refusal_of_a_force_push_is_a_refusal() {
    assert_force_blocked(&force_write(rule_refusal("E_HUB_FORCE_BLOCKED")));
}

/// ISSUE-7858, D-VYRZC: the same body with a code in no table is core's code with the hub's
/// code and words, in the lead and in the issue. The members that the client does not read stay
/// unshown.
#[test]
fn r7858_an_unknown_rule_code_shows_the_read_members_only() {
    let e = force_write(rule_refusal("E_HUB_SOMETHING_NEW"));
    let message = format!("the hub refused the request with E_HUB_SOMETHING_NEW: {FORCE_MESSAGE}");
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (E_UPSTREAM_REFUSED, &*message, FORCE_FIX)
    );
    let i = &e.issues[0];
    assert_eq!(
        (i.code, i.message.as_str(), i.fix.as_str()),
        (E_UPSTREAM_REFUSED, &*message, FORCE_FIX)
    );
    let shown = format!("{e:?}");
    for text in [
        "Protect canon",
        "rset_",
        "block_force_pushes",
        "publish-force-blocked",
    ] {
        assert!(!shown.contains(text), "{text}: {shown}");
    }
}

/// D-H67EN, D-VYRZC: the outcome step's error carries the hub's code as data for a lead code in
/// no table, and only then: a known lead carries none, with an unknown issue code too. The error's
/// own code stays core's, and the field is never serialized.
#[test]
fn r1298_the_outcome_step_carries_an_unknown_lead_code_as_data() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let mut outcome = |status: u16, code: &str, issues: Value| {
        let body = json!({"code": code, "message": "m", "fix": "f", "issues": issues,
            "request_id": "req_0042"});
        err(served(&mut s, Reply::json(status, &body.to_string()), || {
            hub.wire.outcome(&cx, PUSH)
        })
        .0)
    };
    let new_issue = json!([{"code": "E_HUB_OTHER_NEW", "message": "m", "fix": "f"}]);
    for issues in [json!([]), new_issue.clone()] {
        let e = outcome(409, "E_HUB_SOMETHING_NEW", issues);
        assert_eq!(e.code, E_UPSTREAM_REFUSED);
        assert_eq!(e.upstream_code.as_deref(), Some("E_HUB_SOMETHING_NEW"));
        let sent = serde_json::to_value(&e).unwrap();
        assert!(sent.get("upstream_code").is_none(), "{sent}");
        let mut bare = e.clone();
        bare.upstream_code = None;
        assert_eq!(sent, serde_json::to_value(&bare).unwrap());
    }
    for issues in [json!([]), new_issue] {
        let e = outcome(404, "E_HUB_NOT_FOUND", issues);
        assert_eq!(e.code, "E_HUB_NOT_FOUND");
        assert_eq!(e.upstream_code, None, "{e:?}");
    }
    assert_eq!(s.finish(), 0);
}

/// D-VYRZC: a clone by URL whose hub refuses with a code in no table shows the code and the
/// hub's message and fix, over the real wire, and leaves an absent or empty target as it was.
#[test]
fn r1263_a_url_clone_shows_an_unknown_refusal_and_leaves_the_target() {
    let f = fixture_v2();
    let st = f["steps"].as_array().unwrap();
    for empty_dir in [false, true] {
        let mut s = Server::start();
        let dir = tempfile::tempdir().unwrap();
        let ca = dir.path().join("ca.pem");
        std::fs::write(&ca, s.ca_pem()).unwrap();
        let config = format!(
            "hub:\n  installs:\n    {}:\n      ca_file: {}\n",
            s.origin(),
            ca.display()
        );
        let e = sync_env::env_with(s.origin(), &config, None, 1);
        let parent = tempfile::tempdir().unwrap();
        let dest = parent.path().join("clone");
        if empty_dir {
            std::fs::create_dir(&dest).unwrap();
        }
        // discovery answers, then the state step is refused
        s.reply(reply_of(&st[0]));
        s.reply(reply_of(&st[34]));
        s.accept_n(2);
        let origin = Origin::parse(s.origin()).unwrap();
        let fence = OriginFence::new(origin, vec![]).unwrap();
        let wire = HttpSyncWire::new(HttpHubTransport::new(fence).unwrap());
        let api = sync_env::NoApi::default();
        let clock = sync_env::Clock::at(sync_env::T0);
        let x = rdy_engine::clone::clone_url_via(
            &sync_env::writer(),
            &e.url,
            &dest,
            &e.user_file,
            &api,
            &clock,
            &wire,
            None,
        )
        .unwrap_err();
        assert_eq!(
            (x.code, x.message.as_str(), x.fix.as_str()),
            (
                E_UPSTREAM_REFUSED,
                "the hub refused the request with E_HUB_SHARE_OFF: \
                 RdyHub does not offer Share",
                "ask RdyHub Support about Share"
            ),
            "{x:?}"
        );
        assert_eq!(s.requests().len(), 2);
        assert_eq!(s.finish(), 0);
        let left: Vec<_> = std::fs::read_dir(parent.path())
            .unwrap()
            .map(|d| d.unwrap().file_name())
            .collect();
        if empty_dir {
            assert_eq!(left, ["clone"]);
            assert_eq!(std::fs::read_dir(&dest).unwrap().count(), 0);
        } else {
            assert!(left.is_empty(), "{left:?}");
        }
    }
}

/// ISSUE-7858: a whole forced push whose write gets that answer ends refused and leaves no
/// pending write.
#[test]
fn r7858_a_refused_force_push_leaves_no_pending_write() {
    use rdy_engine::hub_sync::{PushRequest, WriteEnd};
    let e = fake_env(2);
    let (_dir, hub_store) = sync_env::copy_project(&e);
    let theirs = sync_env::land_in(&hub_store, "theirs");
    let fake = sync_env::Hub::new().with_state(|st| st.canon = Some(theirs));
    let server = Server::start();
    let relay = ZstdRelay {
        fake: &fake,
        http: Hub::new(&server, &[], &[]),
        server: std::sync::Mutex::new(server),
        write_answer: std::sync::Mutex::new(Some(rule_refusal("E_HUB_FORCE_BLOCKED"))),
    };
    let sync = sync_env::Sync::new(&e, &fake);
    let service = rdy_engine::hub_sync::SyncService::new(
        &e.project,
        &e.user_file,
        &sync.api,
        &sync.clock,
        &relay,
        &sync.renderer,
    );
    let request = PushRequest {
        force: true,
        ..PushRequest::default()
    };
    let out = service
        .push(&e.engine, &sync_env::agent(), request)
        .unwrap();
    let WriteEnd::Refused { error, .. } = &out.canon else {
        panic!("{out:?}")
    };
    assert_force_blocked(error);
    assert_eq!(sync_env::pending_of(&e, "shared"), None);
    assert_eq!(sync_env::upload_of(&e, "shared"), None);
    let server = relay.server.into_inner().unwrap();
    let seen = server.requests();
    assert_eq!(seen.len(), 1);
    let sent: Value = serde_json::from_slice(&seen[0].body).unwrap();
    assert_eq!(sent["kind"], "force");
    assert_eq!(server.finish(), 0);
}
