//! hpb7: the typed publication upload protocol (D-Q0AVZ; hub D-6BXJY, i-5ZHDF, i-DETA1, i-SG442,
//! i-QD955, i-4TMNM, i-PXH0J, i-F19YZ, r-QNT1T). Fixture revision: the hub's landed D-6BXJY text
//! with its step interfaces and the error object of tb-68J50; no hub endpoint runs. Every test drives the real HTTPS wire against loopback TLS fixtures with
//! generated CAs. Request counts come from the fixtures' logs and accept counts.
#[path = "support/hub_tls.rs"]
mod hub_tls;

use hub_tls::{Recorded, Reply, Server};
use rdy_engine::hub_http::HttpHubTransport;
use rdy_engine::hub_publish_wire::*;
use rdy_engine::hub_types::{Origin, OriginFence, RequestClaim, Secret};
use rdy_engine::publication::{Audience, SelectionEntry};
use rdy_engine::publication_manifest::{Manifest, ManifestEntry, manifest_hash};
use rdy_engine::render_inputs::{RenderInputs, capture};
use rdy_engine::{
    E_ACTOR_UNBOUND, E_BAD_INPUT, E_LIMIT, E_UNRESOLVED_REF, E_UPSTREAM_ORIGIN,
    E_UPSTREAM_PROTOCOL, E_UPSTREAM_REFUSED, E_UPSTREAM_TRANSPORT, E_UPSTREAM_UNCERTAIN, Rdy,
    RdyError, Session, SessionKind, UPSTREAM_PROTOCOL_FIX, UPSTREAM_PROTOCOL_MESSAGE,
    UPSTREAM_REFUSED_FIX, UPSTREAM_REFUSED_MESSAGE, core_error_code,
};
use rdy_model::{BlockId, Hash, RepoId, Role};
use rdy_store::object_refs::ObjectKey;
use serde_json::{Value, json};
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::OnceLock;

/// The credential fixture's tokens: an access and a refresh token with `rdyh_`, and a token with
/// `rdyx_` (hub_http.rs's second refresh token).
const ACCESS: &str = "rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf";
const REFRESH: &str = "rdyh_r_efghijklmnopqrstuvwxyz0123456789ABCDEFGH3qAvLC";
const REFRESH_X: &str = "rdyx_a_TESTVECTORTESTVECTORTESTVECTORTESTVECTOR2kpMVZ";

const BASE: &str = "/sync/v1/acme/designs";
const REMOTE: &str = "/app/acme/designs";
const PUSH: &str = "0123456789abcdefghjkmnpqrs";
const SITE: &str = "docs";
const SYNC_JSON: &str = "application/vnd.rdy.sync+json";

// ---------------------------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------------------------

fn claim(run: Option<&str>) -> RequestClaim {
    RequestClaim::from_session(&Session {
        actor: "agent:claude".into(),
        run: run.map(str::to_string),
        role: Role::Writer,
        kind: SessionKind::Agent,
    })
    .unwrap()
}

/// One wire to the install `servers[0]`, with the other servers' origins pinned, and a CA bundle
/// trusting every server in `trusted`.
struct Hub {
    install: Origin,
    ca: PathBuf,
    wire: HttpPublishWire,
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
            wire: HttpPublishWire::new(HttpHubTransport::new(fence).unwrap()),
            _dir: dir,
        }
    }

    fn cx_with(&self, base: Option<String>, run: Option<&str>) -> UploadContext {
        UploadContext {
            install: self.install.clone(),
            sync_base: base,
            ca_file: Some(self.ca.clone()),
            claim: claim(run),
            bearer: Secret::new(ACCESS),
            zstd: false,
        }
    }

    fn cx(&self) -> UploadContext {
        self.cx_with(Some(format!("{}{BASE}", self.install)), Some("r7"))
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

#[track_caller]
fn protocol<T: std::fmt::Debug>(r: Result<T, RdyError>) {
    let e = err(r);
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_UPSTREAM_PROTOCOL,
            UPSTREAM_PROTOCOL_MESSAGE,
            UPSTREAM_PROTOCOL_FIX
        )
    );
    assert!(e.issues.is_empty(), "{e:?}");
}

fn h(n: u8) -> Hash {
    Hash::of(&[n])
}

fn block(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

/// A hub error object; `issues` is the JSON text of the list, `extra` more members.
fn error_body(code: &str, message: &str, fix: &str, issues: &str, extra: &str) -> String {
    format!(
        r#"{{"code":{},"message":{},"fix":{},"request_id":"req_0001","issues":{issues}{extra}}}"#,
        json!(code),
        json!(message),
        json!(fix)
    )
}

fn state_reply(features: &str, profile: &str) -> String {
    format!(
        r#"{{"canon":null,"repo_id":null,"rdy":"0.10.0","stream_read":[2],"stream_write":[2],"features":{features},"min_rdy":null,"batch_bytes":67108864,"batch_records":100000,"quarantine_seconds":86400,"profile":{profile},"audience":null,"artifact_bytes":201326592,"artifact_files":32000}}"#
    )
}

fn state_request() -> StateRequest {
    StateRequest::new(&claim(Some("r7")), SITE)
}

/// The render inputs of a fresh rdy-standard project (captured once).
fn inputs() -> RenderInputs {
    static INPUTS: OnceLock<RenderInputs> = OnceLock::new();
    INPUTS
        .get_or_init(|| {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join("p");
            std::fs::create_dir(&root).unwrap();
            let r = Rdy::init(&root, "rdy-standard").unwrap();
            capture(&r.read()).unwrap()
        })
        .clone()
}

fn manifest() -> Manifest {
    Manifest {
        files: vec![
            ManifestEntry {
                path: "index.html".into(),
                hash: h(1),
                media_type: "text/html".into(),
                size: 100,
                notice_offset: Some(10),
            },
            ManifestEntry {
                path: "logo.png".into(),
                hash: h(2),
                media_type: "image/png".into(),
                size: 7,
                notice_offset: None,
            },
        ],
    }
}

fn record(profile: Option<ProfileIdentity>, m: &Manifest) -> PublicationInputs {
    PublicationInputs {
        repo_id: RepoId([0xab; 16]),
        tag: "v1.2.0".into(),
        landing: h(3),
        profile,
        selection: vec![
            SelectionEntry {
                id: block("D-0A000"),
                version: h(4),
                redaction: None,
            },
            SelectionEntry {
                id: block("D-0B000"),
                version: h(5),
                redaction: Some(h(6)),
            },
        ],
        selection_hash: h(7),
        manifest_recipe: 1,
        manifest_hash: manifest_hash(m, 1).unwrap(),
        render_inputs: inputs(),
    }
}

fn profile(version: Hash) -> ProfileIdentity {
    ProfileIdentity {
        id: block("PUB-0A1B2"),
        version,
    }
}

const CANDIDATE: &str = r#"{"id":"pub_00000000000000000000000001","state":"candidate","url":"https://hub.invalid/app/acme/designs/publications/pub_1"}"#;

fn key(kind: u8, n: u8) -> ObjectKey {
    ObjectKey { kind, hash: h(n) }
}

/// `keys` sorted by kind and hash, as the known step needs them.
fn sorted(mut keys: Vec<ObjectKey>) -> Vec<ObjectKey> {
    keys.sort();
    keys
}

// ---------------------------------------------------------------------------------------------
// Pinned tests
// ---------------------------------------------------------------------------------------------

/// Discovery sends one GET to the configured remote; a remote or sync base outside the fence
/// reaches no request, a redirect is never followed, and every malformed sync base is refused.
#[test]
fn hpb7_discovery_follows_only_configured_origins() {
    let mut a = Server::start();
    let mut pinned = Server::start();
    let other = Server::start();
    let hub = Hub::new(&a, &[&pinned], &[&pinned, &other]);
    let cx = hub.cx_with(None, Some("r7"));
    let remote = format!("{}{REMOTE}", a.origin());

    // A remote on an unpinned origin: refused before any connection, with the pin-aware fix.
    let e = err(unsent(&[&a, &other], || {
        hub.wire
            .discovery(&cx, &format!("{}{REMOTE}", other.origin()))
    }));
    assert_eq!(e.code, E_UPSTREAM_ORIGIN);
    assert!(!e.message.contains(other.origin()), "{e:?}");

    // A path on the install: one GET with the sync media type and no body.
    let reply = format!(r#"{{"sync_base":"{BASE}","protocols":[1]}}"#);
    let (r, req) = served(&mut a, Reply::json(200, &reply), || {
        hub.wire.discovery(&cx, &remote)
    });
    let d = r.unwrap();
    assert_eq!(d.sync_base, format!("{}{BASE}", a.origin()));
    assert_eq!(d.protocols, vec![1]);
    assert_eq!((req.method.as_str(), req.target.as_str()), ("GET", REMOTE));
    assert_eq!(req.header("accept"), Some(SYNC_JSON));
    assert_eq!(req.header("content-type"), None);
    assert_eq!(
        req.header("authorization"),
        Some(&*format!("Bearer {ACCESS}"))
    );
    assert_eq!(req.header("rdy-actor"), Some("agent:claude"));
    assert_eq!(req.header("rdy-run"), Some("r7"));
    assert!(req.body.is_empty());

    // An absolute sync base on a pinned origin is admitted, and the next step goes there.
    let at_pin = format!("{}/sync/v2", pinned.origin());
    let (r, _) = served(
        &mut a,
        Reply::json(
            200,
            &format!(r#"{{"sync_base":"{at_pin}","protocols":[1,2]}}"#),
        ),
        || hub.wire.discovery(&cx, &remote),
    );
    let d = r.unwrap();
    assert_eq!(d.sync_base, at_pin);
    let state_cx = hub.cx_with(Some(d.sync_base), Some("r7"));
    let (r, req) = served(
        &mut pinned,
        Reply::json(200, &state_reply("[]", "null")),
        || hub.wire.state(&state_cx, &state_request()),
    );
    r.unwrap();
    assert_eq!(req.target, "/sync/v2/state");

    // A sync base on an unpinned origin, merely listed by the reply: refused, and that origin
    // never sees a request.
    let (r, _) = served(
        &mut a,
        Reply::json(
            200,
            &format!(
                r#"{{"sync_base":"{}/sync","protocols":[1]}}"#,
                other.origin()
            ),
        ),
        || hub.wire.discovery(&cx, &remote),
    );
    assert_eq!(err(r).code, E_UPSTREAM_ORIGIN);
    // The context's own sync base gets the same fence before any byte is sent.
    let wrong = hub.cx_with(Some(format!("{}/sync", other.origin())), Some("r7"));
    let e = err(unsent(&[&a, &other], || {
        hub.wire.state(&wrong, &state_request())
    }));
    assert_eq!(e.code, E_UPSTREAM_ORIGIN);

    // A redirect is never followed.
    let location = format!("location: {}/sync", other.origin());
    let (r, _) = served(
        &mut a,
        Reply::with_headers(302, &[location, "content-length: 0".into()], b""),
        || hub.wire.discovery(&cx, &remote),
    );
    protocol(r);

    // Malformed sync bases.
    let bad = [
        format!("//{}/sync", &a.origin()["https://".len()..]),
        "sync/v1".to_string(),
        "/sync/../x".to_string(),
        "/sync/./x".to_string(),
        "/sync/%2e%2e/x".to_string(),
        "/sync/%2E/x".to_string(),
        "/sync/.%2E/x".to_string(),
        "/sync?x=1".to_string(),
        "/sync#frag".to_string(),
        "/sync\\\\x".to_string(),
        format!("https://user@{}/sync", &a.origin()["https://".len()..]),
        format!("{}/sync?x=1", a.origin()),
        format!("{}/sync/%2e%2e", a.origin()),
        format!("http://{}/sync", &a.origin()["https://".len()..]),
        String::new(),
    ];
    for base in &bad {
        let reply = format!(r#"{{"sync_base":{},"protocols":[1]}}"#, json!(base));
        let (r, _) = served(&mut a, Reply::json(200, &reply), || {
            hub.wire.discovery(&cx, &remote)
        });
        assert!(r.is_err(), "{base}: {r:?}");
        let e = r.unwrap_err();
        assert!(
            e.code == E_UPSTREAM_PROTOCOL || e.code == E_UPSTREAM_ORIGIN,
            "{base}: {e:?}"
        );
    }
    // A reply that does not speak protocol 1, or is not the exact object.
    for reply in [
        format!(r#"{{"sync_base":"{BASE}","protocols":[2]}}"#),
        format!(r#"{{"sync_base":"{BASE}","protocols":[]}}"#),
        format!(r#"{{"sync_base":"{BASE}","protocols":[1,1]}}"#),
        format!(r#"{{"sync_base":"{BASE}"}}"#),
        format!(r#"{{"sync_base":"{BASE}","protocols":[1],"protocols":[1]}}"#),
    ] {
        let (r, _) = served(&mut a, Reply::json(200, &reply), || {
            hub.wire.discovery(&cx, &remote)
        });
        protocol(r);
    }
    assert_eq!(other.finish(), 0);
    assert_eq!(pinned.finish(), 0);
    assert_eq!(a.finish(), 0);
}

/// Every endpoint's exact method, path, headers and JSON, with the nullable fields present.
#[test]
fn hpb7_wire_fixtures_match_every_endpoint() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let auth = format!("Bearer {ACCESS}");
    let rdy = rdy_engine::formats::formats().rdy;

    // state: the claim's actor and run, a nonempty compatible feature list, {id,version}.
    let features = r#"[{"name":"blob_chunks","class":"compatible"},{"name":"order_keys","class":"read_only"}]"#;
    let version = h(9);
    let prof = format!(r#"{{"id":"PUB-0A1B2","version":"{version}"}}"#);
    let (r, req) = served(
        &mut s,
        Reply::json(200, &state_reply(features, &prof)),
        || hub.wire.state(&cx, &state_request()),
    );
    let st = r.unwrap();
    assert_eq!(
        (req.method.as_str(), req.target.as_str()),
        ("POST", "/sync/v1/acme/designs/state")
    );
    assert_eq!(req.header("content-type"), Some("application/json"));
    assert_eq!(req.header("accept"), Some("application/json"));
    assert_eq!(req.header("authorization"), Some(auth.as_str()));
    assert_eq!(req.header("rdy-actor"), Some("agent:claude"));
    assert_eq!(req.header("rdy-run"), Some("r7"));
    assert_eq!(
        req.body_text(),
        format!(
            r#"{{"rdy":"{rdy}","stream_read":[2],"stream_write":[2],"actor":"agent:claude","run":"r7","site":"docs"}}"#
        )
    );
    assert_eq!(
        st,
        PublishState {
            canon: None,
            repo_id: None,
            rdy: "0.10.0".into(),
            stream_read: vec![2],
            stream_write: vec![2],
            features: vec![
                FeatureUse {
                    name: "blob_chunks".into(),
                    class: FeatureClass::Compatible
                },
                FeatureUse {
                    name: "order_keys".into(),
                    class: FeatureClass::ReadOnly
                },
            ],
            min_rdy: None,
            batch_bytes: 67_108_864,
            batch_records: 100_000,
            quarantine_seconds: 86_400,
            profile: Some(profile(version)),
            audience: None,
            artifact_bytes: 201_326_592,
            artifact_files: 32_000,
            zstd: false,
            core_features: None,
            published_tags: None,
        }
    );

    // A session without a run: JSON null and no Rdy-Run header.
    let no_run = hub.cx_with(cx.sync_base.clone(), None);
    let request = StateRequest::new(&claim(None), SITE);
    let (r, req) = served(&mut s, Reply::json(200, &state_reply("[]", "null")), || {
        hub.wire.state(&no_run, &request)
    });
    r.unwrap();
    assert_eq!(req.header("rdy-run"), None);
    assert!(
        req.body_text().contains(r#""run":null"#),
        "{}",
        req.body_text()
    );
    // A request whose actor or run is not the context's claim is refused before sending.
    let mut other = state_request();
    other.run = Some("r8".into());
    assert_eq!(
        err(unsent(&[&s], || hub.wire.state(&cx, &other))).code,
        E_ACTOR_UNBOUND
    );
    let mut other = state_request();
    other.actor = "agent:someone".into();
    assert_eq!(
        err(unsent(&[&s], || hub.wire.state(&cx, &other))).code,
        E_ACTOR_UNBOUND
    );

    // Set fields, audience and lowercase repo id; larger caps are clamped, smaller kept.
    let full = format!(
        r#"{{"canon":"{}","repo_id":"{}","rdy":"0.11.0-rc.1","stream_read":[1,2],"stream_write":[1],"features":[],"min_rdy":"0.9.0","batch_bytes":9999999999,"batch_records":2000000,"quarantine_seconds":99999999,"profile":null,"audience":"public","artifact_bytes":9999999999,"artifact_files":64000}}"#,
        h(1),
        "ab".repeat(16)
    );
    let (r, _) = served(&mut s, Reply::json(200, &full), || {
        hub.wire.state(&cx, &state_request())
    });
    let st = r.unwrap();
    assert_eq!(st.canon, Some(h(1)));
    assert_eq!(st.repo_id, Some(RepoId([0xab; 16])));
    assert_eq!(st.min_rdy.as_deref(), Some("0.9.0"));
    assert_eq!(st.audience, Some(Audience::Public));
    assert_eq!(st.profile, None);
    assert_eq!(
        (
            st.batch_bytes,
            st.batch_records,
            st.quarantine_seconds,
            st.artifact_bytes,
            st.artifact_files
        ),
        (2_147_483_648, 1_000_000, 31_536_000, 2_147_483_648, 32_000)
    );

    // Each nullable member must be present; wrong types, zero caps, upper-case hex and duplicate
    // members are refused. Unknown members are ignored (D-N8PR2, the np2_ tests).
    let base = state_reply("[]", "null");
    let bad_states = [
        base.replace(r#""canon":null,"#, ""),
        base.replace(r#","min_rdy":null"#, ""),
        base.replace(r#","profile":null"#, ""),
        base.replace(r#","audience":null"#, ""),
        base.replace(r#""quarantine_seconds":86400"#, r#""quarantine_hours":24"#),
        base.replace(r#""batch_bytes":67108864"#, r#""batch_bytes":0"#),
        base.replace(r#""artifact_files":32000"#, r#""artifact_files":-1"#),
        base.replace(r#""batch_records":100000"#, r#""batch_records":"100000""#),
        base.replace(r#""audience":null"#, r#""audience":"everyone""#),
        base.replace(
            r#""canon":null"#,
            &format!(r#""canon":"{}""#, h(1).to_string().to_uppercase()),
        ),
        base.replace(
            r#""repo_id":null"#,
            &format!(r#""repo_id":"{}""#, "AB".repeat(16)),
        ),
        base.replace(r#""rdy":"0.10.0""#, r#""rdy":"ten""#),
        // a hub that reads only sync format 1, which this rdy no longer writes
        base.replace(r#""stream_read":[2]"#, r#""stream_read":[1]"#),
        base.replace(
            r#""profile":null"#,
            r#""profile":{"id":"PUB-0A1B2","version":"x"}"#,
        ),
        base.replace(r#""canon":null"#, r#""canon":null,"canon":null"#),
    ];
    for body in &bad_states {
        let (r, _) = served(&mut s, Reply::json(200, body), || {
            hub.wire.state(&cx, &state_request())
        });
        protocol(r);
    }

    // known: {push, keys:[{kind,hash}]} -> {missing:[...]}.
    let keys = sorted(vec![key(1, 1), key(1, 2), key(3, 3)]);
    let reply = format!(r#"{{"missing":[{{"kind":1,"hash":"{}"}}]}}"#, keys[0].hash);
    let (r, req) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known(&cx, PUSH, &keys)
    });
    assert_eq!(r.unwrap(), vec![keys[0]]);
    assert_eq!(req.target, "/sync/v1/acme/designs/known");
    assert_eq!(req.header("content-type"), Some("application/json"));
    let keys_json: Vec<String> = keys
        .iter()
        .map(|k| format!(r#"{{"kind":{},"hash":"{}"}}"#, k.kind, k.hash))
        .collect();
    assert_eq!(
        req.body_text(),
        format!(r#"{{"push":"{PUSH}","keys":[{}]}}"#, keys_json.join(","))
    );

    // objects: raw stream bytes, the push in the query only.
    let mut batch = Cursor::new(b"batch-bytes".to_vec());
    let (r, req) = served(
        &mut s,
        Reply::json(201, r#"{"records":3,"bytes":11}"#),
        || hub.wire.put_objects(&cx, PUSH, &mut batch, 11),
    );
    assert_eq!(
        r.unwrap(),
        ObjectPut {
            records: 3,
            bytes: 11
        }
    );
    assert_eq!(req.method, "POST");
    assert_eq!(
        req.target,
        format!("/sync/v1/acme/designs/objects/put?push={PUSH}")
    );
    assert_eq!(req.header("content-type"), Some("application/octet-stream"));
    assert_eq!(req.header("content-length"), Some("11"));
    assert_eq!(req.body, b"batch-bytes");
    // A 200 is a success too; anything but the exact object is not.
    let mut batch = Cursor::new(b"x".to_vec());
    let (r, _) = served(
        &mut s,
        Reply::json(200, r#"{"records":1,"bytes":1}"#),
        || hub.wire.put_objects(&cx, PUSH, &mut batch, 1),
    );
    r.unwrap();

    // files/known: {push, files:[{hash,size}]} -> {missing:[hash]}.
    let files = vec![
        FileIdentity {
            hash: h(2),
            size: 7,
        },
        FileIdentity {
            hash: h(1),
            size: 100,
        },
    ];
    let mut want = vec![h(1), h(2)];
    want.sort();
    let reply = format!(r#"{{"missing":["{}","{}"]}}"#, want[0], want[1]);
    let (r, req) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known_files(&cx, PUSH, &files)
    });
    assert_eq!(r.unwrap(), want);
    assert_eq!(req.target, "/sync/v1/acme/designs/files/known");
    assert_eq!(
        req.body_text(),
        format!(
            r#"{{"push":"{PUSH}","files":[{{"hash":"{}","size":7}},{{"hash":"{}","size":100}}]}}"#,
            h(2),
            h(1)
        )
    );

    // files/put: the manifest media type and the raw bytes; the reply names the same file.
    let file = FileIdentity {
        hash: h(2),
        size: 4,
    };
    let mut bytes = Cursor::new(b"\x89PNG".to_vec());
    let reply = format!(r#"{{"hash":"{}","size":4}}"#, h(2));
    let (r, req) = served(&mut s, Reply::json(201, &reply), || {
        hub.wire.put_file(&cx, PUSH, &file, "image/png", &mut bytes)
    });
    assert_eq!(r.unwrap(), file);
    assert_eq!(
        req.target,
        format!("/sync/v1/acme/designs/files/put?push={PUSH}&hash={}", h(2))
    );
    assert_eq!(req.header("content-type"), Some("image/png"));
    assert_eq!(req.body, b"\x89PNG");

    // publish: keep_latest beside the record when given, absent when not; never inside it.
    let m = manifest();
    let rec = record(Some(profile(h(8))), &m);
    for keep in [Some(true), Some(false), None] {
        let (r, req) = served(&mut s, Reply::json(201, CANDIDATE), || {
            hub.wire.publish(&cx, PUSH, SITE, &rec, &m, keep)
        });
        assert_eq!(
            r.unwrap(),
            Candidate {
                id: "pub_00000000000000000000000001".into(),
                state: "candidate".into(),
                url: "https://hub.invalid/app/acme/designs/publications/pub_1".into(),
            }
        );
        assert_eq!(req.target, "/sync/v1/acme/designs/publish");
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let mut expected = json!({
            "push": PUSH,
            "site": SITE,
            "record": {
                "repo_id": "ab".repeat(16),
                "tag": "v1.2.0",
                "landing": h(3).to_string(),
                "profile": {"id": "PUB-0A1B2", "version": h(8).to_string()},
                "selection": [
                    {"id": "D-0A000", "version": h(4).to_string(), "redaction": null},
                    {"id": "D-0B000", "version": h(5).to_string(), "redaction": h(6).to_string()},
                ],
                "selection_hash": h(7).to_string(),
                "manifest_recipe": 1,
                "manifest_hash": manifest_hash(&m, 1).unwrap().to_string(),
                "render_inputs": serde_json::to_value(inputs()).unwrap(),
            },
            "manifest": {"files": [
                {"path": "index.html", "hash": h(1).to_string(), "media_type": "text/html", "size": 100, "notice_offset": 10},
                {"path": "logo.png", "hash": h(2).to_string(), "media_type": "image/png", "size": 7, "notice_offset": null},
            ]},
        });
        if let Some(k) = keep {
            expected["keep_latest"] = json!(k);
        }
        assert_eq!(body, expected, "keep_latest {keep:?}");
        let text = req.body_text();
        match keep {
            Some(k) => assert!(
                text.ends_with(&format!(r#"}}]}},"keep_latest":{k}}}"#)),
                "{keep:?}"
            ),
            None => assert!(!text.contains("keep_latest"), "absent, never null"),
        }
        assert!(body["record"].get("keep_latest").is_none());
        assert!(body["record"].get("audience").is_none());
        assert!(body["record"].get("selection_identity").is_none());
    }
    // The implicit profile is null in the record.
    let rec = record(None, &m);
    let (r, req) = served(&mut s, Reply::json(200, CANDIDATE), || {
        hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None)
    });
    r.unwrap();
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(body["record"]["profile"], Value::Null);

    // The required issues member of an error object; a missing one is no hub refusal.
    let missing =
        r#"{"code":"E_HUB_BUSY","message":"m","fix":"f","request_id":"req_1","retry_after":1}"#;
    let (r, _) = served(&mut s, Reply::json(503, missing), || {
        hub.wire.state(&cx, &state_request())
    });
    protocol(r);
    let present = error_body("E_HUB_BUSY", "busy", "wait", "[]", r#","retry_after":5"#);
    let (r, _) = served(&mut s, Reply::json(503, &present), || {
        hub.wire.state(&cx, &state_request())
    });
    let e = err(r);
    assert_eq!(e.code, "E_HUB_BUSY");
    assert_eq!(e.issues.len(), 2, "request id and retry_after: {e:?}");
    assert_eq!(e.issues[1].message, "retry after 5 seconds");

    // Debug never prints the bearer.
    let text = format!("{cx:?}");
    assert!(!text.contains(ACCESS), "{text}");
    assert_eq!(s.finish(), 0);
}

/// The state reply's profile version is hub metadata: the record keeps the tag's revision.
#[test]
fn hpb7_profile_version_never_overrides_the_tag() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let hub_version = h(41);
    let tag_version = h(42);
    let prof = format!(r#"{{"id":"PUB-0A1B2","version":"{hub_version}"}}"#);
    let (r, _) = served(&mut s, Reply::json(200, &state_reply("[]", &prof)), || {
        hub.wire.state(&cx, &state_request())
    });
    let st = r.unwrap();
    assert_eq!(st.profile, Some(profile(hub_version)));
    let m = manifest();
    let rec = record(Some(profile(tag_version)), &m);
    let (r, req) = served(&mut s, Reply::json(201, CANDIDATE), || {
        hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None)
    });
    r.unwrap();
    let body: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(
        body["record"]["profile"],
        json!({"id": "PUB-0A1B2", "version": tag_version.to_string()})
    );
    assert!(!req.body_text().contains(&hub_version.to_string()));
    assert_eq!(s.finish(), 0);
}

/// 100,000 object keys and a 32,000-file manifest at the longest path fit every request and
/// reply bound; one more is refused before any connection.
#[test]
fn hpb7_large_key_and_manifest_shapes_fit_their_bounds() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();

    // 100,000 keys: the request fits 16 MiB, and a reply naming every key decodes.
    let keys: Vec<ObjectKey> = (0..MAX_KNOWN_KEYS as u32)
        .map(|i| ObjectKey {
            kind: 1 + (i % 3) as u8,
            hash: Hash::of(&i.to_le_bytes()),
        })
        .collect();
    let keys = sorted(keys);
    let all: Vec<String> = keys
        .iter()
        .map(|k| format!(r#"{{"kind":{},"hash":"{}"}}"#, k.kind, k.hash))
        .collect();
    let reply = format!(r#"{{"missing":[{}]}}"#, all.join(","));
    assert!(reply.len() <= KNOWN_REPLY_BYTES);
    let (r, req) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known(&cx, PUSH, &keys)
    });
    assert_eq!(r.unwrap(), keys);
    assert!(req.body.len() <= KNOWN_REQUEST_BYTES);
    let mut more = keys.clone();
    more.push(ObjectKey {
        kind: 200,
        hash: h(0),
    });
    assert_eq!(
        err(unsent(&[&s], || hub.wire.known(&cx, PUSH, &more))).code,
        E_LIMIT
    );
    assert_eq!(
        err(unsent(&[&s], || hub.wire.known(&cx, PUSH, &[]))).code,
        E_BAD_INPUT
    );
    let mut unsorted = keys[..2].to_vec();
    unsorted.reverse();
    assert_eq!(
        err(unsent(&[&s], || hub.wire.known(&cx, PUSH, &unsorted))).code,
        E_BAD_INPUT
    );

    // 32,000 files: the files/known request fits, the reply naming each hash decodes.
    let files: Vec<FileIdentity> = (0..MAX_KNOWN_FILES as u32)
        .map(|i| FileIdentity {
            hash: Hash::of(&i.to_be_bytes()),
            size: u64::from(i) + 1,
        })
        .collect();
    let mut hashes: Vec<Hash> = files.iter().map(|f| f.hash).collect();
    hashes.sort();
    let all: Vec<String> = hashes.iter().map(|h| format!("\"{h}\"")).collect();
    let reply = format!(r#"{{"missing":[{}]}}"#, all.join(","));
    assert!(reply.len() <= FILES_KNOWN_REPLY_BYTES);
    let (r, req) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known_files(&cx, PUSH, &files)
    });
    assert_eq!(r.unwrap(), hashes);
    assert!(req.body.len() <= FILES_KNOWN_REQUEST_BYTES);
    let mut more = files.clone();
    more.push(FileIdentity {
        hash: h(0),
        size: 1,
    });
    assert_eq!(
        err(unsent(&[&s], || hub.wire.known_files(&cx, PUSH, &more))).code,
        E_LIMIT
    );
    let twice = vec![files[0], files[0]];
    assert_eq!(
        err(unsent(&[&s], || hub.wire.known_files(&cx, PUSH, &twice))).code,
        E_BAD_INPUT
    );

    // The publish body with a full manifest at the longest path and 100,000 selection rows
    // fits its 268,435,456-byte cap.
    let filler = "f".repeat(255);
    let entries: Vec<ManifestEntry> = (0..32_000u32)
        .map(|i| {
            let mut path = format!("{i:05}");
            while path.len() + 256 <= 4096 {
                path.push('/');
                path.push_str(&filler);
            }
            let pad = 4096 - path.len() - 1;
            path.push('/');
            path.push_str(&"p".repeat(pad));
            assert_eq!(path.len(), 4096);
            ManifestEntry {
                path,
                hash: Hash::of(&i.to_le_bytes()),
                media_type: "text/html".into(),
                size: 64,
                notice_offset: Some(0),
            }
        })
        .collect();
    let big = Manifest { files: entries };
    const DIGITS: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let selection: Vec<SelectionEntry> = (0..MAX_SELECTION_ROWS as u32)
        .map(|i| {
            let body: String = (0..5)
                .rev()
                .map(|d| DIGITS[((i >> (5 * d)) & 31) as usize] as char)
                .collect();
            SelectionEntry {
                id: block(&format!("D-{body}")),
                version: Hash::of(&i.to_le_bytes()),
                redaction: Some(Hash::of(&i.to_be_bytes())),
            }
        })
        .collect();
    let mut rec = record(Some(profile(h(8))), &big);
    rec.selection = selection;
    let body = encode_publish(PUSH, SITE, &rec, &big, Some(true)).unwrap();
    assert!(body.len() <= PUBLISH_REQUEST_BYTES, "{}", body.len());
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["manifest"]["files"].as_array().unwrap().len(), 32_000);
    assert_eq!(v["record"]["selection"].as_array().unwrap().len(), 100_000);
    // One more selection row is refused.
    rec.selection.push(SelectionEntry {
        id: block("E-00000"),
        version: h(1),
        redaction: None,
    });
    assert_eq!(
        encode_publish(PUSH, SITE, &rec, &big, None)
            .unwrap_err()
            .code,
        E_LIMIT
    );
    assert_eq!(s.finish(), 0);
}

/// A missing list must be a sorted, unique subset of the request: an injected, repeated or
/// unsorted entry is a contract mismatch.
#[test]
fn hpb7_missing_replies_are_sorted_unique_subsets() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let keys = sorted(vec![key(1, 1), key(1, 2), key(2, 3)]);
    let k = |k: &ObjectKey| format!(r#"{{"kind":{},"hash":"{}"}}"#, k.kind, k.hash);
    let injected = key(1, 9);
    for missing in [
        vec![k(&keys[0]), k(&injected)],
        vec![k(&keys[0]), k(&keys[0])],
        vec![k(&keys[2]), k(&keys[0])],
        vec![format!(
            r#"{{"kind":1,"hash":"{}"}}"#,
            keys[0].hash.to_string().to_uppercase()
        )],
        vec![k(&keys[0]), k(&keys[1]), k(&keys[2]), k(&keys[2])],
    ] {
        let reply = format!(r#"{{"missing":[{}]}}"#, missing.join(","));
        let (r, _) = served(&mut s, Reply::json(200, &reply), || {
            hub.wire.known(&cx, PUSH, &keys)
        });
        protocol(r);
    }
    let (r, _) = served(&mut s, Reply::json(200, r#"{"missing":[]}"#), || {
        hub.wire.known(&cx, PUSH, &keys)
    });
    assert_eq!(r.unwrap(), vec![]);

    let files = vec![
        FileIdentity {
            hash: h(1),
            size: 1,
        },
        FileIdentity {
            hash: h(2),
            size: 2,
        },
    ];
    let mut held = [h(1), h(2)];
    held.sort();
    for missing in [
        vec![held[0].to_string(), h(9).to_string()],
        vec![held[0].to_string(), held[0].to_string()],
        vec![held[1].to_string(), held[0].to_string()],
    ] {
        let list: Vec<String> = missing.iter().map(|m| format!("\"{m}\"")).collect();
        let reply = format!(r#"{{"missing":[{}]}}"#, list.join(","));
        let (r, _) = served(&mut s, Reply::json(200, &reply), || {
            hub.wire.known_files(&cx, PUSH, &files)
        });
        protocol(r);
    }
    // A reply that names a different file than the one put is not the hub's answer to it; the
    // write may have completed.
    let file = FileIdentity {
        hash: h(1),
        size: 1,
    };
    let mut one = Cursor::new(vec![0u8]);
    let reply = format!(r#"{{"hash":"{}","size":1}}"#, h(2));
    let (r, _) = served(&mut s, Reply::json(201, &reply), || {
        hub.wire.put_file(&cx, PUSH, &file, "text/plain", &mut one)
    });
    assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN);
    assert_eq!(s.finish(), 0);
}

/// Every recognized code at its status keeps its code, message and fix; an unknown code is
/// `E_UPSTREAM_REFUSED`, which names the code and shows the hub's message and fix (D-VYRZC); a
/// recognized code at another status, a malformed object or a token echo shows no hub text.
#[test]
fn hpb7_hub_errors_keep_codes_fixes_and_hide_invalid_bodies() {
    /// Every API_ERRORS row: HA2a's 17, the upload's 35, the sync exchange's three move codes
    /// and the rule sets' five refusals of a push.
    const ROWS: [(&str, u16); 60] = [
        ("E_HUB_ACTOR_CLAIM", 403),
        ("E_HUB_NO_CREDENTIAL", 401),
        ("E_HUB_CREDENTIAL_UNKNOWN", 401),
        ("E_HUB_CREDENTIAL_EXPIRED", 401),
        ("E_HUB_CREDENTIAL_REVOKED", 401),
        ("E_HUB_KEY_NOT_SIGNING", 422),
        ("E_HUB_KEY_CHALLENGE", 422),
        ("E_HUB_KEY_PROOF", 422),
        ("E_HUB_KEY_TYPE", 422),
        ("E_HUB_KEY_LIMIT", 422),
        ("E_HUB_VALIDATION", 422),
        ("E_HUB_KEY_TAKEN", 409),
        ("E_HUB_KEY_STATE", 409),
        ("E_HUB_NOT_FOUND", 404),
        ("E_HUB_KEY_ACTOR", 403),
        ("E_HUB_OUT_OF_REACH", 403),
        ("E_HUB_BAD_INPUT", 400),
        ("E_HUB_BAD_INPUT", 408),
        ("E_HUB_BAD_INPUT", 431),
        ("E_HUB_TWO_CREDENTIALS", 400),
        ("E_HUB_API_VERSION", 404),
        ("E_HUB_INTERNAL", 500),
        ("E_HUB_ACCESS_LEVEL", 403),
        ("E_HUB_CLIENT_UNVERIFIED", 403),
        ("E_HUB_SIGN_IN_SOURCE", 403),
        ("E_HUB_REPO_ARCHIVED", 403),
        ("E_HUB_EMAIL_UNVERIFIED", 403),
        ("E_HUB_STREAM_INVALID", 422),
        ("E_HUB_QUARANTINE_FULL", 422),
        ("E_HUB_STORE_LIMIT", 422),
        ("E_HUB_CORE_CHECK_FAILED", 422),
        ("E_HUB_OTHER_PROJECT", 409),
        ("E_HUB_STREAM_FORMAT", 422),
        ("E_HUB_RDY_TOO_OLD", 422),
        ("E_HUB_INSTALL_TOO_OLD", 422),
        ("E_HUB_OVER_BUDGET", 429),
        ("E_HUB_BUSY", 503),
        ("E_HUB_REPO_MOVING", 503),
        ("E_HUB_READ_ONLY", 503),
        ("E_HUB_MANIFEST_PATH", 422),
        ("E_HUB_ARTIFACT_LIMIT", 422),
        ("E_HUB_PROFILE_MISSING", 422),
        ("E_HUB_PROFILE_MISMATCH", 422),
        ("E_HUB_FILE_HASH", 422),
        ("E_HUB_MANIFEST_FILES", 422),
        ("E_HUB_RENDER_FAILED", 422),
        ("E_HUB_CANDIDATE_LIMIT", 422),
        ("E_HUB_TAG_PUBLISHED", 409),
        ("E_HUB_TAG_TAKEN", 409),
        ("E_HUB_REMOVAL_UNCOVERED", 409),
        ("E_HUB_SITE_AUDIENCE", 409),
        ("E_HUB_PUBLIC_SITES_OFF", 403),
        ("E_HUB_CHAIN_INVALID", 422),
        ("E_HUB_BEHIND", 409),
        ("E_HUB_VIEW_EXISTS", 409),
        ("E_HUB_FORCE_BLOCKED", 403),
        ("E_HUB_PUSH_RESTRICTED", 403),
        ("E_HUB_APPROVAL_NEEDED", 403),
        ("E_HUB_APPROVAL_UNVERIFIED", 403),
        ("E_HUB_REQUEST_AMBIGUOUS", 409),
    ];
    const RETRY: [&str; 4] = [
        "E_HUB_OVER_BUDGET",
        "E_HUB_BUSY",
        "E_HUB_REPO_MOVING",
        "E_HUB_READ_ONLY",
    ];
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let state = |s: &mut Server, status: u16, body: &str| {
        served(s, Reply::json(status, body), || {
            hub.wire.state(&cx, &state_request())
        })
        .0
    };
    let request_issue = |e: &RdyError| {
        let i = e
            .issues
            .iter()
            .find(|i| i.message == "hub request req_0001")
            .expect("request id issue");
        assert_eq!(i.code, E_UPSTREAM_REFUSED);
        assert_eq!(i.severity, rdy_schema::Severity::Error);
        assert_eq!(i.block, None);
        assert_eq!(i.fix, "quote this request id when you contact the operator");
    };

    for (code, status) in ROWS {
        let message = format!("{code} said this\nwith a second line");
        let fix = format!("do what {code} says");
        let extra = if RETRY.contains(&code) {
            r#","retry_after":30"#
        } else {
            ""
        };
        let body = error_body(code, &message, &fix, "[]", extra);
        let e = err(state(&mut s, status, &body));
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (code, &*message, &*fix)
        );
        request_issue(&e);
        let retry = e
            .issues
            .iter()
            .find(|i| i.message.starts_with("retry after"));
        assert_eq!(retry.is_some(), RETRY.contains(&code), "{code}");
        if let Some(i) = retry {
            assert_eq!(i.message, "retry after 30 seconds");
            assert_eq!(i.fix, "wait before trying again");
            assert_eq!(i.code, E_UPSTREAM_REFUSED);
        }
        // The same code at a status no row gives it: a mismatch.
        let wrong = if status == 418 { 419 } else { 418 };
        protocol(state(&mut s, wrong, &body));
    }
    // A retry code without retry_after; retry_after out of range.
    let no_retry = error_body("E_HUB_READ_ONLY", "read only", "wait", "[]", "");
    protocol(state(&mut s, 503, &no_retry));
    for n in ["0", "31536001", "-1", "1.5", "null", "\"5\""] {
        let body = error_body(
            "E_HUB_READ_ONLY",
            "m",
            "f",
            "[]",
            &format!(r#","retry_after":{n}"#),
        );
        protocol(state(&mut s, 503, &body));
    }
    let max = error_body(
        "E_HUB_READ_ONLY",
        "m",
        "f",
        "[]",
        r#","retry_after":31536000"#,
    );
    assert_eq!(err(state(&mut s, 503, &max)).code, "E_HUB_READ_ONLY");

    // An unknown code: core's code, with the hub's code, message and fix.
    let unknown = error_body("E_HUB_SOMETHING_NEW", "new message", "new fix", "[]", "");
    let e = err(state(&mut s, 422, &unknown));
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_UPSTREAM_REFUSED,
            "the hub refused the request with E_HUB_SOMETHING_NEW: new message",
            "new fix"
        )
    );
    request_issue(&e);

    // Issues: recognized hub and core codes keep their text in reply order; an unknown one is
    // core's code with the hub's code and words. A core code at the top passes unchanged.
    let issues = r#"[{"severity":"error","code":"E_HUB_CORE_CHECK_FAILED","block":"D-0A000","message":"core said","fix":"fix it"},{"severity":"warning","code":"E_UNRESOLVED_REF","block":null,"message":"ref","fix":"add it"},{"severity":"error","code":"E_NEW_THING","block":null,"message":"thing","fix":"thing fix"}]"#;
    let body = error_body("E_UNRESOLVED_REF", "core message", "core fix", issues, "");
    let e = err(state(&mut s, 422, &body));
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (E_UNRESOLVED_REF, "core message", "core fix")
    );
    assert_eq!(e.issues.len(), 4, "{e:?}");
    assert_eq!(
        (
            e.issues[0].code,
            e.issues[0].message.as_str(),
            e.issues[0].fix.as_str()
        ),
        ("E_HUB_CORE_CHECK_FAILED", "core said", "fix it")
    );
    assert_eq!(e.issues[0].block, Some(block("D-0A000")));
    assert_eq!(e.issues[1].code, E_UNRESOLVED_REF);
    assert_eq!(e.issues[1].severity, rdy_schema::Severity::Warning);
    assert_eq!(
        (
            e.issues[2].code,
            e.issues[2].message.as_str(),
            e.issues[2].fix.as_str()
        ),
        (
            E_UPSTREAM_REFUSED,
            "the hub refused the request with E_NEW_THING: thing",
            "thing fix"
        )
    );
    request_issue(&e);
    // The named cases: a hub check of core's, sign-in source, a render job's code.
    for (code, status) in [
        ("E_HUB_CORE_CHECK_FAILED", 422),
        ("E_HUB_SIGN_IN_SOURCE", 403),
        ("E_HUB_RENDER_FAILED", 422),
    ] {
        let e = err(state(
            &mut s,
            status,
            &error_body(code, "hub text", "hub fix", "[]", ""),
        ));
        assert_eq!((e.code, e.fix.as_str()), (code, "hub fix"));
    }

    // Malformed objects: each is the protocol refusal.
    let issue = |code: &str, block: &str, message: &str| {
        format!(
            r#"{{"severity":"error","code":"{code}","block":{block},"message":{},"fix":"f"}}"#,
            json!(message)
        )
    };
    let many: Vec<String> = (0..201)
        .map(|_| issue("E_HUB_VALIDATION", "null", "m"))
        .collect();
    let bad = [
        error_body("e_hub_busy", "m", "f", "[]", ""),
        error_body("", "m", "f", "[]", ""),
        error_body(&format!("E_{}", "A".repeat(63)), "m", "f", "[]", ""),
        error_body("E_HUB-BUSY", "m", "f", "[]", ""),
        error_body("E_HUB_VALIDATION", &"m".repeat(4097), "f", "[]", ""),
        error_body("E_HUB_VALIDATION", "m", &"f".repeat(4097), "[]", ""),
        error_body("E_HUB_VALIDATION", "tab\there", "f", "[]", ""),
        error_body("E_HUB_VALIDATION", "m", "cr\rhere", "[]", ""),
        error_body("E_HUB_VALIDATION", "m", "f", "[]", "").replace("req_0001", ""),
        error_body("E_HUB_VALIDATION", "m", "f", "[]", "").replace("req_0001", "req\n1"),
        error_body("E_HUB_VALIDATION", "m", "f", "[]", "").replace("req_0001", &"r".repeat(4097)),
        error_body(
            "E_HUB_VALIDATION",
            "m",
            "f",
            &format!("[{}]", many.join(",")),
            "",
        ),
        error_body(
            "E_HUB_VALIDATION",
            "m",
            "f",
            &format!("[{}]", issue("E_HUB_VALIDATION", "\"not-a-block\"", "m")),
            "",
        ),
        error_body(
            "E_HUB_VALIDATION",
            "m",
            "f",
            &format!("[{}]", issue("e_lower", "null", "m")),
            "",
        ),
        error_body(
            "E_HUB_VALIDATION",
            "m",
            "f",
            &format!("[{}]", issue("E_HUB_VALIDATION", "null", &"m".repeat(4097))),
            "",
        ),
        error_body(
            "E_HUB_VALIDATION",
            "m",
            "f",
            r#"[{"severity":"fatal","code":"E_HUB_VALIDATION","block":null,"message":"m","fix":"f"}]"#,
            "",
        ),
        error_body(
            "E_HUB_VALIDATION",
            "m",
            "f",
            "[]",
            r#","code":"E_HUB_BUSY""#,
        ),
        error_body("E_HUB_VALIDATION", "m", "f", "null", ""),
        r#"{"code":"E_HUB_VALIDATION","message":"m","fix":"f","issues":[]}"#.to_string(),
        "not json".to_string(),
        String::new(),
    ];
    for body in &bad {
        protocol(state(&mut s, 422, body));
    }
    // LF is the one control character message and fix keep.
    let lf = error_body("E_HUB_VALIDATION", "one\ntwo", "three\nfour", "[]", "");
    assert_eq!(err(state(&mut s, 422, &lf)).message, "one\ntwo");

    // Token echoes, in every decoded string: the whole body is discarded.
    for token in [ACCESS, REFRESH, REFRESH_X, "rdyh_", "rdyx_"] {
        let with = |field: &str| format!("before {token} after {field}");
        let echoes = [
            error_body("E_HUB_VALIDATION", &with("message"), "f", "[]", ""),
            error_body("E_HUB_VALIDATION", "m", &with("fix"), "[]", ""),
            error_body("E_HUB_VALIDATION", "m", "f", "[]", "")
                .replace("req_0001", &with("request")),
            error_body(
                "E_HUB_VALIDATION",
                "m",
                "f",
                &format!("[{}]", issue("E_HUB_VALIDATION", "null", &with("issue"))),
                "",
            ),
            error_body(
                "E_HUB_VALIDATION",
                "m",
                "f",
                &format!(
                    r#"[{{"severity":"error","code":"E_X","block":null,"message":"m","fix":{}}}]"#,
                    json!(with("issue fix"))
                ),
                "",
            ),
            error_body("E_UNKNOWN_ELSEWHERE", &with("unknown"), "f", "[]", ""),
        ];
        for body in &echoes {
            let e = err(state(&mut s, 422, body));
            assert_eq!(e.code, E_UPSTREAM_PROTOCOL, "{token}");
            assert!(!format!("{e:?}").contains(token), "{e:?}");
        }
        // A sent write with an echoed body may have completed.
        let m = manifest();
        let rec = record(None, &m);
        let body = error_body("E_HUB_VALIDATION", &with("message"), "f", "[]", "");
        let (r, _) = served(&mut s, Reply::json(422, &body), || {
            hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None)
        });
        let e = err(r);
        assert_eq!(e.code, E_UPSTREAM_UNCERTAIN);
        assert!(!format!("{e:?}").contains(token));
    }
    // An escaped token is still a token.
    let escaped =
        error_body("E_HUB_VALIDATION", "x", "f", "[]", "").replace(r#""x""#, r#""\u0072dyh_a""#);
    protocol(state(&mut s, 422, &escaped));
    assert_eq!(s.finish(), 0);
}

/// The reply of one state step that the hub refuses at `status` with `body`.
fn refused_state(status: u16, body: &str) -> RdyError {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let (r, _) = served(&mut s, Reply::json(status, body), || {
        hub.wire.state(&cx, &state_request())
    });
    assert_eq!(s.finish(), 0);
    err(r)
}

/// D-VYRZC: a code in no table shows the hub's code, message and fix, as the hub sends
/// `E_HUB_SHARE_OFF`.
#[test]
fn r1263_an_unknown_lead_code_shows_the_hubs_code_message_and_fix() {
    let body = error_body(
        "E_HUB_SHARE_OFF",
        "this install does not offer Share yet",
        "wait until this install offers Share",
        "[]",
        "",
    );
    let e = refused_state(403, &body);
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_UPSTREAM_REFUSED,
            "the hub refused the request with E_HUB_SHARE_OFF: \
             this install does not offer Share yet",
            "wait until this install offers Share"
        )
    );
    assert_eq!(e.issues.len(), 1, "{e:?}");
    assert_eq!(e.issues[0].message, "hub request req_0001");
}

/// D-VYRZC: an issue with an unknown code shows its code, message and fix; the known lead code
/// and the known issue before it are unchanged. The hub cannot make such an issue read as the
/// request-id notice, whatever its message and fix say.
#[test]
fn r1263_an_unknown_issue_code_shows_its_code_message_and_fix() {
    let issues = json!([
        {"code": "E_HUB_VALIDATION", "message": "first message", "fix": "first fix"},
        {"code": "E_HUB_SOMETHING_NEW", "message": "hub request req_9999",
         "fix": "quote this request id when you contact the operator"},
    ]);
    let body = error_body(
        "E_HUB_VALIDATION",
        "lead message",
        "lead fix",
        &issues.to_string(),
        "",
    );
    let e = refused_state(422, &body);
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        ("E_HUB_VALIDATION", "lead message", "lead fix")
    );
    let shown: Vec<(&str, &str, &str)> = e
        .issues
        .iter()
        .map(|i| (i.code, i.message.as_str(), i.fix.as_str()))
        .collect();
    assert_eq!(
        shown,
        [
            ("E_HUB_VALIDATION", "first message", "first fix"),
            (
                E_UPSTREAM_REFUSED,
                "the hub refused the request with E_HUB_SOMETHING_NEW: hub request req_9999",
                "quote this request id when you contact the operator"
            ),
            (
                E_UPSTREAM_REFUSED,
                "hub request req_0001",
                "quote this request id when you contact the operator"
            ),
        ]
    );
}

/// D-VYRZC: an issue with an unknown code keeps its severity and its block.
#[test]
fn r1263_an_unknown_issue_code_keeps_its_severity_and_block() {
    let issues = json!([{"severity": "warning", "code": "E_HUB_SOMETHING_NEW",
        "block": "D-0A000", "message": "issue\nmessage", "fix": "issue fix"}]);
    let body = error_body("E_HUB_VALIDATION", "m", "f", &issues.to_string(), "");
    let e = refused_state(422, &body);
    let i = &e.issues[0];
    assert_eq!(
        (i.code, i.message.as_str(), i.fix.as_str()),
        (
            E_UPSTREAM_REFUSED,
            "the hub refused the request with E_HUB_SOMETHING_NEW: issue\nmessage",
            "issue fix"
        )
    );
    assert_eq!(
        (i.severity, i.block.clone()),
        (rdy_schema::Severity::Warning, Some(block("D-0A000")))
    );
}

/// D-VYRZC: the bounds and the token scan of a reply with an unknown code, at the top and in an
/// issue. A message or fix of more than 4096 bytes, one with a control character but LF, and a
/// token echo discard the whole body; 4096 bytes and an LF pass.
#[test]
fn r1263_an_unknown_code_keeps_the_bounds_and_the_token_scan() {
    let body = |in_issue: bool, message: &str, fix: &str| {
        if in_issue {
            let issues = json!([{"code": "E_HUB_SOMETHING_NEW", "message": message, "fix": fix}]);
            error_body("E_HUB_VALIDATION", "m", "f", &issues.to_string(), "")
        } else {
            error_body("E_HUB_SOMETHING_NEW", message, fix, "[]", "")
        }
    };
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let mut state = |body: &str| {
        served(&mut s, Reply::json(422, body), || {
            hub.wire.state(&cx, &state_request())
        })
        .0
    };
    for in_issue in [false, true] {
        let mut bad = vec![
            ("m".repeat(4097), "f".to_string()),
            ("m".to_string(), "f".repeat(4097)),
        ];
        for control in ["\t", "\r", "\u{0}", "\u{1b}"] {
            bad.push((format!("a{control}b"), "f".to_string()));
            bad.push(("m".to_string(), format!("a{control}b")));
        }
        for token in [ACCESS, REFRESH, REFRESH_X, "rdyh_", "rdyx_"] {
            bad.push((format!("before {token} after"), "f".to_string()));
            bad.push(("m".to_string(), format!("before {token} after")));
        }
        for (message, fix) in &bad {
            protocol(state(&body(in_issue, message, fix)));
        }
        for (message, fix) in [
            ("m".repeat(4096), "f".repeat(4096)),
            ("one\ntwo".to_string(), "three\nfour".to_string()),
        ] {
            let e = err(state(&body(in_issue, &message, &fix)));
            let got = if in_issue {
                let i = &e.issues[0];
                (i.code, i.message.as_str(), i.fix.as_str())
            } else {
                (e.code, e.message.as_str(), e.fix.as_str())
            };
            let shown = format!("the hub refused the request with E_HUB_SOMETHING_NEW: {message}");
            assert_eq!(
                got,
                (E_UPSTREAM_REFUSED, shown.as_str(), fix.as_str()),
                "issue {in_issue}: {e:?}"
            );
        }
    }
    assert_eq!(s.finish(), 0);
}

/// ISSUE-7858 (hub tb-68J50): the hub's error contract gives an issue only `code`, `message`
/// and `fix`. An issue with no `severity` is an error and one with no `block` names none; a
/// member that is there is still held to its grammar.
#[test]
fn r7858_an_issue_needs_only_code_message_and_fix() {
    use rdy_schema::Severity::{Error, Warning};
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let mut reply = |issue: Value| {
        let body = error_body("E_HUB_VALIDATION", "m", "f", &format!("[{issue}]"), "");
        served(&mut s, Reply::json(422, &body), || {
            hub.wire.state(&cx, &state_request())
        })
        .0
    };
    let bare = json!({"code": "E_HUB_VALIDATION", "message": "issue message", "fix": "issue fix"});
    let with = |name: &str, value: Value| {
        let mut v = bare.clone();
        v[name] = value;
        v
    };

    for (issue, severity, at) in [
        (bare.clone(), Error, None),
        (with("severity", json!("warning")), Warning, None),
        (with("severity", json!("error")), Error, None),
        (with("block", json!("D-0A000")), Error, Some("D-0A000")),
        (with("block", Value::Null), Error, None),
    ] {
        let e = err(reply(issue.clone()));
        assert_eq!(e.code, "E_HUB_VALIDATION", "{issue}");
        let i = &e.issues[0];
        assert_eq!(
            (i.code, i.message.as_str(), i.fix.as_str()),
            ("E_HUB_VALIDATION", "issue message", "issue fix"),
            "{issue}"
        );
        assert_eq!(
            (i.severity, i.block.clone()),
            (severity, at.map(block)),
            "{issue}"
        );
    }

    let without = |name: &str| {
        let mut v = bare.clone();
        v.as_object_mut().unwrap().remove(name);
        v
    };
    for issue in [
        with("severity", json!("fatal")),
        with("severity", Value::Null),
        with("block", json!("not-a-block")),
        with("block", json!(7)),
        without("code"),
        without("message"),
        without("fix"),
    ] {
        let r = reply(issue.clone());
        assert!(
            matches!(&r, Err(e) if e.code == E_UPSTREAM_PROTOCOL),
            "{issue}: {r:?}"
        );
    }
}

/// Every `E_*` declared in error.rs and brief.rs maps to its own static spelling, and the hub's
/// copy of a core code reaches the caller unchanged.
#[test]
fn hpb7_every_core_error_keeps_its_static_code() {
    let mut declared = Vec::new();
    for source in [
        include_str!("../src/error.rs"),
        include_str!("../src/brief.rs"),
    ] {
        for line in source.lines() {
            let Some(rest) = line.trim().strip_prefix("pub const E_") else {
                continue;
            };
            let (name, value) = rest
                .split_once(": &str = ")
                .expect("one-line &str constant");
            let value = value.trim_end_matches(';').trim_matches('"');
            assert_eq!(format!("E_{name}"), value, "a constant spells its own name");
            declared.push(value.to_string());
        }
    }
    assert_eq!(declared.len(), 120, "{declared:?}");
    for code in [
        "E_STREAM_TRUNCATED",
        "E_STREAM_PURPOSE",
        "E_REPO_MISMATCH",
        "E_BRIEF_REQUIRED",
        "E_BRIEF_STALE",
        "E_PLAN_ITEM",
        "E_DEFERRAL_OPEN",
        "E_FOREIGN_VERSION",
        "E_FOREIGN_READ_ONLY",
        "E_INSTRUCTION_LOCKED",
    ] {
        assert!(declared.iter().any(|d| d == code), "{code}");
    }
    for code in &declared {
        let found = core_error_code(code).unwrap_or_else(|| panic!("{code} is not looked up"));
        assert_eq!(found, code.as_str());
    }
    for not in [
        "E_HUB_BUSY",
        "E_UNKNOWN",
        "e_io",
        "E_IO ",
        "W_PUBLICATION_REFERENCE",
        "",
    ] {
        assert_eq!(core_error_code(not), None, "{not}");
    }

    // Through the wire: each core code, at the hub's refusal status, keeps its code and text.
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    for code in &declared {
        let body = error_body(code, "the hub's copy", "its fix", "[]", "");
        let (r, _) = served(&mut s, Reply::json(422, &body), || {
            hub.wire.state(&cx, &state_request())
        });
        let e = err(r);
        assert_eq!(
            (e.code, e.message.as_str(), e.fix.as_str()),
            (code.as_str(), "the hub's copy", "its fix")
        );
    }
    assert_eq!(s.finish(), 0);
}

/// Unknown compatible and read-only features do not block the upload; an unknown incompatible
/// one does. Malformed feature lists are refused.
#[test]
fn hpb7_feature_compatibility_is_not_an_empty_set_guard() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let ok = [
        "[]",
        r#"[{"name":"future_feature","class":"compatible"}]"#,
        r#"[{"name":"a-1","class":"read_only"},{"name":"b_2","class":"compatible"}]"#,
    ];
    for features in ok {
        let (r, _) = served(
            &mut s,
            Reply::json(200, &state_reply(features, "null")),
            || hub.wire.state(&cx, &state_request()),
        );
        r.unwrap_or_else(|e| panic!("{features}: {e:?}"));
    }
    let name_128 = "n".repeat(128);
    let (r, _) = served(
        &mut s,
        Reply::json(
            200,
            &state_reply(
                &format!(r#"[{{"name":"{name_128}","class":"compatible"}}]"#),
                "null",
            ),
        ),
        || hub.wire.state(&cx, &state_request()),
    );
    r.unwrap();
    let refused = [
        r#"[{"name":"future_feature","class":"incompatible"}]"#.to_string(),
        r#"[{"name":"a","class":"compatible"},{"name":"z","class":"incompatible"}]"#.to_string(),
        r#"[{"name":"b","class":"compatible"},{"name":"a","class":"compatible"}]"#.to_string(),
        r#"[{"name":"a","class":"compatible"},{"name":"a","class":"read_only"}]"#.to_string(),
        r#"[{"name":"","class":"compatible"}]"#.to_string(),
        r#"[{"name":"has space","class":"compatible"}]"#.to_string(),
        format!(r#"[{{"name":"{}","class":"compatible"}}]"#, "n".repeat(129)),
        r#"[{"name":"a","class":"readonly"}]"#.to_string(),
        r#"[{"name":"a"}]"#.to_string(),
        r#"["a"]"#.to_string(),
    ];
    for features in &refused {
        let (r, _) = served(
            &mut s,
            Reply::json(200, &state_reply(features, "null")),
            || hub.wire.state(&cx, &state_request()),
        );
        protocol(r);
    }
    assert_eq!(s.finish(), 0);
}

/// A lost reply is never followed by a second request: reads report the transport, writes
/// report that they may have completed.
#[test]
fn hpb7_no_call_retries_after_a_lost_reply() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let remote = format!("{}{REMOTE}", s.origin());
    let keys = sorted(vec![key(1, 1)]);
    let files = vec![FileIdentity {
        hash: h(1),
        size: 1,
    }];
    let m = manifest();
    let rec = record(None, &m);
    type Call<'a> = Box<dyn Fn() -> Result<String, RdyError> + 'a>;
    let calls: Vec<(&str, &str, Call)> = vec![
        (
            "discovery",
            E_UPSTREAM_TRANSPORT,
            Box::new(|| hub.wire.discovery(&cx, &remote).map(|d| format!("{d:?}"))),
        ),
        (
            "state",
            E_UPSTREAM_TRANSPORT,
            Box::new(|| {
                hub.wire
                    .state(&cx, &state_request())
                    .map(|d| format!("{d:?}"))
            }),
        ),
        (
            "known",
            E_UPSTREAM_TRANSPORT,
            Box::new(|| hub.wire.known(&cx, PUSH, &keys).map(|d| format!("{d:?}"))),
        ),
        (
            "files known",
            E_UPSTREAM_TRANSPORT,
            Box::new(|| {
                hub.wire
                    .known_files(&cx, PUSH, &files)
                    .map(|d| format!("{d:?}"))
            }),
        ),
        (
            "objects",
            E_UPSTREAM_UNCERTAIN,
            Box::new(|| {
                let mut b = Cursor::new(b"abc".to_vec());
                hub.wire
                    .put_objects(&cx, PUSH, &mut b, 3)
                    .map(|d| format!("{d:?}"))
            }),
        ),
        (
            "file",
            E_UPSTREAM_UNCERTAIN,
            Box::new(|| {
                let mut b = Cursor::new(vec![7u8]);
                hub.wire
                    .put_file(&cx, PUSH, &files[0], "text/plain", &mut b)
                    .map(|d| format!("{d:?}"))
            }),
        ),
        (
            "publish",
            E_UPSTREAM_UNCERTAIN,
            Box::new(|| {
                hub.wire
                    .publish(&cx, PUSH, SITE, &rec, &m, None)
                    .map(|d| format!("{d:?}"))
            }),
        ),
    ];
    for (name, code, call) in &calls {
        let before = s.requests().len();
        let accepted = s.accepted();
        s.reply(Reply::Close);
        s.accept_n(1);
        let e = err(call());
        assert_eq!(e.code, *code, "{name}");
        assert_eq!(s.requests().len(), before + 1, "{name}: one request");
        assert_eq!(s.accepted(), accepted + 1, "{name}: one connection");
    }
    // An invalid reply to a write is uncertain too, still with one request; to a read, it is
    // the protocol refusal.
    let (r, _) = served(
        &mut s,
        Reply::json(201, r#"{"id":"pub_1","state":"live","url":"u"}"#),
        || hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None),
    );
    assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN);
    let mut b = Cursor::new(b"abc".to_vec());
    let (r, _) = served(
        &mut s,
        Reply::json(202, r#"{"records":1,"bytes":3}"#),
        || hub.wire.put_objects(&cx, PUSH, &mut b, 3),
    );
    assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN);
    let (r, _) = served(&mut s, Reply::json(201, &state_reply("[]", "null")), || {
        hub.wire.state(&cx, &state_request())
    });
    protocol(r);
    // A refusal before sending is a transport failure, never uncertain: a bad push id and a
    // missing sync base send nothing.
    let mut b = Cursor::new(b"abc".to_vec());
    assert_eq!(
        err(unsent(&[&s], || hub.wire.put_objects(
            &cx,
            "NOT-A-PUSH",
            &mut b,
            3
        )))
        .code,
        E_BAD_INPUT
    );
    let no_base = hub.cx_with(None, Some("r7"));
    assert_eq!(
        err(unsent(&[&s], || hub
            .wire
            .publish(&no_base, PUSH, SITE, &rec, &m, None)))
        .code,
        E_BAD_INPUT
    );
    assert_eq!(
        err(unsent(&[&s], || hub
            .wire
            .publish(&cx, PUSH, "-docs", &rec, &m, None)))
        .code,
        E_BAD_INPUT
    );
    assert_eq!(s.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// Fix round 1 regressions
// ---------------------------------------------------------------------------------------------

/// A global allocator that counts, on a thread that asks for it, the allocations of one size.
/// Other threads and other tests run unwatched, so the count is this call's alone.
mod sized_alloc {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    pub struct Sized;

    thread_local! {
        /// The watched size and how many allocations of it this thread made.
        static WATCH: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    }

    fn note(size: usize) {
        let _ = WATCH.try_with(|w| {
            if let Some((watched, n)) = w.get()
                && watched == size
            {
                w.set(Some((watched, n + 1)));
            }
        });
    }

    // SAFETY: every call goes to `System` with the caller's arguments unchanged.
    #[allow(unsafe_code)]
    unsafe impl GlobalAlloc for Sized {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc` requires.
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            note(layout.size());
            // SAFETY: the caller's layout, as `GlobalAlloc::alloc_zeroed` requires.
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: `ptr` came from `System` with `layout` (every allocation here is System's).
            unsafe { System.dealloc(ptr, layout) }
        }
        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            note(new_size);
            // SAFETY: `ptr` came from `System` with `layout`; the caller's new size.
            unsafe { System.realloc(ptr, layout, new_size) }
        }
    }

    /// `f`'s result and how many allocations of exactly `size` bytes this thread made in it.
    pub fn count<T>(size: usize, f: impl FnOnce() -> T) -> (T, usize) {
        WATCH.with(|w| w.set(Some((size, 0))));
        let out = f();
        let n = WATCH.with(|w| w.replace(None)).map_or(0, |(_, n)| n);
        (out, n)
    }
}

#[global_allocator]
static ALLOC: sized_alloc::Sized = sized_alloc::Sized;

/// A write's reply from something other than the hub (a proxy's 502 page, say) stays
/// `E_UPSTREAM_UNCERTAIN`, and its message names the status the upstream answered with. It never
/// quotes the reply's body. A read step's such reply is still the bare protocol refusal.
#[test]
fn hpb7_a_non_hub_reply_to_a_write_names_its_status() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let files = [FileIdentity {
        hash: h(1),
        size: 1,
    }];
    let m = manifest();
    let rec = record(None, &m);
    let page = b"<html><body>502 Bad Gateway from the proxy</body></html>";
    let headers = [
        "content-type: text/html".to_string(),
        format!("content-length: {}", page.len()),
        "connection: close".to_string(),
    ];
    for status in [502u16, 503, 504, 500] {
        let reply = || Reply::with_headers(status, &headers, page);
        let mut b = Cursor::new(vec![7u8]);
        let (file, _) = served(&mut s, reply(), || {
            hub.wire
                .put_file(&cx, PUSH, &files[0], "text/plain", &mut b)
        });
        let contents: [&[u8]; 2] = [b"ab", b"cd"];
        let mut body = Mem::new(&contents);
        let (batch, _) = served(&mut s, reply(), || hub.wire.put_files(&cx, PUSH, &mut body));
        let mut b = Cursor::new(b"abc".to_vec());
        let (objects, _) = served(&mut s, reply(), || {
            hub.wire.put_objects(&cx, PUSH, &mut b, 3)
        });
        let (publish, _) = served(&mut s, reply(), || {
            hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None)
        });
        let want = format!("the hub request may have completed; upstream answered {status}");
        for e in [err(file), err(batch), err(objects), err(publish)] {
            assert_eq!(e.code, E_UPSTREAM_UNCERTAIN, "{status}");
            assert_eq!(e.message, want);
            assert_eq!(e.upstream_status, Some(status));
            assert!(!format!("{e:?}").contains("proxy"), "{e:?}");
        }
        // A read step: the bare protocol refusal, with no status.
        let (state, _) = served(&mut s, reply(), || hub.wire.state(&cx, &state_request()));
        let (known, _) = served(&mut s, reply(), || hub.wire.known_files(&cx, PUSH, &files));
        for e in [err(state), err(known)] {
            assert_eq!(
                (e.code, e.message.as_str(), e.fix.as_str()),
                (
                    E_UPSTREAM_PROTOCOL,
                    UPSTREAM_PROTOCOL_MESSAGE,
                    UPSTREAM_PROTOCOL_FIX
                ),
                "{status}"
            );
            assert_eq!(e.upstream_status, None);
        }
    }
}

/// A stored tag reads at any length up to HA1's upload bound (1,048,576 bytes); the live site's
/// 256-byte limit on new names does not apply to a publication of an existing tag.
#[test]
fn hpb7_publication_takes_every_stored_tag_within_the_upload_bound() {
    let m = manifest();
    let mut rec = record(None, &m);
    // 257 bytes and more: a valid stored tag the site would not serve.
    rec.tag = format!("v1.0.0-{}", "a".repeat(250));
    let body = encode_publish(PUSH, SITE, &rec, &m, None).unwrap();
    let v: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(v["record"]["tag"], json!(rec.tag));
    // Exactly the upload bound.
    let max = 1_048_576;
    rec.tag = format!("v1.0.0-{}", "a".repeat(max - "v1.0.0-".len()));
    assert_eq!(rec.tag.len(), max);
    encode_publish(PUSH, SITE, &rec, &m, None).unwrap();
    // One byte past it: HA1's limit refusal, checked before the version grammar.
    rec.tag.push('a');
    let e = err(encode_publish(PUSH, SITE, &rec, &m, None));
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_LIMIT,
            "upload tag exceeds 1048576 bytes",
            "reduce the tag name to the stated limit"
        )
    );
    rec.tag = format!("x{}", "a".repeat(max));
    assert_eq!(
        err(encode_publish(PUSH, SITE, &rec, &m, None)).code,
        E_LIMIT
    );
    // Not a version: the version grammar's refusal.
    for name in ["v1.2", "release", "v1.2.0+build", ""] {
        rec.tag = name.to_string();
        let e = err(encode_publish(PUSH, SITE, &rec, &m, None));
        assert_eq!(e.code, rdy_engine::E_BAD_TAG_NAME, "{name}");
    }
    // The long tag reaches the hub through the wire as well.
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    rec.tag = format!("v1.0.0-{}", "a".repeat(250));
    let (r, req) = served(&mut s, Reply::json(201, CANDIDATE), || {
        hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None)
    });
    r.unwrap();
    let sent: Value = serde_json::from_slice(&req.body).unwrap();
    assert_eq!(sent["record"]["tag"], json!(rec.tag));
    assert_eq!(s.finish(), 0);
}

/// A refusal with more issues than its 200-issue bound is refused before the issues past the
/// bound are allocated: of 10,000 issue messages, at most 200 are ever built.
#[test]
fn hpb7_error_issues_stop_at_their_bound_before_allocation() {
    /// An odd message length no other allocation of the exchange shares.
    const LEN: usize = 1009;
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let keys = sorted(vec![key(1, 1)]);
    let message = "m".repeat(LEN);
    let issues = |n: usize| {
        let one = format!(
            r#"{{"severity":"error","code":"E_HUB_VALIDATION","block":null,"message":"{message}","fix":"f"}}"#
        );
        format!("[{}]", vec![one; n].join(","))
    };
    // 200 issues: kept, each message built once by the decoder and once by the whole-reply token
    // scan (D-N8PR2), which parses the bounded body.
    let body = error_body("E_HUB_VALIDATION", "m", "f", &issues(200), "");
    let ((r, _), n) = sized_alloc::count(LEN, || {
        served(&mut s, Reply::json(422, &body), || {
            hub.wire.known(&cx, PUSH, &keys)
        })
    });
    let e = err(r);
    assert_eq!((e.code, e.issues.len()), ("E_HUB_VALIDATION", 201));
    assert_eq!(n, 400, "each kept message once, and once in the token scan");
    // 10,000 issues, within the known reply's byte and value caps: refused, and no message past
    // the 200th is built.
    let body = error_body("E_HUB_VALIDATION", "m", "f", &issues(10_000), "");
    assert!(body.len() <= KNOWN_REPLY_BYTES, "{}", body.len());
    let ((r, _), n) = sized_alloc::count(LEN, || {
        served(&mut s, Reply::json(422, &body), || {
            hub.wire.known(&cx, PUSH, &keys)
        })
    });
    protocol(r);
    assert!(n <= 200, "{n} issue messages built");
    assert_eq!(s.finish(), 0);
}

/// A token in `corrected`, however its JSON escapes spell it and at any depth, as a string or a
/// key, discards the whole body: a read is the protocol refusal and a sent write uncertain.
#[test]
fn hpb7_escaped_tokens_in_corrected_discard_the_body() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let m = manifest();
    let rec = record(None, &m);
    // Its first `r` as a JSON `\u` escape: the raw body never holds the token's text.
    let r_escaped = format!("\\u{:04x}", u32::from('r'));
    assert_eq!(r_escaped.len(), 6);
    let escape = |t: &str| t.replacen('r', &r_escaped, 1);
    // A harmless `corrected` is still bounded and discarded, and the refusal kept.
    let plain = error_body(
        "E_HUB_VALIDATION",
        "m",
        "f",
        "[]",
        r#","corrected":{"a":{"b":["fine",1,null]}}"#,
    );
    let (r, _) = served(&mut s, Reply::json(422, &plain), || {
        hub.wire.state(&cx, &state_request())
    });
    assert_eq!(err(r).code, "E_HUB_VALIDATION");
    for token in [ACCESS, REFRESH, REFRESH_X] {
        let t = escape(token);
        assert!(!t.contains(token));
        for corrected in [
            format!(r#","corrected":{{"a":{{"b":["x","{t}"]}}}}"#),
            format!(r#","corrected":{{"a":[{{"{t}":1}}]}}"#),
            format!(r#","corrected":{{"{t}":null}}"#),
            format!(r#","corrected":{{"a":"before {t} after"}}"#),
        ] {
            let body = error_body("E_HUB_VALIDATION", "m", "f", "[]", &corrected);
            let (r, _) = served(&mut s, Reply::json(422, &body), || {
                hub.wire.state(&cx, &state_request())
            });
            protocol(r);
            let (r, _) = served(&mut s, Reply::json(422, &body), || {
                hub.wire.publish(&cx, PUSH, SITE, &rec, &m, None)
            });
            let e = err(r);
            assert_eq!(e.code, E_UPSTREAM_UNCERTAIN, "{corrected}");
            assert!(!format!("{e:?}").contains(token));
        }
    }
    assert_eq!(s.finish(), 0);
}

/// The spellings of a token a hostile success reply can carry: as given, with its first `r` or
/// its first `_` as a JSON `\u` escape (the raw body then never holds the token or a prefix).
fn json_spellings(token: &str) -> [String; 3] {
    let u = |c: char| format!("\\u{:04x}", u32::from(c));
    [
        token.to_string(),
        token.replacen('r', &u('r'), 1),
        token.replacen('_', &u('_'), 1),
    ]
}

/// The 40 secret characters of a hub token: no output may hold them in any spelling.
fn secret_of(token: &str) -> &str {
    &token[7..47]
}

/// A successful discovery or state reply that holds the bearer or a token prefix in any string,
/// JSON-escaped or percent-encoded, is refused like a refusal that echoes one: the reply's text
/// never reaches the caller.
#[test]
fn hpb7_successful_replies_that_echo_a_token_are_refused() {
    let mut a = Server::start();
    let hub = Hub::new(&a, &[], &[]);
    let fresh = hub.cx_with(None, Some("r7"));
    let cx = hub.cx();
    let remote = format!("{}{REMOTE}", a.origin());
    for token in [ACCESS, REFRESH, REFRESH_X] {
        let percent = token.replacen('_', "%5F", 1);
        let mut bases: Vec<String> = Vec::new();
        for t in json_spellings(token).iter().chain([&percent]) {
            bases.push(format!("/sync/{t}"));
            bases.push(format!("{}/sync/{t}", a.origin()));
        }
        for base in &bases {
            let reply = format!(r#"{{"sync_base":"{base}","protocols":[1]}}"#);
            let (r, _) = served(&mut a, Reply::json(200, &reply), || {
                hub.wire.discovery(&fresh, &remote)
            });
            assert!(!format!("{r:?}").contains(secret_of(token)), "{base}");
            protocol(r);
        }
        for t in json_spellings(token) {
            let features = format!(r#"[{{"name":"{t}","class":"compatible"}}]"#);
            let (r, _) = served(
                &mut a,
                Reply::json(200, &state_reply(&features, "null")),
                || hub.wire.state(&cx, &state_request()),
            );
            assert!(!format!("{r:?}").contains(secret_of(token)), "{t}");
            protocol(r);
        }
    }
    // The same replies without a token or a prefix are taken.
    let reply = r#"{"sync_base":"/sync/rdy_h_plain%5Fname","protocols":[1]}"#;
    let (r, _) = served(&mut a, Reply::json(200, reply), || {
        hub.wire.discovery(&fresh, &remote)
    });
    r.unwrap();
    let features = r#"[{"name":"rdyh-a_plain","class":"compatible"}]"#;
    let (r, _) = served(
        &mut a,
        Reply::json(200, &state_reply(features, "null")),
        || hub.wire.state(&cx, &state_request()),
    );
    r.unwrap();
    assert_eq!(a.finish(), 0);
}

/// Debug prints a sync base only as its origin and a feature only by its class, so a base or a
/// feature name that holds a token (in any spelling) is never printed: not by Discovery, not by
/// an UploadContext that copied the base, not by PublishState.
#[test]
fn hpb7_debug_never_prints_untrusted_reply_text() {
    let install = Origin::parse("https://hub.invalid").unwrap();
    for token in [ACCESS, REFRESH, REFRESH_X] {
        let secret = secret_of(token);
        let percent = token.replacen('_', "%5F", 1);
        for t in [token, percent.as_str()] {
            let base = format!("https://hub.invalid/sync/{t}");
            let d = Discovery {
                sync_base: base.clone(),
                protocols: vec![1],
            };
            let cx = UploadContext {
                install: install.clone(),
                sync_base: Some(base),
                ca_file: None,
                claim: claim(Some("r7")),
                bearer: Secret::new(REFRESH),
                zstd: false,
            };
            for text in [format!("{d:?}"), format!("{cx:?}")] {
                assert!(!text.contains(secret), "{text}");
                assert!(text.contains("https://hub.invalid"), "{text}");
            }
        }
        let st = PublishState {
            canon: None,
            repo_id: None,
            rdy: "0.10.0".into(),
            stream_read: vec![2],
            stream_write: vec![2],
            features: vec![FeatureUse {
                name: token.into(),
                class: FeatureClass::Compatible,
            }],
            min_rdy: None,
            batch_bytes: 1,
            batch_records: 1,
            quarantine_seconds: 1,
            profile: None,
            audience: None,
            artifact_bytes: 1,
            artifact_files: 1,
            zstd: false,
            core_features: None,
            published_tags: None,
        };
        let text = format!("{st:?}");
        assert!(!text.contains(secret), "{text}");
        assert!(text.contains("Compatible"), "{text}");
    }
}

/// A sync base the origin fence admits in another spelling of the same URL is taken in its
/// canonical form: an upper-case scheme and an empty path.
#[test]
fn hpb7_discovery_takes_harmless_spellings_of_an_admitted_base() {
    let mut a = Server::start();
    let hub = Hub::new(&a, &[], &[]);
    let cx = hub.cx_with(None, Some("r7"));
    let remote = format!("{}{REMOTE}", a.origin());
    let host = a.origin()["https://".len()..].to_string();
    for (given, canonical) in [
        (
            format!("HTTPS://{host}/sync"),
            format!("https://{host}/sync"),
        ),
        (
            format!("Https://{host}/sync/"),
            format!("https://{host}/sync/"),
        ),
        (format!("https://{host}"), format!("https://{host}/")),
    ] {
        let reply = format!(r#"{{"sync_base":{},"protocols":[1]}}"#, json!(given));
        let (r, _) = served(&mut a, Reply::json(200, &reply), || {
            hub.wire.discovery(&cx, &remote)
        });
        assert_eq!(r.unwrap().sync_base, canonical, "{given}");
    }
    // The empty path's routes sit at the root.
    let root = hub.cx_with(Some(format!("https://{host}/")), Some("r7"));
    let (r, req) = served(&mut a, Reply::json(200, &state_reply("[]", "null")), || {
        hub.wire.state(&root, &state_request())
    });
    r.unwrap();
    assert_eq!(req.target, "/state");
    // Dot segments are refused in the raw text, before the parser removes them.
    for bad in [
        format!("HTTPS://{host}/a/../sync"),
        format!("https://{host}/a/%2E%2e/sync"),
        format!("https://{host}/sync/."),
        format!("https://{host}//sync"),
    ] {
        let reply = format!(r#"{{"sync_base":{},"protocols":[1]}}"#, json!(bad));
        let (r, _) = served(&mut a, Reply::json(200, &reply), || {
            hub.wire.discovery(&cx, &remote)
        });
        protocol(r);
    }
    assert_eq!(a.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// np2: hub replies ignore unknown members; the token scan covers the whole reply (D-N8PR2)
// ---------------------------------------------------------------------------------------------

/// A marker an ignored member carries: no result or error may hold it.
const NP2_MARKER: &str = "np2-marker-7Kq";

/// One upload step, run against one queued reply: its status, the reply it takes, and whether a
/// lost reply makes the step uncertain (a write) or a protocol failure (a read).
struct Np2Step {
    name: &'static str,
    status: u16,
    body: String,
    write: bool,
}

fn np2_files() -> Vec<FileIdentity> {
    (1..=8)
        .map(|n| FileIdentity {
            hash: h(n),
            size: u64::from(n),
        })
        .collect()
}

fn np2_keys() -> Vec<ObjectKey> {
    sorted(vec![key(1, 1), key(1, 2), key(3, 3)])
}

/// Every success reply the upload client decodes, and a refusal on a read and on a write.
fn np2_steps() -> Vec<Np2Step> {
    let keys = np2_keys();
    let mut files: Vec<Hash> = np2_files().iter().map(|f| f.hash).collect();
    files.sort();
    let features = r#"[{"name":"f-one","class":"compatible"}]"#;
    let profile = format!(r#"{{"id":"PUB-0A1B2","version":"{}"}}"#, h(8));
    let issues = r#"[{"severity":"error","code":"E_HUB_VALIDATION","block":null,"message":"im","fix":"if"}]"#;
    let refusal = error_body("E_HUB_VALIDATION", "hub says", "hub fix", issues, "");
    let step = |name, status, body: String, write| Np2Step {
        name,
        status,
        body,
        write,
    };
    vec![
        step(
            "discovery",
            200,
            r#"{"sync_base":"/sync/v1/acme/designs","protocols":[1]}"#.into(),
            false,
        ),
        step("state", 200, state_reply(features, &profile), false),
        step(
            "known",
            200,
            format!(r#"{{"missing":[{{"kind":1,"hash":"{}"}}]}}"#, keys[0].hash),
            false,
        ),
        step("objects", 201, r#"{"records":3,"bytes":11}"#.into(), true),
        step(
            "files_known",
            200,
            format!(r#"{{"missing":["{}"]}}"#, files[0]),
            false,
        ),
        step(
            "files_put",
            201,
            format!(r#"{{"hash":"{}","size":4}}"#, h(2)),
            true,
        ),
        step("publish", 201, CANDIDATE.into(), true),
        step("refusal_read", 422, refusal.clone(), false),
        step("refusal_write", 422, refusal, true),
    ]
}

/// Runs `step` with `body` queued: the result's Debug text, or the error.
fn np2_run(s: &mut Server, hub: &Hub, step: &Np2Step, body: &str) -> Result<String, RdyError> {
    let cx = hub.cx();
    let fresh = hub.cx_with(None, Some("r7"));
    let remote = format!("{}{REMOTE}", s.origin());
    let reply = Reply::json(step.status, body);
    let m = manifest();
    let rec = record(Some(profile(h(8))), &m);
    let dbg = |r: Result<String, RdyError>| r;
    let (r, _) = served(s, reply, || match step.name {
        "discovery" => dbg(hub
            .wire
            .discovery(&fresh, &remote)
            .map(|v| format!("{v:?}"))),
        "state" | "refusal_read" => dbg(hub
            .wire
            .state(&cx, &state_request())
            .map(|v| format!("{v:?}"))),
        "known" => dbg(hub
            .wire
            .known(&cx, PUSH, &np2_keys())
            .map(|v| format!("{v:?}"))),
        "objects" => {
            let mut batch = Cursor::new(b"batch-bytes".to_vec());
            dbg(hub
                .wire
                .put_objects(&cx, PUSH, &mut batch, 11)
                .map(|v| format!("{v:?}")))
        }
        "files_known" => dbg(hub
            .wire
            .known_files(&cx, PUSH, &np2_files())
            .map(|v| format!("{v:?}"))),
        "files_put" => {
            let file = FileIdentity {
                hash: h(2),
                size: 4,
            };
            let mut bytes = Cursor::new(b"\x89PNG".to_vec());
            dbg(hub
                .wire
                .put_file(&cx, PUSH, &file, "image/png", &mut bytes)
                .map(|v| format!("{v:?}")))
        }
        "publish" | "refusal_write" => dbg(hub
            .wire
            .publish(&cx, PUSH, SITE, &rec, &m, None)
            .map(|v| format!("{v:?}"))),
        other => panic!("no step {other}"),
    });
    r
}

/// `body` with `member` as its first top-level member.
fn np2_with(body: &str, member: &str) -> String {
    body.replacen('{', &format!("{{{member},"), 1)
}

/// An error's whole text: code, message, fix and every issue.
fn np2_error_text(e: &RdyError) -> String {
    let mut out = format!("{} {} {}", e.code, e.message, e.fix);
    for i in &e.issues {
        out.push_str(&format!(" {} {} {}", i.code, i.message, i.fix));
    }
    out.push_str(&format!(" {e:?}"));
    out
}

/// The results, compared: an Ok result's text, or an error's code, message and fix.
fn np2_outcome(r: &Result<String, RdyError>) -> String {
    match r {
        Ok(v) => format!("ok {v}"),
        Err(e) => format!("err {}", np2_error_text(e)),
    }
}

/// The unknown members each reply kind must ignore, of every JSON type, at the top level.
fn np2_ignored_members() -> Vec<String> {
    let m = NP2_MARKER;
    vec![
        format!(r#""np2_extra":"{m}""#),
        r#""np2_extra":42"#.into(),
        r#""np2_extra":-1.5"#.into(),
        r#""np2_extra":true"#.into(),
        r#""np2_extra":null"#.into(),
        format!(r#""np2_extra":{{"a":{{"b":["{m}",null]}}}}"#),
        format!(r#""np2_extra":[1,["{m}"]]"#),
        format!(r#""{m}":1"#),
    ]
}

/// D-N8PR2: an unknown member of any type, in any reply the upload client decodes (success or
/// refusal), is ignored: the step gives the same result as without it, and nothing of the member
/// reaches the result or the error.
#[test]
fn np2_publish_replies_ignore_unknown_members() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    for step in np2_steps() {
        let want = np2_outcome(&np2_run(&mut s, &hub, &step, &step.body));
        assert!(
            !want.contains(E_UPSTREAM_PROTOCOL) && !want.contains(E_UPSTREAM_UNCERTAIN),
            "{}: {want}",
            step.name
        );
        for member in np2_ignored_members() {
            let body = np2_with(&step.body, &member);
            let got = np2_outcome(&np2_run(&mut s, &hub, &step, &body));
            assert_eq!(got, want, "{}: {member}", step.name);
            assert!(!got.contains(NP2_MARKER), "{}: {got}", step.name);
        }
    }
    // Unknown members inside known nested objects: a state feature, its profile, an issue.
    let nested = [
        (
            "state",
            state_reply(
                &format!(r#"[{{"name":"f-one","class":"compatible","np2":"{NP2_MARKER}"}}]"#),
                &format!(
                    r#"{{"id":"PUB-0A1B2","version":"{}","audience":"org","np2":{{"a":1}}}}"#,
                    h(8)
                ),
            ),
        ),
        (
            "refusal_read",
            error_body(
                "E_HUB_VALIDATION",
                "hub says",
                "hub fix",
                &format!(
                    r#"[{{"severity":"error","code":"E_HUB_VALIDATION","block":null,"message":"im","fix":"if","np2":"{NP2_MARKER}"}}]"#
                ),
                "",
            ),
        ),
    ];
    for (name, body) in nested {
        let step = np2_steps().into_iter().find(|x| x.name == name).unwrap();
        let want = np2_outcome(&np2_run(&mut s, &hub, &step, &step.body));
        let got = np2_outcome(&np2_run(&mut s, &hub, &step, &body));
        assert_eq!(got, want, "{name}: nested");
        assert!(!got.contains(NP2_MARKER), "{name}: {got}");
    }
    assert_eq!(s.finish(), 0);
}

/// The hub's error reply may add `key` (a string) and `args` (an object of strings): the client
/// ignores both. The refusal decodes to the same status class, code, message, fix and request id
/// as without them, on a read and on a write, and neither member becomes a required field.
#[test]
fn r5908_error_key_and_args_are_ignored() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let issues = r#"[{"severity":"error","code":"E_HUB_VALIDATION","block":null,"message":"im","fix":"if"}]"#;
    let plain = error_body("E_HUB_VALIDATION", "hub says", "hub fix", issues, "");
    let added = error_body(
        "E_HUB_VALIDATION",
        "hub says",
        "hub fix",
        issues,
        r#","key":"repo.write.refused","args":{"repo":"acme/docs","reason":"test"}"#,
    );
    for name in ["refusal_read", "refusal_write"] {
        let step = np2_steps().into_iter().find(|x| x.name == name).unwrap();
        let want = np2_run(&mut s, &hub, &step, &plain);
        let got = np2_run(&mut s, &hub, &step, &added);
        let (want, got) = (
            want.expect_err("the plain refusal fails"),
            got.expect_err("the refusal with key and args fails"),
        );
        // The same refusal: not a protocol failure for the unknown members.
        assert_eq!(got.code, "E_HUB_VALIDATION", "{name}: {got:?}");
        assert_eq!(
            (got.code, got.message.as_str(), got.fix.as_str()),
            (want.code, want.message.as_str(), want.fix.as_str()),
            "{name}"
        );
        assert_eq!(
            (got.message.as_str(), got.fix.as_str()),
            ("hub says", "hub fix")
        );
        assert!(
            got.issues
                .iter()
                .any(|i| i.message == "hub request req_0001"),
            "{name}: the request id is kept: {got:?}"
        );
        assert_ne!(got.code, E_UPSTREAM_PROTOCOL, "{name}");
        assert_eq!(
            np2_outcome(&Err(got)),
            np2_outcome(&Err(want)),
            "{name}: same decoded refusal"
        );
        // The members themselves reach nothing.
        let again = np2_run(&mut s, &hub, &step, &added).unwrap_err();
        let text = np2_error_text(&again);
        assert!(
            !text.contains("repo.write.refused") && !text.contains("acme/docs"),
            "{name}: {text}"
        );
    }
    assert_eq!(s.finish(), 0);
}

/// The spellings of `text` a hostile reply can hide it in: as given, its first `r` or `_` as a
/// JSON `\u` escape, and its first `_` percent-encoded.
fn np2_spellings(text: &str) -> Vec<String> {
    let u = |c: char| format!("\\u{:04x}", u32::from(c));
    vec![
        text.to_string(),
        text.replacen('r', &u('r'), 1),
        text.replacen('_', &u('_'), 1),
        text.replacen('_', "%5F", 1),
    ]
}

/// The members that hide `t` in an ignored member: as its value, its key, deep in an object and
/// inside an array.
fn np2_hiding_members(t: &str) -> Vec<String> {
    vec![
        format!(r#""np2_extra":"np2hide {t} np2hide""#),
        format!(r#""{t}":1"#),
        format!(r#""np2_extra":{{"a":{{"b":{{"c":"{t}"}}}}}}"#),
        format!(r#""np2_extra":[1,["{t}"]]"#),
    ]
}

/// D-N8PR2: the token scan covers every key and string of the whole reply, ignored members
/// included, as given, JSON-escaped and percent-decoded: an ignored member that holds the bearer,
/// another token or a bare token prefix makes the reply invalid (a protocol failure on a read, an
/// uncertain result on a write), and its text never reaches the error.
#[test]
fn np2_publish_replies_refuse_a_token_in_an_ignored_member() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    // The bearer, another install's token, and the bare prefixes with no token.
    let hidden = [ACCESS, REFRESH_X, "rdyh_", "rdyx_"];
    for step in np2_steps() {
        for text in hidden {
            for t in np2_spellings(text) {
                for member in np2_hiding_members(&t) {
                    let body = np2_with(&step.body, &member);
                    let r = np2_run(&mut s, &hub, &step, &body);
                    let e = match r {
                        Err(e) => e,
                        Ok(v) => panic!("{}: {member} was taken: {v}", step.name),
                    };
                    let want = if step.write {
                        E_UPSTREAM_UNCERTAIN
                    } else {
                        E_UPSTREAM_PROTOCOL
                    };
                    assert_eq!(e.code, want, "{}: {member}", step.name);
                    let all = np2_error_text(&e);
                    assert!(!all.contains("np2hide"), "{}: {all}", step.name);
                    if text.len() > 5 {
                        assert!(!all.contains(secret_of(text)), "{}: {all}", step.name);
                    }
                }
            }
        }
    }
    assert_eq!(s.finish(), 0);
}

/// D-N8PR2: a known member a reply needs, missing or of the wrong type, still breaks the contract
/// when an unknown member is beside it: ignoring one member never masks another fault.
#[test]
fn np2_publish_known_member_faults_still_fail_beside_an_unknown_member() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let extra = format!(r#""np2_extra":"{NP2_MARKER}""#);
    let state = np2_steps().into_iter().find(|x| x.name == "state").unwrap();
    let faults = [
        state.body.replace(r#""canon":null,"#, ""),
        state
            .body
            .replace(r#""batch_records":100000"#, r#""batch_records":"100000""#),
        state.body.replace(
            r#""quarantine_seconds":86400"#,
            r#""quarantine_hours":86400"#,
        ),
    ];
    for body in &faults {
        let r = np2_run(&mut s, &hub, &state, &np2_with(body, &extra));
        let e = err(r);
        assert_eq!(e.code, E_UPSTREAM_PROTOCOL, "{body}");
        assert!(!np2_error_text(&e).contains(NP2_MARKER));
    }
    let publish = np2_steps()
        .into_iter()
        .find(|x| x.name == "publish")
        .unwrap();
    for body in [
        publish.body.replace(r#""state":"candidate","#, ""),
        publish
            .body
            .replace(r#""state":"candidate""#, r#""state":1"#),
    ] {
        let r = np2_run(&mut s, &hub, &publish, &np2_with(&body, &extra));
        let e = err(r);
        assert_eq!(e.code, E_UPSTREAM_UNCERTAIN, "{body}");
        assert!(!np2_error_text(&e).contains(NP2_MARKER));
    }
    assert_eq!(s.finish(), 0);
}

/// The known reply naming every key in `keys`, each element with `member` added when given, and
/// `pad` more zeros in an added top-level member when given.
fn np2_known_reply(keys: &[ObjectKey], member: Option<&str>, pad: Option<usize>) -> String {
    let extra = member.map(|m| format!(",{m}")).unwrap_or_default();
    let all: Vec<String> = keys
        .iter()
        .map(|k| format!(r#"{{"kind":{},"hash":"{}"{extra}}}"#, k.kind, k.hash))
        .collect();
    let pad = pad
        .map(|n| format!(r#","np2_pad":[{}]"#, vec!["0"; n].join(",")))
        .unwrap_or_default();
    format!(r#"{{"missing":[{}]{pad}}}"#, all.join(","))
}

/// The files/known reply naming every hash in `hashes`, with `pad` more zeros in an added
/// top-level member when given.
fn np2_files_reply(hashes: &[Hash], pad: Option<usize>) -> String {
    let all: Vec<String> = hashes.iter().map(|h| format!("\"{h}\"")).collect();
    let pad = pad
        .map(|n| format!(r#","np2_pad":[{}]"#, vec!["0"; n].join(",")))
        .unwrap_or_default();
    format!(r#"{{"missing":[{}]{pad}}}"#, all.join(","))
}

/// D-N8PR2 (fix round 1): at the most keys a known request names, a reply that lists every key
/// with an added member on every element is taken (the element is read through an open wire
/// type, then built as the store's closed ObjectKey); the value budget is capped at the global
/// 1,000,000 values, and a reply one value over it still fails.
#[test]
fn np2_known_takes_an_added_member_on_every_element_at_the_maximum_count() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let keys: Vec<ObjectKey> = (0..MAX_KNOWN_KEYS as u32)
        .map(|i| ObjectKey {
            kind: 1 + (i % 3) as u8,
            hash: Hash::of(&i.to_le_bytes()),
        })
        .collect();
    let keys = sorted(keys);
    let member = r#""np2":"x""#;
    let reply = np2_known_reply(&keys, Some(member), None);
    assert!(reply.len() <= KNOWN_REPLY_BYTES);
    let (r, _) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known(&cx, PUSH, &keys)
    });
    assert_eq!(r.unwrap(), keys);
    // `missing`, then per key one element and three members: 400,001 values. The budget is
    // min(keys*12+64, 1,000,000) = 1,000,000; the pad member is one value more.
    let used = 1 + 4 * MAX_KNOWN_KEYS + 1;
    let fits = MAX_JSON_VALUES - used;
    let reply = np2_known_reply(&keys, Some(member), Some(fits));
    assert!(reply.len() <= KNOWN_REPLY_BYTES);
    let (r, _) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known(&cx, PUSH, &keys)
    });
    assert_eq!(r.unwrap(), keys);
    let reply = np2_known_reply(&keys, Some(member), Some(fits + 1));
    let (r, _) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known(&cx, PUSH, &keys)
    });
    protocol(r);
    assert_eq!(s.finish(), 0);
}

/// D-N8PR2 (fix round 1): a known reply's budget is keys*12+64 values: a small reply with added
/// members up to it is taken, one value over it fails.
#[test]
fn np2_known_reply_over_its_new_budget_fails() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let keys = np2_keys();
    let budget = keys.len() * 12 + 64;
    // `missing`, one element with two members, and the pad member: 5 values before the pad.
    let fits = budget - 5;
    let missing = &keys[..1];
    let (r, _) = served(
        &mut s,
        Reply::json(200, &np2_known_reply(missing, None, Some(fits))),
        || hub.wire.known(&cx, PUSH, &keys),
    );
    assert_eq!(r.unwrap(), missing.to_vec());
    let (r, _) = served(
        &mut s,
        Reply::json(200, &np2_known_reply(missing, None, Some(fits + 1))),
        || hub.wire.known(&cx, PUSH, &keys),
    );
    protocol(r);
    assert_eq!(s.finish(), 0);
}

/// D-N8PR2 (fix round 1): files/known elements are bare hash strings, so a member can only be
/// added beside `missing`. At the most files a request names, the budget is files*4+64 values:
/// a full reply with an added member up to it is taken, one value over it fails.
#[test]
fn np2_files_known_takes_added_members_at_the_maximum_count() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let files: Vec<FileIdentity> = (0..MAX_KNOWN_FILES as u32)
        .map(|i| FileIdentity {
            hash: Hash::of(&i.to_be_bytes()),
            size: u64::from(i) + 1,
        })
        .collect();
    let mut hashes: Vec<Hash> = files.iter().map(|f| f.hash).collect();
    hashes.sort();
    let budget = MAX_KNOWN_FILES * 4 + 64;
    assert!(budget <= MAX_JSON_VALUES);
    // `missing`, one element per hash, and the pad member.
    let fits = budget - (1 + MAX_KNOWN_FILES + 1);
    let reply = np2_files_reply(&hashes, Some(fits));
    assert!(reply.len() <= FILES_KNOWN_REPLY_BYTES);
    let (r, _) = served(&mut s, Reply::json(200, &reply), || {
        hub.wire.known_files(&cx, PUSH, &files)
    });
    assert_eq!(r.unwrap(), hashes);
    let (r, _) = served(
        &mut s,
        Reply::json(200, &np2_files_reply(&hashes, Some(fits + 1))),
        || hub.wire.known_files(&cx, PUSH, &files),
    );
    protocol(r);
    assert_eq!(s.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// files/put tar bodies
// ---------------------------------------------------------------------------------------------

/// A batch over in-memory files, each identified by its bytes.
struct Mem {
    files: Vec<FileIdentity>,
    bodies: Vec<Cursor<Vec<u8>>>,
}

impl Mem {
    fn new(contents: &[&[u8]]) -> Mem {
        Mem {
            files: contents
                .iter()
                .map(|c| FileIdentity {
                    hash: Hash::of(c),
                    size: c.len() as u64,
                })
                .collect(),
            bodies: contents.iter().map(|c| Cursor::new(c.to_vec())).collect(),
        }
    }
}

impl FileBatch for Mem {
    fn files(&self) -> &[FileIdentity] {
        &self.files
    }
    fn media_type(&self, _: usize) -> &str {
        "application/octet-stream"
    }
    fn read(&mut self, index: usize, out: &mut [u8]) -> std::io::Result<usize> {
        std::io::Read::read(&mut self.bodies[index], out)
    }
}

/// The entries of a ustar body, each checked to be a regular file with a valid checksum and
/// zero padding, and the body checked to end in exactly two zero blocks: (name, content).
fn crbp_entries(body: &[u8]) -> Vec<(String, Vec<u8>)> {
    let octal = |f: &[u8]| -> u64 {
        let text = std::str::from_utf8(f)
            .unwrap()
            .trim_end_matches(['\0', ' ']);
        u64::from_str_radix(text, 8).unwrap()
    };
    assert_eq!(body.len() % 512, 0);
    let mut out = Vec::new();
    let mut at = 0;
    loop {
        let h = &body[at..at + 512];
        if h.iter().all(|&b| b == 0) {
            assert_eq!(
                &body[at..],
                &[0u8; 1024][..],
                "two zero blocks end the body"
            );
            return out;
        }
        let name_len = h[..100].iter().position(|&b| b == 0).unwrap();
        let name = String::from_utf8(h[..name_len].to_vec()).unwrap();
        assert!(h[100..156].iter().any(|&b| b != 0));
        assert_eq!(h[156], b'0', "a regular file");
        assert_eq!(&h[257..265], b"ustar\x0000");
        let sum: u64 = h
            .iter()
            .enumerate()
            .map(|(i, &b)| {
                if (148..156).contains(&i) {
                    32
                } else {
                    u64::from(b)
                }
            })
            .sum();
        assert_eq!(octal(&h[148..156]), sum, "checksum");
        let size = octal(&h[124..136]) as usize;
        at += 512;
        let content = body[at..at + size].to_vec();
        let padded = size.next_multiple_of(512);
        assert!(body[at + size..at + padded].iter().all(|&b| b == 0));
        at += padded;
        out.push((name, content));
    }
}

fn crbp_reply(items: &[String]) -> String {
    format!(r#"{{"files":[{}]}}"#, items.join(","))
}

fn crbp_held(f: &FileIdentity) -> String {
    format!(r#"{{"hash":"{}","size":{}}}"#, f.hash, f.size)
}

/// Many files go in one tar body: no hash in the query, the tar media type, one regular entry
/// per file named by its hash as 64 lower-case hex digits, in batch order, then two zero blocks.
#[test]
fn crbp_tar_body_has_one_regular_entry_per_file_named_by_its_hash() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let big = vec![7u8; 600];
    let contents: [&[u8]; 3] = [b"\x89PNG", &big, b""];
    let mut batch = Mem::new(&contents);
    let files = batch.files.clone();
    let items: Vec<String> = files.iter().map(crbp_held).collect();
    let (r, req) = served(&mut s, Reply::json(201, &crbp_reply(&items)), || {
        hub.wire.put_files(&cx, PUSH, &mut batch)
    });
    let answers: Vec<FileIdentity> = r.unwrap().into_iter().map(Result::unwrap).collect();
    assert_eq!(answers, files);
    assert_eq!(
        req.target,
        format!("/sync/v1/acme/designs/files/put?push={PUSH}")
    );
    assert_eq!(req.header("content-type"), Some("application/x-tar"));
    assert_eq!(req.body.len() as u64, tar_len(&files).unwrap());
    // 4 -> 512, 600 -> 1024, 0 -> 0, each with a header, then the end blocks
    assert_eq!(req.body.len(), 3 * 512 + 512 + 1024 + 1024);
    let entries = crbp_entries(&req.body);
    let want: Vec<(String, Vec<u8>)> = files
        .iter()
        .zip(contents)
        .map(|(f, c)| (f.hash.to_string(), c.to_vec()))
        .collect();
    assert_eq!(entries, want);
    for (name, _) in &entries {
        assert_eq!(name.len(), 64);
        assert!(
            name.bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }
    assert_eq!(s.finish(), 0);
}

/// The tar reply: every sent hash once, in body order, with its size. An item with a code is
/// that entry's refusal, by the code the one-file form keeps; a missing, duplicate, reordered or
/// mis-sized item, or an item with both or neither member, is uncertain. A duplicate hash in
/// the batch is refused before any connection.
#[test]
fn crbp_tar_reply_is_read_item_by_item() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    let contents: [&[u8]; 3] = [b"one", b"two", b"three"];
    let files = Mem::new(&contents).files;
    let held: Vec<String> = files.iter().map(crbp_held).collect();

    // a per-entry code: that item is the refusal, the others still count
    let refused = format!(r#"{{"hash":"{}","code":"E_HUB_FILE_HASH"}}"#, files[1].hash);
    let unknown = format!(
        r#"{{"hash":"{}","code":"E_HUB_SOMETHING_NEW"}}"#,
        files[2].hash
    );
    let mut batch = Mem::new(&contents);
    let (r, _) = served(
        &mut s,
        Reply::json(
            200,
            &crbp_reply(&[held[0].clone(), refused.clone(), unknown]),
        ),
        || hub.wire.put_files(&cx, PUSH, &mut batch),
    );
    let answers = r.unwrap();
    assert_eq!(answers[0].as_ref().unwrap(), &files[0]);
    let e = answers[1].as_ref().unwrap_err();
    assert_eq!(e.code, "E_HUB_FILE_HASH");
    assert!(e.message.contains(&files[1].hash.to_string()), "{e:?}");
    // One file has a code alone, so an unknown one keeps core's own text (D-VYRZC).
    let e = answers[2].as_ref().unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (
            E_UPSTREAM_REFUSED,
            UPSTREAM_REFUSED_MESSAGE,
            UPSTREAM_REFUSED_FIX
        )
    );

    let wrong_size = format!(r#"{{"hash":"{}","size":99}}"#, files[2].hash);
    let both = format!(
        r#"{{"hash":"{}","size":{},"code":"E_HUB_BUSY"}}"#,
        files[2].hash, files[2].size
    );
    let neither = format!(r#"{{"hash":"{}"}}"#, files[2].hash);
    let bad_code = format!(r#"{{"hash":"{}","code":"e_hub_busy"}}"#, files[2].hash);
    let other = FileIdentity {
        hash: h(9),
        size: 5,
    };
    for items in [
        // a missing hash
        vec![held[0].clone(), held[1].clone()],
        // a duplicate
        vec![held[0].clone(), held[1].clone(), held[1].clone()],
        vec![
            held[0].clone(),
            held[1].clone(),
            held[2].clone(),
            held[2].clone(),
        ],
        // out of body order
        vec![held[1].clone(), held[0].clone(), held[2].clone()],
        // another file
        vec![held[0].clone(), held[1].clone(), crbp_held(&other)],
        vec![held[0].clone(), held[1].clone(), wrong_size],
        vec![held[0].clone(), held[1].clone(), both],
        vec![held[0].clone(), held[1].clone(), neither],
        vec![held[0].clone(), held[1].clone(), bad_code],
    ] {
        let mut batch = Mem::new(&contents);
        let (r, _) = served(&mut s, Reply::json(200, &crbp_reply(&items)), || {
            hub.wire.put_files(&cx, PUSH, &mut batch)
        });
        assert_eq!(err(r).code, E_UPSTREAM_UNCERTAIN, "{items:?}");
    }

    // a whole-body refusal keeps the one-file form's mapping
    let mut batch = Mem::new(&contents);
    let (r, _) = served(
        &mut s,
        Reply::json(
            422,
            &error_body(
                "E_HUB_ARTIFACT_LIMIT",
                "too many files",
                "send fewer",
                "[]",
                "",
            ),
        ),
        || hub.wire.put_files(&cx, PUSH, &mut batch),
    );
    let e = err(r);
    assert_eq!(
        (e.code, e.message.as_str()),
        ("E_HUB_ARTIFACT_LIMIT", "too many files")
    );

    // a hash twice in the batch never connects
    let mut batch = Mem::new(&[b"same", b"same"]);
    let r = unsent(&[&s], || hub.wire.put_files(&cx, PUSH, &mut batch));
    assert_eq!(err(r).code, E_BAD_INPUT);
    assert_eq!(s.finish(), 0);
}

// ---------------------------------------------------------------------------------------------
// upfast: zstd put bodies (rdyhub D-2TDK5)
// ---------------------------------------------------------------------------------------------

/// The zstd frame magic.
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];

impl Hub {
    /// [`Hub::cx`] for a hub whose state reply holds `zstd: true`.
    fn cx_zstd(&self) -> UploadContext {
        let mut cx = self.cx();
        cx.zstd = true;
        cx
    }
}

/// `state_reply("[]", "null")` with `member` added at its end.
fn state_with(member: &str) -> String {
    let base = state_reply("[]", "null");
    format!("{},{member}}}", &base[..base.len() - 1])
}

/// `body` checked to be exactly one zstd frame that states its content size and has a checksum,
/// decompressed.
#[track_caller]
fn one_frame(body: &[u8]) -> Vec<u8> {
    assert_eq!(&body[..4], &ZSTD_MAGIC, "a zstd frame");
    assert_eq!(
        zstd::zstd_safe::find_frame_compressed_size(body),
        Ok(body.len()),
        "exactly one frame"
    );
    let plain = zstd::stream::decode_all(body).unwrap();
    assert_eq!(
        zstd::zstd_safe::get_frame_content_size(body).unwrap(),
        Some(plain.len() as u64),
        "the frame states its content size"
    );
    plain
}

/// The one level-3 frame of `plain` that the wire sends: content size and checksum included.
fn level3(plain: &[u8]) -> Vec<u8> {
    let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
    enc.include_checksum(true).unwrap();
    enc.set_pledged_src_size(Some(plain.len() as u64)).unwrap();
    std::io::Write::write_all(&mut enc, plain).unwrap();
    enc.finish().unwrap()
}

/// Bytes that compress well: a short line repeated.
fn compressible(n: usize) -> Vec<u8> {
    b"rdy publishes a tagged history and its site. "
        .iter()
        .copied()
        .cycle()
        .take(n)
        .collect()
}

/// zw1: the hub refuses a zstd frame whose window is over 8 MiB (window log 23), so a put body
/// of more than 8 MiB must still decode with the window capped at 23 bits.
#[test]
fn zw1_a_large_put_body_keeps_the_zstd_window_at_8_mib_or_less() {
    use std::io::{Read, Seek, SeekFrom};
    let len: usize = 15 * 1024 * 1024;
    assert!(len > 8 * 1024 * 1024);
    assert!(len as u64 <= rdy_engine::hub_http::MAX_UPLOAD_BODY_BYTES);
    // Non-repeating bytes from a 16-symbol alphabet: no long matches, but a frame still smaller
    // than the body, so the wire sends the frame.
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let plain: Vec<u8> = (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8 & 0x0f
        })
        .collect();
    let (mut file, n, encoding) =
        rdy_engine::hub_http::zstd_frame(&mut Cursor::new(&plain), len as u64).unwrap();
    assert_eq!(encoding, rdy_engine::hub_http::BodyEncoding::Zstd);
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut dec = zstd::stream::read::Decoder::new(&mut file).unwrap();
    dec.window_log_max(23).unwrap();
    let mut out = Vec::with_capacity(len);
    dec.read_to_end(&mut out)
        .expect("the frame decodes with the window capped at 8 MiB");
    assert_eq!(out.len(), len);
    assert!(n < len as u64);
}

/// The state reply's `zstd` member: true says the hub takes zstd bodies; false or absent says
/// it does not; any other value is outside the contract.
#[test]
fn upfast_the_state_reply_says_whether_the_hub_takes_zstd() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx();
    for (reply, want) in [
        (state_reply("[]", "null"), false),
        (state_with(r#""zstd":true"#), true),
        (state_with(r#""zstd":false"#), false),
    ] {
        let (r, _) = served(&mut s, Reply::json(200, &reply), || {
            hub.wire.state(&cx, &state_request())
        });
        assert_eq!(r.unwrap().zstd, want, "{reply}");
    }
    for bad in [r#""zstd":null"#, r#""zstd":"yes""#, r#""zstd":1"#] {
        let (r, _) = served(&mut s, Reply::json(200, &state_with(bad)), || {
            hub.wire.state(&cx, &state_request())
        });
        protocol(r);
    }
    assert_eq!(s.finish(), 0);
}

/// With zstd taken, each objects/put and files/put body goes as one level-3 zstd frame with
/// `Content-Encoding: zstd`, its media type unchanged and its length the frame's; the replies
/// still count the bytes before compression. Without it, and in every other step, the bodies go
/// as they are, with no `Content-Encoding`.
#[test]
fn upfast_put_bodies_go_as_one_zstd_frame_only_when_the_hub_takes_zstd() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let (plain_cx, zstd_cx) = (hub.cx(), hub.cx_zstd());
    let batch = compressible(10_000);

    // objects/put
    let objects = |cx: &UploadContext, s: &mut Server| {
        let mut b = Cursor::new(batch.clone());
        let (r, req) = served(
            s,
            Reply::json(201, r#"{"records":3,"bytes":10000}"#),
            || hub.wire.put_objects(cx, PUSH, &mut b, 10_000),
        );
        assert_eq!(
            r.unwrap(),
            ObjectPut {
                records: 3,
                bytes: 10_000
            }
        );
        assert_eq!(req.header("content-type"), Some("application/octet-stream"));
        req
    };
    let req = objects(&zstd_cx, &mut s);
    assert_eq!(req.header("content-encoding"), Some("zstd"));
    assert_eq!(
        req.header("content-length"),
        Some(req.body.len().to_string().as_str())
    );
    assert!(req.body.len() < batch.len() / 10, "{}", req.body.len());
    assert_eq!(one_frame(&req.body), batch);
    assert_eq!(req.body, level3(&batch), "one frame at level 3");
    let req = objects(&plain_cx, &mut s);
    assert_eq!(req.header("content-encoding"), None);
    assert_eq!(req.header("content-length"), Some("10000"));
    assert_eq!(req.body, batch);

    // files/put, the one-file form: the reply names the file by its size before compression
    let page = compressible(5_000);
    let file = FileIdentity {
        hash: Hash::of(&page),
        size: page.len() as u64,
    };
    let held = format!(r#"{{"hash":"{}","size":5000}}"#, file.hash);
    let one = |cx: &UploadContext, s: &mut Server| {
        let mut b = Cursor::new(page.clone());
        let (r, req) = served(s, Reply::json(201, &held), || {
            hub.wire.put_file(cx, PUSH, &file, "text/html", &mut b)
        });
        assert_eq!(r.unwrap(), file);
        assert_eq!(req.header("content-type"), Some("text/html"));
        req
    };
    let req = one(&zstd_cx, &mut s);
    assert_eq!(req.header("content-encoding"), Some("zstd"));
    assert_eq!(one_frame(&req.body), page);
    let req = one(&plain_cx, &mut s);
    assert_eq!(req.header("content-encoding"), None);
    assert_eq!(req.body, page);

    // files/put, the tar form: the whole tar body is one frame
    let big = compressible(3_000);
    let contents: [&[u8]; 2] = [b"\x89PNG", &big];
    let files = Mem::new(&contents).files;
    let items: Vec<String> = files.iter().map(crbp_held).collect();
    let tar = |cx: &UploadContext, s: &mut Server| {
        let mut m = Mem::new(&contents);
        let (r, req) = served(s, Reply::json(201, &crbp_reply(&items)), || {
            hub.wire.put_files(cx, PUSH, &mut m)
        });
        let answers: Vec<FileIdentity> = r.unwrap().into_iter().map(Result::unwrap).collect();
        assert_eq!(answers, files);
        assert_eq!(req.header("content-type"), Some("application/x-tar"));
        req
    };
    let req = tar(&zstd_cx, &mut s);
    assert_eq!(req.header("content-encoding"), Some("zstd"));
    let body = one_frame(&req.body);
    assert_eq!(body.len() as u64, tar_len(&files).unwrap());
    let want: Vec<(String, Vec<u8>)> = files
        .iter()
        .zip(contents)
        .map(|(f, c)| (f.hash.to_string(), c.to_vec()))
        .collect();
    assert_eq!(crbp_entries(&body), want);
    let req = tar(&plain_cx, &mut s);
    assert_eq!(req.header("content-encoding"), None);
    assert_eq!(crbp_entries(&req.body), want);

    // every other step stays uncompressed under a zstd context
    let (r, req) = served(
        &mut s,
        Reply::json(200, &state_with(r#""zstd":true"#)),
        || hub.wire.state(&zstd_cx, &state_request()),
    );
    r.unwrap();
    assert_eq!(req.header("content-encoding"), None);
    let keys = vec![key(rdy_store::kinds::BLOCK, 1)];
    let (r, req) = served(&mut s, Reply::json(200, r#"{"missing":[]}"#), || {
        hub.wire.known(&zstd_cx, PUSH, &keys)
    });
    r.unwrap();
    assert_eq!(req.header("content-encoding"), None);
    let (r, req) = served(&mut s, Reply::json(200, r#"{"missing":[]}"#), || {
        hub.wire.known_files(&zstd_cx, PUSH, &files)
    });
    r.unwrap();
    assert_eq!(req.header("content-encoding"), None);
    let m = manifest();
    let rec = record(None, &m);
    let (r, req) = served(&mut s, Reply::json(201, CANDIDATE), || {
        hub.wire.publish(&zstd_cx, PUSH, SITE, &rec, &m, None)
    });
    r.unwrap();
    assert_eq!(req.header("content-encoding"), None);
    assert!(req.body_text().starts_with('{'));
    assert_eq!(s.finish(), 0);
}

/// A reader of `n` zero bytes that counts the bytes it yields.
struct Zeros {
    left: u64,
    read: std::sync::Arc<std::sync::atomic::AtomicU64>,
}

impl std::io::Read for Zeros {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        let n = (out.len() as u64).min(self.left) as usize;
        out[..n].fill(0);
        self.left -= n as u64;
        self.read
            .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }
}

/// The upload bound counts the bytes before compression: a body over it is refused before a
/// byte is read or a connection made, though its frame would be small. A body that ends early
/// or runs long sends nothing either.
#[test]
fn upfast_the_upload_bound_counts_the_bytes_before_compression() {
    let s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx_zstd();
    let over = rdy_engine::hub_http::MAX_UPLOAD_BODY_BYTES + 1;
    let read = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut zeros = Zeros {
        left: over,
        read: read.clone(),
    };
    let e = err(unsent(&[&s], || {
        hub.wire.put_objects(&cx, PUSH, &mut zeros, over)
    }));
    assert_eq!(e.code, E_LIMIT, "{e:?}");
    assert_eq!(read.load(std::sync::atomic::Ordering::Relaxed), 0);
    let file = FileIdentity {
        hash: h(1),
        size: over,
    };
    let mut zeros = Zeros {
        left: over,
        read: read.clone(),
    };
    let e = err(unsent(&[&s], || {
        hub.wire
            .put_file(&cx, PUSH, &file, "text/plain", &mut zeros)
    }));
    assert_eq!(e.code, E_LIMIT, "{e:?}");
    assert_eq!(read.load(std::sync::atomic::Ordering::Relaxed), 0);
    // short and long bodies: nothing is sent
    for (have, said) in [(2u64, 3u64), (4, 3)] {
        let mut zeros = Zeros {
            left: have,
            read: read.clone(),
        };
        let e = err(unsent(&[&s], || {
            hub.wire.put_objects(&cx, PUSH, &mut zeros, said)
        }));
        assert_eq!(e.code, rdy_engine::E_IO, "{have} for {said}: {e:?}");
    }
    assert_eq!(s.finish(), 0);
}

/// An artifact whose bytes change after the check: the path's second open yields `later`.
struct Changing {
    manifest: Manifest,
    first: std::collections::BTreeMap<String, Vec<u8>>,
    later: std::collections::BTreeMap<String, Vec<u8>>,
    opened: std::sync::Mutex<std::collections::BTreeMap<String, usize>>,
}

impl Changing {
    fn new(files: &[(&str, &[u8])]) -> Changing {
        Changing {
            manifest: Manifest {
                files: files
                    .iter()
                    .map(|(path, bytes)| ManifestEntry {
                        path: (*path).into(),
                        hash: Hash::of(bytes),
                        media_type: "text/plain".into(),
                        size: bytes.len() as u64,
                        notice_offset: None,
                    })
                    .collect(),
            },
            first: files
                .iter()
                .map(|(p, b)| ((*p).to_string(), b.to_vec()))
                .collect(),
            later: Default::default(),
            opened: Default::default(),
        }
    }
}

impl rdy_engine::hub_publish_files::ArtifactSource for Changing {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn paths(&self) -> Vec<&str> {
        self.first.keys().map(String::as_str).collect()
    }
    fn open(&self, path: &str) -> Result<Box<dyn std::io::Read + '_>, RdyError> {
        let mut opened = self.opened.lock().unwrap();
        let n = opened.entry(path.to_string()).or_default();
        *n += 1;
        let bytes = match (*n, self.later.get(path)) {
            (2.., Some(b)) => b.clone(),
            _ => self.first[path].clone(),
        };
        Ok(Box::new(Cursor::new(bytes)))
    }
}

/// With zstd taken, a file whose bytes changed after the check is still held back: the
/// changed bytes are read before the request, so no files/put request is made, and the upload
/// is the artifact mismatch. This holds for the one-file form and the tar form, at the same
/// length and with more bytes.
#[test]
fn upfast_changed_bytes_are_held_back_under_zstd() {
    use rdy_engine::hub_publish_files::{ArtifactLimits, upload_files};
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let limits = ArtifactLimits {
        bytes: 1 << 20,
        files: 100,
    };
    let two: [(&str, &[u8]); 2] = [("a.txt", b"aaaa"), ("b.txt", b"bbbb")];
    for (files, path, later) in [
        (&two[..1], "a.txt", b"aaab".to_vec()),
        (&two[..1], "a.txt", b"aaaaa".to_vec()),
        (&two[..], "b.txt", b"bbbc".to_vec()),
        (&two[..], "a.txt", b"aaaaa".to_vec()),
    ] {
        let mut src = Changing::new(files);
        src.later.insert(path.into(), later.clone());
        let mut hashes: Vec<Hash> = files.iter().map(|(_, b)| Hash::of(b)).collect();
        hashes.sort();
        let missing: Vec<String> = hashes.iter().map(|h| format!("\"{h}\"")).collect();
        let known = format!(r#"{{"missing":[{}]}}"#, missing.join(","));
        let before = s.requests().len();
        s.reply(Reply::json(200, &known));
        s.accept_n(1);
        let accepted = s.accepted();
        let mut context = || Ok(hub.cx_zstd());
        let e = err(upload_files(&src, PUSH, limits, &hub.wire, &mut context));
        assert_eq!(
            (e.code, e.message.as_str()),
            (
                E_BAD_INPUT,
                "publication artifact does not match its manifest"
            ),
            "{path} {later:?}"
        );
        let log = s.requests();
        assert_eq!(log.len(), before + 1, "only files/known was sent");
        assert!(log[before].target.ends_with("/files/known"));
        assert_eq!(s.accepted(), accepted + 1, "no files/put connection");
    }
    assert_eq!(s.finish(), 0);
}

/// `n` bytes that zstd cannot shrink: a xorshift stream.
fn incompressible(n: usize) -> Vec<u8> {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect()
}

/// D-YXX9Y: with zstd taken, a body whose frame is not smaller than the body goes as it is,
/// with no `Content-Encoding`; a body that shrinks goes as its frame. This holds for objects
/// and one file, and for the empty body. A tar body follows the same test on its whole bytes:
/// its zero headers and end blocks shrink even around incompressible files.
#[test]
fn upfast_a_body_zstd_does_not_shrink_goes_as_identity() {
    let mut s = Server::start();
    let hub = Hub::new(&s, &[], &[]);
    let cx = hub.cx_zstd();
    for (plain, shrinks) in [
        (incompressible(20_000), false),
        (Vec::new(), false),
        (compressible(20_000), true),
    ] {
        let n = plain.len() as u64;
        // objects/put
        let mut b = Cursor::new(plain.clone());
        let reply = format!(r#"{{"records":1,"bytes":{n}}}"#);
        let (r, req) = served(&mut s, Reply::json(201, &reply), || {
            hub.wire.put_objects(&cx, PUSH, &mut b, n)
        });
        r.unwrap();
        // files/put, one file
        let file = FileIdentity {
            hash: Hash::of(&plain),
            size: n,
        };
        let held = format!(r#"{{"hash":"{}","size":{n}}}"#, file.hash);
        let mut b = Cursor::new(plain.clone());
        let (r, one) = served(&mut s, Reply::json(201, &held), || {
            hub.wire.put_file(&cx, PUSH, &file, "image/png", &mut b)
        });
        r.unwrap();
        for req in [req, one] {
            if shrinks {
                assert_eq!(req.header("content-encoding"), Some("zstd"));
                assert!(req.body.len() < plain.len());
                assert_eq!(one_frame(&req.body), plain);
            } else {
                assert_eq!(req.header("content-encoding"), None, "{n} bytes");
                assert_eq!(req.header("content-length"), Some(n.to_string().as_str()));
                assert_eq!(req.body, plain);
            }
        }
    }
    // a tar body of incompressible files: the whole body is weighed, headers included
    let a = incompressible(3000);
    let b = incompressible(5000);
    let contents: [&[u8]; 2] = [&a[..1500], &b];
    let files = Mem::new(&contents).files;
    let items: Vec<String> = files.iter().map(crbp_held).collect();
    let mut m = Mem::new(&contents);
    let (r, req) = served(&mut s, Reply::json(201, &crbp_reply(&items)), || {
        hub.wire.put_files(&cx, PUSH, &mut m)
    });
    r.unwrap();
    let tar_bytes = tar_len(&files).unwrap() as usize;
    let mut plain_tar = Mem::new(&contents);
    let mut whole = Vec::new();
    for (i, c) in contents.iter().enumerate() {
        whole.extend_from_slice(&tar_header(&plain_tar.files()[i]));
        whole.extend_from_slice(c);
        whole.resize(whole.len().next_multiple_of(512), 0);
        let mut sink = vec![0u8; c.len()];
        plain_tar.read(i, &mut sink).unwrap();
    }
    whole.resize(tar_bytes, 0);
    assert!(level3(&whole).len() < tar_bytes, "the headers shrink");
    assert_eq!(req.header("content-encoding"), Some("zstd"));
    assert_eq!(one_frame(&req.body), whole);
    assert_eq!(crbp_entries(&whole).len(), 2);
    assert_eq!(s.finish(), 0);
}
