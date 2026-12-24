//! A loopback TLS hub that speaks the sync protocol (rdyhub wire fixture v2's shapes, and v5's
//! dump step), shared by the `cli_sync` and `mcp_sync` tests and by the sync perf rows
//! ([`crate::sync_perf`]). It serves discovery, state (with views), known (push and pull forms),
//! objects put and get, write, outcome, and dump, and it records every request, so a test
//! compares what each surface sent.
//!
//! A hub records in one of two modes ([`Capture`]). The default keeps every request with its body,
//! as the tests read them. The perf mode keeps counters and at most [`PERF_ENTRIES`] entries of
//! method, path, status and byte counts, and drops each body once its request is handled; it also
//! says the hub takes zstd put bodies and decodes them under the batch limits.
//!
//! The one-landing pull probe ([`pull_probe_run`]) runs on a perf-mode hub too: the
//! `pull_probe` example, the perf tier's pull rows and their test share it. It turns the phase
//! timer ([`rdy_store::phase`]) on for each pull it times, and names where the time went
//! ([`ProbePhase`]).
//!
//! A perf-mode hub that gives cursors ([`Hub::keep_cursors`]) speaks the pull cursor as a real
//! hub does (D-5Y276 (b), D-FAPGJ; rdyhub-design D-F1GAV): the client holds the cursor, and the
//! hub keeps none. Each known page of a history gives the cursor of the snapshot its pages come
//! from, as base64url with no padding. A pull whose pages carry the client's `cursor` is
//! prepared once with it ([`stream_export::PreparedPull::with_cursor`]), and its known pages and
//! the gets that carry the same cursor read the one selection; a cursor the store cannot trust
//! gives the full walk. Every hub refuses a `cursor` that is not base64url with no padding of at
//! most 1,024 characters with `E_HUB_BAD_INPUT`.
//!
//! The hub keeps no store of its own for a push: it takes each put batch with core's checks,
//! holds its keys, and moves canon (or a view) to the batch's root when a write comes. A pull is
//! served from a project the test hands it with [`Hub::serve`]: known and get read that
//! project's history, as a real hub reads its store. Nothing sleeps: each connection runs on its
//! own thread, and [`Hub::finish`] stops the listener and joins every thread.
#![allow(dead_code)]

#[allow(clippy::duplicate_mod)]
#[path = "../../rdy-engine/tests/support/hub_tls.rs"]
mod hub_tls;

use crate::platform::set_mode;
use hub_tls::{Ca, LOOPBACK};
use rdy_engine::hub_config::{Credential, CredentialFile, ReadyCredential, encode_credentials};
use rdy_engine::hub_types::{Origin, Secret};
use rdy_engine::{ReadState, now_ms, stream_check, stream_export};
use rdy_model::Hash;
use rdy_store::object_refs::ObjectKey;
use rdy_store::phase;
use rdy_store::sync_stream::StreamPurpose;
use rustls::{ServerConfig, ServerConnection, StreamOwned};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const ACCESS: &str = "rdyh_a_0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcd2F6gYf";
pub const REFRESH: &str = "rdyh_r_efghijklmnopqrstuvwxyz0123456789ABCDEFGH3qAvLC";
pub const ACCOUNT: &str = "acc_00000000000000000000000001";
pub const HANDLE: &str = "test-person";
/// The remote's path on the hub, and the sync base discovery names under it.
pub const REMOTE_PATH: &str = "/acme/docs";
pub const SYNC_BASE: &str = "/sync/acme/docs";
const REQUEST_ID: &str = "req_00000000000000000000000009";
const LANDING: u8 = 4;
const VIEW_OP: u8 = 13;

/// What the hub does differently from a plain success.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fault {
    None,
    /// The write request is refused with this status and hub error body.
    RefuseWrite(u16, String),
    /// The write request's connection closes with no reply: a lost response.
    LoseWrite,
    /// The gate rules hold the write as the landing request of this number, version 1: hub
    /// canon stays (rdyhub-design i-B40VF).
    HoldWrite(u64),
    /// The outcome lookup is refused with this status and hub error body.
    RefuseOutcome(u16, String),
}

/// What a hub keeps of the requests it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capture {
    /// Every request with its body, as [`Hub::requests`] returns them. The default.
    Bodies,
    /// Counters and at most [`PERF_ENTRIES`] entries ([`Hub::perf`]); no body is kept after its
    /// request is handled. The state reply says the hub takes zstd put bodies.
    Perf,
}

/// The most entries a perf-mode hub keeps.
pub const PERF_ENTRIES: usize = 4096;

/// The decoded size one put body may reach: the state reply's `batch_bytes`.
const BATCH_BYTES: u64 = 104_857_600;

/// The compressed size one put body may reach (the sender's upload bound).
const WIRE_BYTES: u64 = 2_147_483_648;

/// The keys one known page of a perf-mode hub holds.
const KNOWN_PAGE: usize = 100_000;

/// The error of a perf-mode hub that was sent more than [`PERF_ENTRIES`] requests.
pub const PERF_OVERFLOW: &str = "sync perf request log exceeds 4096 entries";

/// One request of a perf-mode hub: its method, path, the status it was answered with, the bytes
/// of its body on the wire, the bytes of its reply's body and the time of its handler.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PerfEntry {
    pub method: String,
    pub path: String,
    pub status: u16,
    pub request_bytes: u64,
    pub reply_bytes: u64,
    /// From the request read whole to its reply built: no wait on the socket.
    pub elapsed: Duration,
}

impl PerfEntry {
    /// The request's route as [`Hub::routes`] names it, e.g. `objects/get`.
    pub fn route(&self) -> &str {
        route_name(&self.path)
    }
}

/// The name of the route of `path`: `discovery` for the remote's GET (and any other path outside
/// the sync base), else the route under the base with no leading slash.
fn route_name(path: &str) -> &str {
    match path.strip_prefix(SYNC_BASE).unwrap_or("") {
        "" => "discovery",
        route => route.trim_start_matches('/'),
    }
}

/// What a perf-mode hub counted. `raw_object_bytes` and `wire_object_bytes` add up the objects
/// that moved: each put body decoded and as sent, and each get reply (identity, so equal).
/// `server_elapsed` sums the handler durations of every request: not a share of the client's wall
/// time.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PerfStats {
    pub entries: Vec<PerfEntry>,
    pub requests: u64,
    pub put_requests: u64,
    pub get_requests: u64,
    pub write_requests: u64,
    /// The known requests that named a base.
    pub known_with_base: u64,
    /// The keys the get requests asked for, in all.
    pub get_keys: u64,
    pub raw_object_bytes: u64,
    pub wire_object_bytes: u64,
    pub server_elapsed: Duration,
    /// The phases of the known and get requests, summed, while `rdy_store::phase` records.
    pub phases: Vec<ProbePhase>,
    /// The records the history walks of the known requests read, in all
    /// ([`rdy_store::closure::count_walk_reads_for_tests`]).
    pub known_walk_reads: u64,
    /// The records the history walks of the get requests read, in all.
    pub get_walk_reads: u64,
    /// The walks that took a pull cursor
    /// ([`rdy_store::closure::count_cursor_walks_for_tests`]).
    pub cursor_walks: u64,
}

/// The perf log: the stats, and whether a request came past the bound.
#[derive(Debug, Default)]
pub struct PerfLog {
    stats: PerfStats,
    overflowed: bool,
}

impl PerfLog {
    /// Counts one request and keeps its entry. The request after [`PERF_ENTRIES`] entries is
    /// refused: the log is then over its bound for good, and [`PerfLog::stats`] says so.
    pub fn record(&mut self, entry: PerfEntry) -> Result<(), String> {
        self.stats.requests += 1;
        self.stats.server_elapsed += entry.elapsed;
        if self.stats.entries.len() >= PERF_ENTRIES {
            self.overflowed = true;
            return Err(PERF_OVERFLOW.to_string());
        }
        self.stats.entries.push(entry);
        Ok(())
    }

    /// The stats, or the overflow error: a log that dropped a request never reports success.
    pub fn stats(&self) -> Result<PerfStats, String> {
        if self.overflowed {
            return Err(PERF_OVERFLOW.to_string());
        }
        Ok(self.stats.clone())
    }
}

/// One request the hub read.
#[derive(Clone, Debug)]
pub struct Req {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The route under the sync base, e.g. `/write`.
    pub fn route(&self) -> &str {
        self.path.strip_prefix(SYNC_BASE).unwrap_or("")
    }
}

/// The hub repo's state.
#[derive(Default)]
pub struct Repo {
    /// Hub canon's tip (a landing hash, hex), or none.
    pub canon: Option<String>,
    pub repo_id: Option<String>,
    /// Each view: root and head view-op hashes (hex).
    pub views: BTreeMap<String, (String, String)>,
    /// The keys of every taken push.
    pub held: BTreeSet<ObjectKey>,
    /// Each push id's quarantined keys, and its batch root.
    pub quarantine: BTreeMap<String, BTreeSet<ObjectKey>>,
    pub roots: BTreeMap<String, Hash>,
    /// Each push id's put bytes so far: a put reply names them, and they never fall.
    pub put_bytes: BTreeMap<String, u64>,
    /// Each taken push: its write kind and tip.
    pub outcomes: BTreeMap<String, (String, String)>,
    /// The project whose history known and get serve.
    pub store: Option<Arc<ReadState>>,
    /// The settings step's reply body; None serves fixture v2's "none" case.
    pub settings: Option<Value>,
    /// The state step's `min_rdy`.
    pub min_rdy: Option<String>,
    /// Hub canon's tip after the settings step: a hub move during a clone.
    pub move_on_settings: Option<String>,
    /// A get batch that leaves out every record of this kind, as if the client held them.
    pub get_omits: Option<u8>,
    /// The dump files the dump step serves, by id; any other id gets wire fixture v5's refusal.
    pub dumps: BTreeMap<String, Vec<u8>>,
    /// A perf-mode hub's last history closure, by purpose and root: every get of one pull walks
    /// the same history, so it is walked once. A new served project clears it.
    closure: Option<(String, Hash, Arc<Vec<ObjectKey>>)>,
    /// When set, the state reply lists stream format 5 and known and get of purpose
    /// `canon_state` serve the canon tip's state (D-GGTYA), prepared once for its root.
    pub canon_state: bool,
    prepared: Option<Arc<rdy_engine::canon_state_export::PreparedCanonState>>,
    /// Whether a perf-mode hub gives and takes the pull cursor ([`Hub::keep_cursors`]).
    keep_cursors: bool,
    /// A cursor-giving hub's prepared pull, by purpose, root, base and the client's cursor: its
    /// known pages and gets read the one selection. A new served project clears it.
    pull: Option<PreparedHubPull>,
}

/// A pull a cursor-giving hub prepared: its purpose, root, base, the client's cursor, and the
/// selection.
type PreparedHubPull = (
    String,
    Hash,
    Option<Hash>,
    Option<String>,
    Arc<stream_export::PreparedPull>,
);

pub struct Shared {
    config: Arc<ServerConfig>,
    pub origin: String,
    capture: Capture,
    log: Mutex<Vec<Req>>,
    perf: Mutex<PerfLog>,
    /// The keys the get requests of a perf-mode hub asked for, kept once
    /// [`Hub::keep_asked_keys`] says so.
    asked: Mutex<Option<Vec<ObjectKey>>>,
    fault: Mutex<Fault>,
    pub repo: Mutex<Repo>,
    /// The next history get waits here, once: it says it arrived, then waits for the release
    /// (or for the hold to be dropped). Taken by that get, before the repo lock.
    history_hold: Mutex<Option<(mpsc::Sender<()>, mpsc::Receiver<()>)>>,
}

/// A hold on the hub's next history get ([`Hub::hold_history_get`]).
pub struct HistoryHold {
    arrived: mpsc::Receiver<()>,
    release: mpsc::Sender<()>,
}

impl HistoryHold {
    /// Waits until the held get arrived; panics after a minute (a get that never came).
    pub fn wait_arrived(&self) {
        self.arrived
            .recv_timeout(Duration::from_secs(60))
            .expect("the held history get arrived");
    }

    /// Lets the held get be answered.
    pub fn release(self) {
        let _ = self.release.send(());
    }
}

pub struct Hub {
    pub shared: Arc<Shared>,
    pub ca_pem: String,
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    acceptor: Option<JoinHandle<()>>,
    workers: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl Hub {
    pub fn start() -> Hub {
        Hub::start_with(Capture::Bodies)
    }

    /// A hub that records as `capture` says.
    pub fn start_with(capture: Capture) -> Hub {
        let ca = Ca::new();
        let (chain, key) = ca.leaf(&[LOOPBACK]);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .expect("server certificate");
        let listener = TcpListener::bind((LOOPBACK, 0)).expect("bind loopback");
        let addr = listener.local_addr().expect("address");
        let shared = Arc::new(Shared {
            config: Arc::new(config),
            origin: format!("https://{LOOPBACK}:{}", addr.port()),
            capture,
            log: Mutex::new(Vec::new()),
            perf: Mutex::new(PerfLog::default()),
            asked: Mutex::new(None),
            fault: Mutex::new(Fault::None),
            repo: Mutex::new(Repo::default()),
            history_hold: Mutex::new(None),
        });
        let stop = Arc::new(AtomicBool::new(false));
        let workers: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let acceptor = {
            let (shared, stop, workers) =
                (Arc::clone(&shared), Arc::clone(&stop), Arc::clone(&workers));
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(stream) = stream else { continue };
                    let shared = Arc::clone(&shared);
                    let worker = std::thread::spawn(move || serve(stream, &shared));
                    workers.lock().unwrap().push(worker);
                }
            })
        };
        Hub {
            shared,
            ca_pem: ca.pem().to_string(),
            addr,
            stop,
            acceptor: Some(acceptor),
            workers,
        }
    }

    pub fn origin(&self) -> &str {
        &self.shared.origin
    }

    pub fn fault(&self, f: Fault) {
        *self.shared.fault.lock().unwrap() = f;
    }

    /// The hub repo holds canon at `tip` (a landing hash) and has this repo id.
    pub fn set_canon(&self, tip: Option<Hash>, repo_id: Option<String>) {
        let mut r = self.shared.repo.lock().unwrap();
        r.canon = tip.map(|h| h.to_string());
        r.repo_id = repo_id;
    }

    /// Serves known and get from `read`'s history.
    pub fn serve(&self, read: Arc<ReadState>) {
        let mut repo = self.shared.repo.lock().unwrap();
        repo.store = Some(read);
        repo.closure = None;
        repo.prepared = None;
        repo.pull = None;
    }

    /// A perf-mode hub gives, from now on, the pull cursor on each known page and prepares each
    /// pull once with the cursor its client sends (the module docs). A hub that does not walks
    /// each known step and get as before, and gives none.
    pub fn keep_cursors(&self) {
        self.shared.repo.lock().unwrap().keep_cursors = true;
    }

    /// Holds the next history get (any purpose but `canon_state`) before it is answered.
    pub fn hold_history_get(&self) -> HistoryHold {
        let (arrived_tx, arrived) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        *self.shared.history_hold.lock().unwrap() = Some((arrived_tx, release_rx));
        HistoryHold { arrived, release }
    }

    /// The hub sends a canon tip's state (stream format 5): a clone from it is ready before
    /// its history arrives.
    pub fn send_canon_state(&self) {
        self.shared.repo.lock().unwrap().canon_state = true;
    }

    /// The settings step replies with `body`.
    pub fn settings(&self, body: Value) {
        self.shared.repo.lock().unwrap().settings = Some(body);
    }

    /// The state step names `min_rdy`.
    pub fn min_rdy(&self, v: &str) {
        self.shared.repo.lock().unwrap().min_rdy = Some(v.to_string());
    }

    /// Hub canon moves to `tip` once the settings step is served.
    pub fn move_on_settings(&self, tip: Hash) {
        self.shared.repo.lock().unwrap().move_on_settings = Some(tip.to_string());
    }

    /// The dump step serves `bytes` for the dump id `id` (D-7CDEQ).
    pub fn dump(&self, id: &str, bytes: Vec<u8>) {
        self.shared
            .repo
            .lock()
            .unwrap()
            .dumps
            .insert(id.to_string(), bytes);
    }

    /// Each get batch leaves out the records of `kind`.
    pub fn get_omits(&self, kind: u8) {
        self.shared.repo.lock().unwrap().get_omits = Some(kind);
    }

    /// The routes of every request so far, in order (`discovery` for the remote's GET).
    pub fn routes(&self) -> Vec<String> {
        self.requests()
            .iter()
            .map(|r| route_name(&r.path).to_string())
            .collect()
    }

    /// Hub canon's tip now.
    pub fn canon(&self) -> Option<String> {
        self.shared.repo.lock().unwrap().canon.clone()
    }

    /// Every request read so far, in order. A perf-mode hub keeps none ([`Hub::perf`]).
    pub fn requests(&self) -> Vec<Req> {
        self.shared.log.lock().unwrap().clone()
    }

    /// What a perf-mode hub counted. It is an error for a hub of the default mode, and for one
    /// that was sent more than [`PERF_ENTRIES`] requests.
    pub fn perf(&self) -> Result<PerfStats, String> {
        self.perf_log()?.stats()
    }

    fn perf_log(&self) -> Result<MutexGuard<'_, PerfLog>, String> {
        if self.shared.capture != Capture::Perf {
            return Err("this hub keeps request bodies, not perf counters".to_string());
        }
        Ok(self.shared.perf.lock().unwrap())
    }

    /// A perf-mode hub keeps, from now on, the keys its get requests ask for; [`Hub::take_perf`]
    /// returns them. Without this call it counts them only.
    pub fn keep_asked_keys(&self) {
        self.shared.asked.lock().unwrap().get_or_insert_default();
    }

    /// What a perf-mode hub counted since it started or since the last take, and the keys it
    /// kept since then; both start again. The errors of [`Hub::perf`].
    pub fn take_perf(&self) -> Result<(PerfStats, Vec<ObjectKey>), String> {
        let stats = {
            let mut log = self.perf_log()?;
            let stats = log.stats()?;
            *log = PerfLog::default();
            stats
        };
        let mut asked = self.shared.asked.lock().unwrap();
        let keys = asked.as_mut().map(std::mem::take).unwrap_or_default();
        Ok((stats, keys))
    }

    /// The requests of one route, e.g. `/write`.
    pub fn of(&self, route: &str) -> Vec<Req> {
        self.requests()
            .into_iter()
            .filter(|r| r.route() == route)
            .collect()
    }

    pub fn finish(mut self) {
        self.stop_threads();
    }

    fn stop_threads(&mut self) {
        let Some(acceptor) = self.acceptor.take() else {
            return;
        };
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        acceptor.join().expect("acceptor");
        let workers = std::mem::take(&mut *self.workers.lock().unwrap());
        for w in workers {
            w.join().expect("worker");
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop_threads();
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn read_request(tls: &mut StreamOwned<ServerConnection, TcpStream>) -> Option<Req> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 16384];
    let end = loop {
        if let Some(i) = find(&buf, b"\r\n\r\n") {
            break i;
        }
        match crate::http::read_retry(tls, &mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8(buf[..end].to_vec()).ok()?;
    let mut lines = head.split("\r\n");
    let mut start = lines.next()?.splitn(3, ' ');
    let method = start.next()?.to_string();
    let target = start.next()?.to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let length = headers
        .iter()
        .find(|(n, _)| n == "content-length")
        .map_or(0, |(_, v)| v.parse::<usize>().expect("content-length"));
    let mut body = buf[end + 4..].to_vec();
    while body.len() < length {
        match crate::http::read_retry(tls, &mut chunk) {
            Ok(0) | Err(_) => return None,
            Ok(n) => body.extend_from_slice(&chunk[..n]),
        }
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q),
        None => (target.clone(), ""),
    };
    let query = query
        .split('&')
        .filter(|kv| !kv.is_empty())
        .filter_map(|kv| kv.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Some(Req {
        method,
        path,
        query,
        headers,
        body,
    })
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        404 => "Not Found",
        409 => "Conflict",
        422 => "Unprocessable Entity",
        _ => "Status",
    }
}

fn reply_bytes(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status} {}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reason(status),
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

fn reply(status: u16, body: &Value) -> Vec<u8> {
    reply_bytes(status, "application/json", body.to_string().as_bytes())
}

/// The hub's own error object.
fn hub_error(status: u16, code: &str, message: &str, fix: &str) -> Vec<u8> {
    reply(
        status,
        &json!({"code": code, "message": message, "fix": fix, "issues": [],
            "request_id": REQUEST_ID}),
    )
}

fn serve(stream: TcpStream, shared: &Shared) {
    let Ok(conn) = ServerConnection::new(Arc::clone(&shared.config)) else {
        return;
    };
    let mut tls = StreamOwned::new(conn, stream);
    let Some(req) = read_request(&mut tls) else {
        let _ = tls.sock.shutdown(Shutdown::Both);
        return;
    };
    if req.route() == "/objects/get" && req.json()["purpose"] != "canon_state" {
        let hold = shared.history_hold.lock().unwrap().take();
        if let Some((arrived, release)) = hold {
            let _ = arrived.send(());
            // a dropped hold releases the get too
            let _ = release.recv();
        }
    }
    let bytes = match shared.capture {
        Capture::Bodies => {
            shared.log.lock().unwrap().push(req.clone());
            answer(&req, shared)
        }
        Capture::Perf => perf_answer(req, shared),
    };
    if let Some(bytes) = bytes {
        let _ = tls.write_all(&bytes);
        let _ = tls.flush();
        tls.conn.send_close_notify();
        let _ = tls.conn.complete_io(&mut tls.sock);
    }
    let _ = tls.sock.shutdown(Shutdown::Both);
}

/// The status line's code of a reply.
fn status_of(reply: &[u8]) -> u16 {
    std::str::from_utf8(reply.get(9..12).unwrap_or_default())
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

/// The bytes of a reply's body.
fn body_len_of(reply: &[u8]) -> u64 {
    find(reply, b"\r\n\r\n").map_or(0, |i| (reply.len() - i - 4) as u64)
}

/// A put body, decoded: one zstd frame (`Content-Encoding: zstd`) under the batch limit, or the
/// identity body as sent. The compressed size is bounded by the sender's upload bound and the
/// decoded size by `batch_bytes`; a body over either, or a frame that does not decode, is refused.
fn decode_put(req: &mut Req) -> Result<(), Vec<u8>> {
    let encoding = req
        .headers
        .iter()
        .find(|(n, _)| n == "content-encoding")
        .map(|(_, v)| v.to_ascii_lowercase());
    let refuse = |message: &str| {
        hub_error(
            422,
            "E_BAD_INPUT",
            message,
            "send the batch as one zstd frame within the batch bytes",
        )
    };
    match encoding.as_deref() {
        None | Some("identity") => {
            if req.body.len() as u64 > BATCH_BYTES {
                return Err(refuse("the batch is over the batch bytes"));
            }
            Ok(())
        }
        Some("zstd") => {
            if req.body.len() as u64 > WIRE_BYTES {
                return Err(refuse("the compressed body is over the upload bound"));
            }
            let mut decoder = zstd::stream::read::Decoder::new(&req.body[..])
                .map_err(|_| refuse("the body is not a zstd frame"))?;
            let mut out = Vec::new();
            decoder
                .by_ref()
                .take(BATCH_BYTES + 1)
                .read_to_end(&mut out)
                .map_err(|_| refuse("the body is not one valid zstd frame"))?;
            if out.len() as u64 > BATCH_BYTES {
                return Err(refuse("the batch is over the batch bytes"));
            }
            req.body = out;
            Ok(())
        }
        Some(_) => Err(refuse("the body encoding is not taken")),
    }
}

/// One request of a perf-mode hub: the put body is decoded, the request is answered and counted,
/// and no body outlives the call.
fn perf_answer(mut req: Req, shared: &Shared) -> Option<Vec<u8>> {
    let route = req.route().to_string();
    // while the probe records, the phases of a known or get request are this thread's (each
    // request has a thread): `other` is open for the handler's whole time, so they add up to it
    let side = match route.as_str() {
        "/known" => Some("known"),
        "/objects/get" => Some("get"),
        _ => None,
    };
    let started = Instant::now();
    let whole = side.map(|_| phase::enter("other"));
    let (method, path) = (req.method.clone(), req.path.clone());
    let wire = req.body.len() as u64;
    let mut base_named = false;
    let mut keys = 0u64;
    // the records the request's history walks read, and its walks that took a cursor
    let mut walks = (0u64, 0u64);
    let reply = if route == "/objects/put" {
        match decode_put(&mut req) {
            Ok(()) => answer(&req, shared),
            Err(refusal) => Some(refusal),
        }
    } else {
        let request = phase::enter("request");
        if route == "/known" {
            base_named = !req.json()["base"].is_null();
        }
        if route == "/objects/get" {
            let body = req.json();
            let named = body["keys"].as_array().map_or(&[][..], Vec::as_slice);
            keys = named.len() as u64;
            if let Some(asked) = shared.asked.lock().unwrap().as_mut() {
                asked.extend(
                    named
                        .iter()
                        .filter_map(|k| serde_json::from_value::<ObjectKey>(k.clone()).ok()),
                );
            }
        }
        drop(request);
        let ((reply, cursor_walks), reads) = rdy_store::closure::count_walk_reads_for_tests(|| {
            rdy_store::closure::count_cursor_walks_for_tests(|| answer(&req, shared))
        });
        walks = (reads.values().sum(), cursor_walks);
        reply
    };
    let decoded = req.body.len() as u64;
    drop(req);
    let (status, reply_bytes) = reply
        .as_ref()
        .map_or((0, 0), |r| (status_of(r), body_len_of(r)));
    drop(whole);
    let elapsed = started.elapsed();
    let phases = phase::take();
    let mut log = shared.perf.lock().unwrap();
    let entry = PerfEntry {
        method,
        path,
        status,
        request_bytes: wire,
        reply_bytes,
        elapsed,
    };
    if log.record(entry).is_err() {
        // the log is over its bound for good: this request is refused, never counted as success
        return Some(hub_error(
            500,
            "E_INTERNAL",
            PERF_OVERFLOW,
            "send the hub fewer requests",
        ));
    }
    let stats = &mut log.stats;
    if let Some(side) = side {
        add_phases(&mut stats.phases, side, phases);
    }
    match side {
        Some("known") => stats.known_walk_reads += walks.0,
        Some("get") => stats.get_walk_reads += walks.0,
        _ => {}
    }
    stats.cursor_walks += walks.1;
    match route.as_str() {
        "/objects/put" => {
            stats.put_requests += 1;
            stats.raw_object_bytes += decoded;
            stats.wire_object_bytes += wire;
        }
        "/objects/get" => {
            stats.get_requests += 1;
            stats.get_keys += keys;
            stats.raw_object_bytes += reply_bytes;
            stats.wire_object_bytes += reply_bytes;
        }
        "/write" => stats.write_requests += 1,
        "/known" if base_named => stats.known_with_base += 1,
        _ => {}
    }
    reply
}

/// Adds the sums `totals` of one thread to `into`, each named for its `side`. The hub's known
/// step keeps each pass of its history walk (`walk.<pass>` is `known.<pass>`); the walk of a get
/// is one part, `get.walk`, entered as often as the walk was. The records a batch reads and
/// encodes are `read` and `encode`.
fn add_phases(into: &mut Vec<ProbePhase>, side: &str, totals: Vec<phase::Total>) {
    for t in totals {
        let (name, entered) = match t.name.split_once('.') {
            Some(("walk", _)) if side == "get" => ("walk", 0),
            Some((_, part)) => (part, t.entered),
            None => (t.name, t.entered),
        };
        let name = format!("{side}.{name}");
        match into.iter_mut().find(|p| p.name == name) {
            Some(p) => {
                p.elapsed += t.elapsed;
                p.entered += entered;
            }
            None => into.push(ProbePhase {
                name,
                elapsed: t.elapsed,
                entered,
            }),
        }
    }
}

fn key_json(kind: u8, hash: &str) -> Value {
    json!({"hash": hash, "kind": kind})
}

/// The canon state at `root` of the served project, prepared on its first use.
fn prepared_state(
    repo: &mut Repo,
    read: &Arc<ReadState>,
    root: Hash,
) -> Result<Arc<rdy_engine::canon_state_export::PreparedCanonState>, rdy_engine::RdyError> {
    if let Some(p) = repo.prepared.as_ref().filter(|p| p.root() == root) {
        return Ok(Arc::clone(p));
    }
    let p = Arc::new(rdy_engine::canon_state_export::PreparedCanonState::new(
        Arc::clone(read),
        root,
    )?);
    repo.prepared = Some(Arc::clone(&p));
    Ok(p)
}

fn purpose_of(name: &str) -> StreamPurpose {
    match name {
        "view_history" => StreamPurpose::ViewHistory,
        _ => StreamPurpose::CanonHistory,
    }
}

/// The hub store's history of `purpose` from `root` above `base`, in export order.
fn history(
    read: &ReadState,
    purpose: StreamPurpose,
    root: Hash,
    base: Option<Hash>,
) -> Vec<ObjectKey> {
    let found = rdy_store::closure::history_closure_before(
        read.reader(),
        purpose,
        root,
        &BTreeSet::new(),
        base,
        read.seq(),
    )
    .expect("a history closure");
    found.records.to_vec()
}

/// [`history`] for a request: a perf-mode hub keeps the last whole history it walked, since every
/// get of one pull asks for the same one; the default mode walks each time.
fn history_of(
    repo: &mut Repo,
    capture: Capture,
    read: &ReadState,
    purpose: StreamPurpose,
    root: Hash,
    base: Option<Hash>,
) -> Arc<Vec<ObjectKey>> {
    if capture != Capture::Perf || base.is_some() {
        return Arc::new(history(read, purpose, root, base));
    }
    let name = purpose.name().to_string();
    if let Some((n, r, keys)) = &repo.closure
        && *n == name
        && *r == root
    {
        return Arc::clone(keys);
    }
    let keys = Arc::new(history(read, purpose, root, None));
    repo.closure = Some((name, root, Arc::clone(&keys)));
    keys
}

/// The pull of `purpose` from `root` above `base` that a cursor-giving hub serves, prepared
/// once with the client's `cursor` on the pull's first page (`first`), from the store as it
/// stands; its later pages, with the same cursor, read the same selection.
fn cursor_pull(
    repo: &mut Repo,
    read: &Arc<ReadState>,
    purpose: StreamPurpose,
    root: Hash,
    base: Option<Hash>,
    cursor: Option<&str>,
    first: bool,
) -> Result<Arc<stream_export::PreparedPull>, rdy_engine::RdyError> {
    let name = purpose.name().to_string();
    if !first
        && let Some((n, r, b, c, pull)) = &repo.pull
        && *n == name
        && *r == root
        && *b == base
        && c.as_deref() == cursor
    {
        return Ok(Arc::clone(pull));
    }
    let bytes = cursor.and_then(rdy_engine::hub_cursor::decode_cursor);
    let pull = Arc::new(stream_export::PreparedPull::with_cursor(
        Arc::clone(read),
        purpose,
        root,
        base,
        bytes.as_deref(),
    )?);
    repo.pull = Some((
        name,
        root,
        base,
        cursor.map(str::to_string),
        Arc::clone(&pull),
    ));
    Ok(pull)
}

/// The request's `cursor` member: none when absent or null; refused (`E_HUB_BAD_INPUT`, the
/// bad-member code) when it is not a wire cursor.
fn cursor_of(r: &Value) -> Result<Option<String>, Vec<u8>> {
    match &r["cursor"] {
        Value::Null => Ok(None),
        Value::String(c) if rdy_engine::hub_cursor::wire_cursor_ok(c) => Ok(Some(c.clone())),
        _ => Err(hub_error(
            400,
            "E_HUB_BAD_INPUT",
            "the cursor is not valid",
            "send base64url with no padding, at most 1024 characters",
        )),
    }
}

fn parse_hash(v: &Value) -> Option<Hash> {
    v.as_str().and_then(|s| s.parse().ok())
}

fn answer(req: &Req, shared: &Shared) -> Option<Vec<u8>> {
    let fault = shared.fault.lock().unwrap().clone();
    let mut repo = shared.repo.lock().unwrap();
    match (req.method.as_str(), req.path.as_str(), req.route()) {
        ("GET", REMOTE_PATH, _) => Some(reply(
            200,
            &json!({"sync_base": SYNC_BASE, "protocols": [1]}),
        )),
        ("POST", _, "/state") => {
            let r = req.json();
            let views: Vec<Value> = r["views"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|name| {
                    let held = repo.views.get(name).cloned().or_else(|| {
                        // a view of the served project is on the hub too
                        let read = repo.store.as_ref()?;
                        let head = read.view_head(name)?.head;
                        let mut root = head;
                        while let Some(prev) = read.reader().view_op(&root).ok()?.prev {
                            root = prev;
                        }
                        Some((root.to_string(), head.to_string()))
                    });
                    match held {
                        Some((root, head)) => json!({
                            "name": name, "root": key_json(VIEW_OP, &root),
                            "head": key_json(VIEW_OP, &head),
                        }),
                        None => json!({"name": name, "root": null, "head": null}),
                    }
                })
                .collect();
            let streams = if repo.canon_state {
                json!([2, 4, 5])
            } else {
                json!([2, 4])
            };
            let mut state = json!({"canon": repo.canon.as_deref().map(|h| key_json(LANDING, h)),
                "repo_id": repo.repo_id, "rdy": r["rdy"],
                "stream_read": streams, "stream_write": streams, "features": [],
                "min_rdy": repo.min_rdy, "batch_bytes": BATCH_BYTES,
                "batch_records": 100_000, "quarantine_seconds": 86_400,
                "profile": null, "audience": null, "artifact_bytes": 1_073_741_824u64,
                "artifact_files": 32_000, "views": views});
            if shared.capture == Capture::Perf {
                // a perf-mode hub takes zstd put bodies (D-SEGWK)
                state["zstd"] = json!(true);
            }
            Some(reply(200, &state))
        }
        ("POST", _, "/known") => {
            let request = phase::enter("request");
            let r = req.json();
            if r["push"].is_string() {
                let push = r["push"].as_str().unwrap_or_default();
                let mine = repo.quarantine.get(push);
                let missing: Vec<Value> = r["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|k| serde_json::from_value::<ObjectKey>(k.clone()).ok())
                    .filter(|k| !repo.held.contains(k) && !mine.is_some_and(|m| m.contains(k)))
                    .map(|k| key_json(k.kind, &k.hash.to_string()))
                    .collect();
                return Some(reply(200, &json!({"missing": missing})));
            }
            let Some(read) = repo.store.clone() else {
                return Some(hub_error(
                    404,
                    "E_HUB_NOT_FOUND",
                    "hub repo acme/docs holds no such record",
                    "run rdy pull again; it reads the hub's state first",
                ));
            };
            let root: ObjectKey = serde_json::from_value(r["root"].clone()).ok()?;
            let base = serde_json::from_value::<ObjectKey>(r["base"].clone())
                .ok()
                .filter(|b| read.reader().has_kind(b.kind, &b.hash).unwrap_or(false))
                .map(|b| b.hash);
            drop(request);
            if r["purpose"] == "canon_state" {
                let after = serde_json::from_value::<ObjectKey>(r["after"].clone()).ok();
                return Some(
                    match prepared_state(&mut repo, &read, root.hash)
                        .and_then(|p| p.page(after, rdy_engine::history_facts::MAX_KEYS))
                    {
                        Ok(page) => {
                            let keys: Vec<Value> = page
                                .keys
                                .iter()
                                .map(|k| key_json(k.kind, &k.hash.to_string()))
                                .collect();
                            let next = page.next.map(|k| key_json(k.kind, &k.hash.to_string()));
                            reply(200, &json!({"keys": keys, "next": next}))
                        }
                        Err(e) => hub_error(422, "E_BAD_INPUT", &e.message, &e.fix),
                    },
                );
            }
            let purpose = purpose_of(r["purpose"].as_str().unwrap_or("canon_history"));
            let cursor = match cursor_of(&r) {
                Ok(c) => c,
                Err(refused) => return Some(refused),
            };
            let cursors = shared.capture == Capture::Perf && repo.keep_cursors;
            if cursors {
                // one prepared pull with the client's cursor: its pages are the selection's,
                // each with the cursor of the snapshot they come from
                let after = serde_json::from_value::<ObjectKey>(r["after"].clone()).ok();
                let first = r["after"].is_null();
                let page = cursor_pull(
                    &mut repo,
                    &read,
                    purpose,
                    root.hash,
                    base,
                    cursor.as_deref(),
                    first,
                )
                .and_then(|pull| {
                    let _reply = phase::enter("reply");
                    Ok((pull.page(after, KNOWN_PAGE)?, pull.cursor()?))
                });
                return Some(match page {
                    Ok((page, end)) => {
                        let keys: Vec<Value> = page
                            .keys
                            .iter()
                            .map(|k| key_json(k.kind, &k.hash.to_string()))
                            .collect();
                        let next = page.next.map(|k| key_json(k.kind, &k.hash.to_string()));
                        let end = rdy_engine::hub_cursor::encode_cursor(&end);
                        reply(200, &json!({"cursor": end, "keys": keys, "next": next}))
                    }
                    Err(e) => hub_error(422, "E_BAD_INPUT", &e.message, &e.fix),
                });
            }
            let all = history_of(&mut repo, shared.capture, &read, purpose, root.hash, base);
            let _reply = phase::enter("reply");
            if shared.capture == Capture::Perf {
                // pages of the history's keys, after the cursor the client sends
                let start = match serde_json::from_value::<ObjectKey>(r["after"].clone()).ok() {
                    None => 0,
                    Some(k) => match all.iter().position(|x| *x == k) {
                        Some(i) => i + 1,
                        None => {
                            return Some(hub_error(
                                422,
                                "E_BAD_INPUT",
                                "the cursor names no key of this history",
                                "ask again from the start",
                            ));
                        }
                    },
                };
                let rest = &all[start..];
                let page = &rest[..rest.len().min(KNOWN_PAGE)];
                let keys: Vec<Value> = page
                    .iter()
                    .map(|k| key_json(k.kind, &k.hash.to_string()))
                    .collect();
                let next = (rest.len() > page.len())
                    .then(|| page.last().map(|k| key_json(k.kind, &k.hash.to_string())))
                    .flatten();
                return Some(reply(200, &json!({"keys": keys, "next": next})));
            }
            let keys: Vec<Value> = all
                .iter()
                .map(|k| key_json(k.kind, &k.hash.to_string()))
                .collect();
            Some(reply(200, &json!({"keys": keys, "next": null})))
        }
        ("POST", _, "/objects/put") => {
            let push = req.query.get("push").cloned().unwrap_or_default();
            let report = match stream_check::check_batch(&req.body[..], None) {
                Ok(r) => r,
                Err(e) => return Some(hub_error(422, "E_BAD_INPUT", &e.message, &e.fix)),
            };
            repo.roots.insert(push.clone(), report.header.tag);
            let total = {
                let t = repo.put_bytes.entry(push.clone()).or_default();
                *t += req.body.len() as u64;
                *t
            };
            let mine = repo.quarantine.entry(push).or_default();
            mine.extend(report.keys.iter().copied());
            let records = mine.len();
            // a hub replies the push's bytes so far, not this put's
            Some(reply(200, &json!({"records": records, "bytes": total})))
        }
        ("POST", _, "/objects/get") => {
            let request = phase::enter("request");
            let r = req.json();
            let read = repo.store.clone()?;
            let root: ObjectKey = serde_json::from_value(r["root"].clone()).ok()?;
            let cursor = match cursor_of(&r) {
                Ok(c) => c,
                Err(refused) => return Some(refused),
            };
            if r["purpose"] == "canon_state" {
                let keys: Vec<ObjectKey> = r["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|k| serde_json::from_value(k.clone()).ok())
                    .collect();
                let mut out = Vec::new();
                return Some(
                    match prepared_state(&mut repo, &read, root.hash)
                        .and_then(|p| p.write_keys(&keys, &mut out).map(drop))
                    {
                        Ok(()) => reply_bytes(200, "application/octet-stream", &out),
                        Err(e) => hub_error(422, "E_BAD_INPUT", &e.message, &e.fix),
                    },
                );
            }
            let purpose = purpose_of(r["purpose"].as_str().unwrap_or("canon_history"));
            if shared.capture == Capture::Perf {
                // exactly the named records, as a hub's get reads them; a landing and its
                // snapshot delta may travel in separate batches
                let keys: Vec<ObjectKey> = r["keys"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|k| serde_json::from_value(k.clone()).ok())
                    .collect();
                drop(request);
                let mut out = Vec::new();
                // the get of a pull a cursor-giving hub prepared, with the cursor its pages
                // carried, reads that pull's selection
                let prepared = repo
                    .pull
                    .as_ref()
                    .filter(|(n, r, _, c, _)| {
                        repo.keep_cursors && n == purpose.name() && *r == root.hash && *c == cursor
                    })
                    .map(|(.., pull)| Arc::clone(pull));
                // a cursor is a hint, never a narrower answer: keys outside that selection are
                // served as with no cursor
                if let Some(pull) = prepared {
                    if pull.write_keys(&keys, &mut out).is_ok() {
                        return Some(phase::time("batch.encode", || {
                            reply_bytes(200, "application/octet-stream", &out)
                        }));
                    }
                    out.clear();
                }
                return Some(
                    match stream_export::write_history_keys(
                        &read, purpose, root.hash, &keys, &mut out,
                    ) {
                        Ok(_) => phase::time("batch.encode", || {
                            reply_bytes(200, "application/octet-stream", &out)
                        }),
                        Err(e) => hub_error(422, "E_BAD_INPUT", &e.message, &e.fix),
                    },
                );
            }
            let want: BTreeSet<ObjectKey> = r["keys"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|k| serde_json::from_value(k.clone()).ok())
                .collect();
            let all: BTreeSet<ObjectKey> =
                history_of(&mut repo, shared.capture, &read, purpose, root.hash, None)
                    .iter()
                    .copied()
                    .collect();
            let mut known: BTreeSet<ObjectKey> = all.difference(&want).copied().collect();
            if let Some(kind) = repo.get_omits {
                known.extend(all.iter().filter(|k| k.kind == kind).copied());
            }
            let mut out = Vec::new();
            stream_export::write_history(&read, purpose, root.hash, None, &known, &mut out).ok()?;
            Some(reply_bytes(200, "application/octet-stream", &out))
        }
        ("POST", _, "/write") => match fault {
            Fault::RefuseWrite(status, body) => {
                Some(reply_bytes(status, "application/json", body.as_bytes()))
            }
            Fault::LoseWrite => None,
            Fault::HoldWrite(number) => {
                let r = req.json();
                let push = r["push"].as_str().unwrap_or_default();
                let q = repo.quarantine.remove(push).unwrap_or_default();
                repo.held.extend(q);
                let tip = repo.canon.as_deref().map(|t| key_json(LANDING, t));
                Some(reply(
                    200,
                    &json!({"outcome": "held", "tip": tip,
                        "request": {"number": number, "version": 1}, "min_rdy_raised": false}),
                ))
            }
            _ => {
                let r = req.json();
                let push = r["push"].as_str().unwrap_or_default().to_string();
                let view = r["view"].as_str().map(str::to_string);
                let head = repo
                    .roots
                    .get(&push)
                    .map(ToString::to_string)
                    .or_else(|| r["expected"]["hash"].as_str().map(str::to_string))?;
                let expected = r["expected"]["hash"].as_str().map(str::to_string);
                let (kind, current) = match &view {
                    Some(v) => (VIEW_OP, repo.views.get(v).map(|x| x.1.clone())),
                    None => (LANDING, repo.canon.clone()),
                };
                let forced = matches!(r["kind"].as_str(), Some("force" | "restore"));
                if !forced && expected != current {
                    return Some(hub_error(
                        409,
                        "E_HUB_BEHIND",
                        "Hub canon's tip, or the view's head, moved since the client read it.",
                        "Pull, then push again.",
                    ));
                }
                let q = repo.quarantine.remove(&push).unwrap_or_default();
                repo.held.extend(q);
                match &view {
                    Some(v) => {
                        let root = repo
                            .views
                            .get(v)
                            .map(|x| x.0.clone())
                            .unwrap_or_else(|| head.clone());
                        repo.views.insert(v.clone(), (root, head.clone()));
                    }
                    None => repo.canon = Some(head.clone()),
                }
                repo.outcomes.insert(
                    push,
                    (
                        r["kind"].as_str().unwrap_or("landings").to_string(),
                        head.clone(),
                    ),
                );
                Some(reply(
                    200,
                    &json!({"outcome": "taken", "tip": key_json(kind, &head),
                        "request": null, "min_rdy_raised": false}),
                ))
            }
        },
        // the dump step (wire fixture v5): the file, or the hub's refusal of a dump that does
        // not exist, is not ready or another account started
        ("POST", _, "/dump") => {
            let id = req.json()["dump"].as_str().unwrap_or_default().to_string();
            Some(match repo.dumps.get(&id) {
                Some(bytes) => reply_bytes(200, "application/octet-stream", bytes),
                None => hub_error(
                    404,
                    "E_HUB_NOT_FOUND",
                    &format!("no dump {id} of yours in acme/docs"),
                    "start a dump with dumps.create, then wait for it to succeed",
                ),
            })
        }
        ("POST", _, "/settings") => {
            let body = repo.settings.clone().unwrap_or_else(|| settings_step(5));
            if let Some(tip) = repo.move_on_settings.take() {
                repo.canon = Some(tip);
            }
            Some(reply(200, &body))
        }
        ("POST", _, "/outcome") => {
            if let Fault::RefuseOutcome(status, body) = fault {
                return Some(reply_bytes(status, "application/json", body.as_bytes()));
            }
            let r = req.json();
            let push = r["push"].as_str().unwrap_or_default();
            Some(reply(
                200,
                &match repo.outcomes.get(push) {
                    Some((kind, tip)) => json!({"outcome": "taken", "kind": kind,
                        "tip": key_json(LANDING, tip), "code": null, "request": null,
                        "request_state": null, "view": null}),
                    None => json!({"outcome": "unknown", "kind": null, "tip": null,
                        "code": null, "request": null, "request_state": null, "view": null}),
                },
            ))
        }
        _ => Some(reply(404, &json!({}))),
    }
}

/// The steps of rdyhub's wire fixture v2.
pub fn fixture_v2() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures/sync/sync-client-wire-v2.json");
    serde_json::from_slice(&std::fs::read(path).expect("fixture v2")).expect("fixture v2 JSON")
}

/// The settings reply body of fixture v2's step `i` (5 "none", 12 "mismatch", 19 "pack").
pub fn settings_step(i: usize) -> Value {
    let f = fixture_v2();
    let step = &f["steps"][i];
    assert_eq!(step["step"], "settings", "step {i}");
    step["reply"]["body"].clone()
}

/// A private user config home: `rdy/config.yaml` names the person and trusts the hub's CA; the
/// directories are 0700.
pub struct Home {
    pub dir: tempfile::TempDir,
}

impl Home {
    pub fn new(hub: &Hub) -> Home {
        let dir = tempfile::tempdir().expect("tempdir");
        set_mode(dir.path(), 0o700).unwrap();
        std::fs::create_dir(dir.path().join("rdy")).unwrap();
        set_mode(&dir.path().join("rdy"), 0o700).unwrap();
        let pem = dir.path().join("ca.pem");
        std::fs::write(&pem, &hub.ca_pem).unwrap();
        std::fs::write(
            dir.path().join("rdy/config.yaml"),
            format!(
                "actor: human:qa\nhub:\n  installs:\n    \"{}\":\n      ca_file: {}\n",
                hub.origin(),
                pem.display()
            ),
        )
        .unwrap();
        Home { dir }
    }

    pub fn config(&self) -> PathBuf {
        self.dir.path().join("rdy/config.yaml")
    }

    pub fn creds(&self) -> PathBuf {
        self.dir.path().join("rdy/credentials.yaml")
    }

    pub fn env(&self) -> Vec<(String, String)> {
        let home = self.dir.path().to_string_lossy().into_owned();
        vec![
            ("XDG_CONFIG_HOME".into(), home.clone()),
            ("HOME".into(), home),
            ("USER".into(), "qa".into()),
        ]
    }

    /// A ready sign-in to `origin`, fresh for 50 minutes.
    pub fn signed_in(&self, origin: &str) {
        let mut file = CredentialFile::default();
        file.set(
            Origin::parse(origin).unwrap(),
            Some(Credential::Ready(ReadyCredential {
                access_token: Secret::new(ACCESS),
                refresh_token: Secret::new(REFRESH),
                expires_at_ms: now_ms() + 3_000_000,
                account: ACCOUNT.into(),
                handle: HANDLE.into(),
            })),
        );
        std::fs::write(self.creds(), encode_credentials(&file).unwrap()).unwrap();
        set_mode(&self.creds(), 0o600).unwrap();
    }
}

// ---------------------------------------------------------------------------------------------
// Projects, commands and chat clients
// ---------------------------------------------------------------------------------------------

use crate::fixtures::{land, write};
use crate::mcp::{McpClient, Reply as McpReply};
use rdy_engine::Rdy;
use rdy_engine::hub_config::RemoteMode;
use rdy_engine::hub_remotes::{RemoteLevel, RemoteService};
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// Writes the doc `name` in view `work` and lands it; returns the landing.
pub fn land_doc(r: &mut Rdy, name: &str) -> Hash {
    write(
        r,
        "work",
        json!([{"op": "create", "type": "doc", "fields": {"name": name, "title": name, "doc_type": "page"}}]),
    )
    .unwrap();
    land(r, "work").unwrap();
    r.read().canon_head().expect("a landing")
}

/// Adds the share remote `origin` at `url` to the project at `project`, as `home`'s user.
pub fn add_share_remote(
    project: &Path,
    home: &Home,
    url: &str,
) -> Result<(), rdy_engine::RdyError> {
    RemoteService::new(project, &home.config())
        .add("origin", url, RemoteMode::Share, RemoteLevel::Project)
        .map(|_| ())
}

/// A served project in a short directory with the landings of the docs `docs`, oldest first.
pub struct Proj {
    pub dir: tempfile::TempDir,
    pub landings: Vec<Hash>,
}

impl Proj {
    pub fn new(docs: &[&str]) -> Proj {
        let dir = crate::daemon::short_tempdir();
        let mut r = Rdy::init(dir.path(), "rdy-standard").expect("init");
        let landings = docs.iter().map(|d| land_doc(&mut r, d)).collect();
        r.close().unwrap();
        let cfg = dir.path().join(".rdy.yaml");
        let mut text = std::fs::read_to_string(&cfg).unwrap();
        text.push_str("serve:\n  idle_timeout: 60\n");
        std::fs::write(&cfg, text).unwrap();
        Proj { dir, landings }
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Lands the docs `docs` more in the project (its daemon must not run).
    pub fn land_more(&mut self, docs: &[&str]) {
        let mut r = Rdy::open(self.path()).unwrap();
        for d in docs {
            self.landings.push(land_doc(&mut r, d));
        }
        r.close().unwrap();
    }

    /// The project's repo id.
    pub fn repo_id(&self) -> String {
        let r = Rdy::open(self.path()).unwrap();
        let id = r.read().repo_id().unwrap().to_string();
        r.close().unwrap();
        id
    }

    /// Adds the share remote `origin` at `url`, as `home`'s user.
    pub fn remote(&self, home: &Home, url: &str) {
        add_share_remote(self.path(), home, url).unwrap();
    }

    /// Stops the project's daemon, if one runs.
    pub fn stop_daemon(&self, home: &Home) {
        let _ = command(self.path(), home, &["serve", "--stop"]).output();
    }

    /// A copy of the project as it stands (its daemon stopped first): the same repo, which the
    /// hub serves as its store. Returns the copy's directory and its open project.
    pub fn copy(&self, home: &Home) -> (tempfile::TempDir, Rdy) {
        self.stop_daemon(home);
        fn copy_dir(from: &Path, to: &Path) {
            std::fs::create_dir_all(to).unwrap();
            for entry in std::fs::read_dir(from).unwrap() {
                let entry = entry.unwrap();
                let p = entry.path();
                if p.is_dir() {
                    copy_dir(&p, &to.join(entry.file_name()));
                } else {
                    std::fs::copy(&p, to.join(entry.file_name())).unwrap();
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let to = dir.path().join("hub");
        copy_dir(self.path(), &to);
        let _ = std::fs::remove_file(to.join(".rdy/daemon.json"));
        let r = Rdy::open(&to).unwrap();
        (dir, r)
    }
}

impl Drop for Proj {
    fn drop(&mut self) {
        let _ = crate::fixtures::rdy_command()
            .env_clear()
            .envs(crate::fixtures::coverage_env())
            .arg("--project")
            .arg(self.dir.path())
            .args(["serve", "--stop"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// A hub, a home that trusts it and is signed in there, and a project with the share remote
/// `origin` on it.
pub struct Kit {
    pub hub: Hub,
    pub home: Home,
    pub proj: Proj,
}

pub fn kit(docs: &[&str]) -> Kit {
    let hub = Hub::start();
    let home = Home::new(&hub);
    home.signed_in(hub.origin());
    let proj = Proj::new(docs);
    proj.remote(&home, &format!("{}{REMOTE_PATH}", hub.origin()));
    Kit { hub, home, proj }
}

/// `rdy <args>` in the directory `dir`, outside every project, as the person of `home`, with
/// only what Windows needs of this process.
pub fn command_in(dir: &Path, home: &Home, args: &[&str]) -> Command {
    let mut cmd = crate::fixtures::rdy_command();
    cmd.env_clear()
        .envs(crate::fixtures::coverage_env())
        .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
        .envs(std::env::var_os("TEMP").map(|dir| ("TEMP", dir)))
        .envs(std::env::var_os("TMP").map(|dir| ("TMP", dir)))
        // Windows keeps the root lock below it (D-BHHAH), and this process opens the same stores:
        // its own value, so that both use one lock file
        .envs(std::env::var_os("LOCALAPPDATA").map(|dir| ("LOCALAPPDATA", dir)))
        .envs(home.env())
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null());
    cmd
}

/// `rdy --project <p> <args>` as the person of `home`, with only what Windows needs of this
/// process.
pub fn command(p: &Path, home: &Home, args: &[&str]) -> Command {
    let mut cmd = crate::fixtures::rdy_command();
    cmd.env_clear()
        .envs(crate::fixtures::coverage_env())
        .envs(std::env::var_os("SystemRoot").map(|root| ("SystemRoot", root)))
        .envs(std::env::var_os("TEMP").map(|dir| ("TEMP", dir)))
        .envs(std::env::var_os("TMP").map(|dir| ("TMP", dir)))
        // Windows keeps the root lock below it (D-BHHAH), and this process opens the same stores:
        // its own value, so that both use one lock file
        .envs(std::env::var_os("LOCALAPPDATA").map(|dir| ("LOCALAPPDATA", dir)))
        .envs(home.env())
        .arg("--project")
        .arg(p)
        .args(args)
        .current_dir(p)
        .stdin(Stdio::null());
    cmd
}

/// Runs `rdy <args>` for the kit's person and checks that no output holds a token.
pub fn run(k: &Kit, args: &[&str]) -> Output {
    let o = command(k.proj.path(), &k.home, args)
        .output()
        .expect("run rdy");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    );
    for s in [ACCESS, REFRESH, "Bearer"] {
        assert!(!all.contains(s), "rdy {args:?} printed {s}:\n{all}");
    }
    o
}

/// The JSON of a `--json` run: stdout on success, the error on stderr's last line on failure.
pub fn parsed(o: &Output) -> (bool, Value) {
    let ok = o.status.success();
    let text = String::from_utf8_lossy(if ok { &o.stdout } else { &o.stderr }).into_owned();
    let v = serde_json::from_str(text.trim()).unwrap_or_else(|_| {
        serde_json::from_str(text.trim().lines().last().unwrap_or(""))
            .unwrap_or(Value::String(text))
    });
    (ok, v)
}

/// `rdy --json <args>`: its JSON, which must be a success.
pub fn cli_ok(k: &Kit, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let (ok, v) = parsed(&run(k, &all));
    assert!(ok, "rdy {args:?}: {v}");
    v
}

/// `rdy --json <args>`: its error, which must be a failure.
pub fn cli_err(k: &Kit, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let (ok, v) = parsed(&run(k, &all));
    assert!(!ok, "rdy {args:?} succeeded: {v}");
    v
}

/// The text of a run (stdout and stderr), which must be a success.
pub fn cli_text(k: &Kit, args: &[&str]) -> String {
    let o = run(k, args);
    assert!(
        o.status.success(),
        "rdy {args:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// An MCP client of the kit's daemon (`rdy mcp`, the proxy), with a session of `role` and the
/// agent identity `agent:claude` unless `role` is `None`.
pub fn chat(k: &Kit, role: Option<&str>) -> McpClient {
    let mut c = McpClient::start_proxy_capturing(k.proj.path(), &k.home.env());
    if let Some(role) = role {
        let r = c.call(
            "rdy_session",
            json!({"actor": "agent:claude", "run": "r7", "role": role}),
        );
        assert!(r.is_ok(), "{r:?}");
    }
    c
}

pub fn mcp_ok(c: &mut McpClient, tool: &str, args: Value) -> Value {
    match c.call(tool, args.clone()) {
        McpReply::Ok(v) => v,
        other => panic!("{tool} {args}: {other:?}"),
    }
}

pub fn mcp_err(c: &mut McpClient, tool: &str, args: Value) -> Value {
    match c.call(tool, args.clone()) {
        McpReply::ToolError(v) => v,
        other => panic!("{tool} {args}: expected a refusal, got {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// URL clones
// ---------------------------------------------------------------------------------------------

/// The hub URL of the kit's remote, in canonical form.
pub fn hub_url(k: &Kit) -> String {
    format!("{}{REMOTE_PATH}", k.hub.origin())
}

/// The hub serves a copy of the kit's project as hub canon, with its repo id, after `more`
/// landings in the copy. Keep the returned copy while the hub serves it.
pub fn serve_copy(k: &Kit, more: &[&str]) -> (tempfile::TempDir, Rdy) {
    let (dir, mut r) = k.proj.copy(&k.home);
    for d in more {
        land_doc(&mut r, d);
    }
    k.hub.serve(r.read());
    k.hub
        .set_canon(r.read().canon_head(), Some(k.proj.repo_id()));
    (dir, r)
}

/// Every entry under `dir`, by relative path, with a file's bytes (a directory's are empty);
/// None when `dir` is absent.
pub fn tree(dir: &Path) -> Option<BTreeMap<String, Vec<u8>>> {
    fn walk(root: &Path, at: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for entry in std::fs::read_dir(at).unwrap() {
            let p = entry.unwrap().path();
            let rel = p
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            if p.is_dir() {
                out.insert(format!("{rel}/"), Vec::new());
                walk(root, &p, out);
            } else {
                out.insert(rel, std::fs::read(&p).unwrap());
            }
        }
    }
    if !dir.exists() {
        return None;
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    Some(out)
}

/// The routes a URL clone may send: hub read steps only.
pub const READ_ROUTES: [&str; 5] = ["discovery", "state", "settings", "known", "objects/get"];

/// The fetch routes: none follows a refused settings read.
pub fn fetches(k: &Kit) -> usize {
    k.hub
        .routes()
        .iter()
        .filter(|r| *r == "known" || *r == "objects/get")
        .count()
}

/// The built-in pack as the render inputs carry it: resolved, in full.
pub fn builtin_pack() -> Value {
    let pack = rdy_schema::PackSet::with_builtin()
        .resolve("rdy-standard")
        .unwrap();
    serde_json::to_value(pack).unwrap()
}

/// This rdy's built-in pack in full, named `name`, as another engine would capture it: the
/// prose type lacks the `planned` field this engine gives every content type. Its digest is not
/// the built-in pack's, and its source form resolves here to another pack, so a clone of it
/// refuses whatever wire fixture is pinned.
pub fn other_engine_pack(name: &str) -> Value {
    let mut pack = builtin_pack();
    pack["name"] = json!(name);
    let fields = pack["block_types"]["prose"]["fields"]
        .as_object_mut()
        .unwrap();
    assert!(fields.remove("planned").is_some(), "prose has planned");
    pack
}

/// A settings reply holding `pack` in full, captured by rdy `rdy` (none when None).
pub fn pack_settings(pack: Value, rdy: Option<&str>) -> Value {
    let mut b = settings_step(19);
    b["pack"] = pack;
    b["rdy"] = rdy.map_or(Value::Null, |v| json!(v));
    b
}

/// This rdy's version.
pub fn this_rdy() -> String {
    rdy_engine::render_inputs::RDY_VERSION.to_string()
}

/// A plain `major.minor.patch` version as numbers.
pub fn version(v: &str) -> (u64, u64, u64) {
    let n: Vec<u64> = v.split('.').map(|p| p.parse().unwrap()).collect();
    (n[0], n[1], n[2])
}

/// A version newer than this rdy.
pub fn newer_rdy() -> String {
    let (major, minor, _) = version(&this_rdy());
    format!("{major}.{}.0", minor + 1)
}

/// A version older than this rdy.
pub fn older_rdy() -> String {
    "0.1.0".to_string()
}

/// D-7PYYS's refusal of `member` from hub repo `url`, captured by rdy `captured`: its message
/// and fix, filled in.
pub fn unfit_words(member: &str, url: &str, captured: Option<&str>) -> (String, String) {
    let this = this_rdy();
    match captured {
        Some(c) => {
            let message = format!(
                "the {member} of hub repo {url} comes from rdy {c} and does not fit rdy {this}"
            );
            let newer = version(c) > version(&this);
            let fix = if newer {
                format!("update rdy to {c} or later, then clone again")
            } else {
                format!("have the hub repo's next push come from rdy {this}, then clone again")
            };
            (message, fix)
        }
        None => (
            format!("the {member} of hub repo {url} does not fit rdy {this}"),
            format!("update rdy, or have the hub repo's next push come from rdy {this}"),
        ),
    }
}

/// The settings refusals of D-7PYYS: a label, the settings reply, the member the refusal names,
/// and the capturing rdy (none for a bundle with no `rdy`). Every case carries the sentinels
/// [`SENTINELS`] where this rdy cannot read them.
pub fn refusal_cases() -> Vec<(String, Value, &'static str, Option<String>)> {
    let mut out = Vec::new();
    for captured in [Some(newer_rdy()), Some(older_rdy()), Some(this_rdy()), None] {
        let named = captured.clone().unwrap_or_else(|| "none".into());
        let c = captured.as_deref();
        // the pack: an unknown key, an unreadable value, an unknown key in a nested part
        let mut p = builtin_pack();
        p["sentinel_key_q7"] = json!("sentinel_value_q7");
        out.push((
            format!("pack key, rdy {named}"),
            pack_settings(p, c),
            "pack",
            captured.clone(),
        ));
        let mut p = builtin_pack();
        p["version"] = json!({"sentinel_key_v3": "sentinel_value_v3"});
        out.push((
            format!("pack value, rdy {named}"),
            pack_settings(p, c),
            "pack",
            captured.clone(),
        ));
        let mut p = builtin_pack();
        let first = p["block_types"]
            .as_object()
            .unwrap()
            .keys()
            .next()
            .unwrap()
            .clone();
        p["block_types"][&first]["sentinel_key_n5"] = json!(1);
        out.push((
            format!("nested pack key, rdy {named}"),
            pack_settings(p, c),
            "pack",
            captured.clone(),
        ));
        let mut p = builtin_pack();
        p["block_types"][&first]["body"] = json!("sentinel_value_n6");
        out.push((
            format!("nested pack value, rdy {named}"),
            pack_settings(p, c),
            "pack",
            captured.clone(),
        ));
        // a setting: an unknown word, a number outside its range, an unknown key
        let mut b = settings_step(12);
        b["rdy"] = c.map_or(Value::Null, |v| json!(v));
        let mut gate = b.clone();
        gate["coverage_gate"] = json!("sentinel_value_g1");
        out.push((
            format!("gate word, rdy {named}"),
            gate,
            "coverage_gate",
            captured.clone(),
        ));
        let mut target = b.clone();
        target["coverage_target"] = json!(101);
        out.push((
            format!("target range, rdy {named}"),
            target,
            "coverage_target",
            captured.clone(),
        ));
        let mut propose = b.clone();
        propose["propose"] = json!({"cadence": "task", "sentinel_key_p2": "sentinel_value_p2"});
        out.push((
            format!("propose key, rdy {named}"),
            propose,
            "propose",
            captured.clone(),
        ));
        let mut title = b.clone();
        title["title"] = json!({"sentinel_key_t4": "sentinel_value_t4"});
        out.push((
            format!("title value, rdy {named}"),
            title,
            "title",
            captured.clone(),
        ));
    }
    out
}

/// The sentinel keys and values of [`refusal_cases`]: no refusal quotes one.
pub const SENTINELS: [&str; 5] = ["sentinel", "q7", "v3", "n5", "g1"];

// ---------------------------------------------------------------------------------------------
// The pull probe
// ---------------------------------------------------------------------------------------------

use crate::fixtures::approver;
use rdy_engine::engine::{Engine, Local};
use rdy_engine::hub_config::HubConfig;
use rdy_engine::hub_http::HttpHubTransport;
use rdy_engine::hub_publish::{PublishRenderer, RenderedUpload};
use rdy_engine::hub_sync::{PullRequest, SyncService};
use rdy_engine::hub_sync_wire::HttpSyncWire;
use rdy_engine::hub_types::SystemHubClock;
use rdy_engine::render_inputs::RenderInputs;
use rdy_engine::{E_INTERNAL, RdyError, Scope, Session};

/// What the probe does to the hub's project before each pull.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PullProbeMode {
    /// One new landing in the hub's project: a new doc, written in a view of its own, proposed
    /// and landed.
    OneLanding,
    /// Nothing: the pull finds hub canon where the client has it.
    NoChange,
}

impl PullProbeMode {
    /// The mode's word, as the probe's command line takes it.
    pub fn word(self) -> &'static str {
        match self {
            PullProbeMode::OneLanding => "one-landing",
            PullProbeMode::NoChange => "no-change",
        }
    }
}

/// One pull of the probe.
#[derive(Clone, Debug)]
pub struct PullProbeRun {
    /// The pull's wall time: its transports, the project's open, the pull and the close.
    pub total: Duration,
    /// The pull's requests, in the order the hub answered them, each with the hub's own time.
    pub requests: Vec<PerfEntry>,
    /// The client's canon head before and after the pull.
    pub canon_before: Hash,
    pub canon_after: Hash,
    /// The keys the pull's get requests asked the hub for.
    pub fetched: Vec<ObjectKey>,
    /// Where the time went: the client's phases, then the hub's.
    pub phases: Vec<ProbePhase>,
    /// The records the hub's history walks read for the pull's known and get requests
    /// ([`PerfStats::known_walk_reads`], [`PerfStats::get_walk_reads`]): a count, not a time.
    pub known_walk_reads: u64,
    pub get_walk_reads: u64,
    /// The hub's walks for the pull that took the client's cursor ([`PerfStats::cursor_walks`]).
    pub cursor_walks: u64,
}

/// One phase of a probe run, as `rdy_store::phase` recorded it. Its name is its side and the
/// phase: `client.<phase>`, `known.<phase>` (the hub's known step) or `get.<phase>` (the hub's
/// get).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbePhase {
    pub name: String,
    /// The time in the phase and in no phase inside it.
    pub elapsed: Duration,
    /// How often it was entered.
    pub entered: u64,
}

/// A pull publishes nothing, so the probe's sync service renders nothing.
struct NoPublication;

impl NoPublication {
    fn refusal() -> RdyError {
        RdyError::new(
            E_INTERNAL,
            "the pull probe renders nothing",
            "report this as a bug",
        )
    }
}

impl PublishRenderer for NoPublication {
    fn capture(&self, _: &ReadState, _: &Scope) -> Result<RenderInputs, RdyError> {
        Err(NoPublication::refusal())
    }

    fn render(
        &self,
        _: &ReadState,
        _: &Scope,
        _: &str,
        _: &str,
        _: &RenderInputs,
    ) -> Result<RenderedUpload, RdyError> {
        Err(NoPublication::refusal())
    }
}

/// The error of a probe step.
fn probe_failed(what: &str, e: impl std::fmt::Display) -> String {
    format!("pull probe: {what}: {e}")
}

/// One new landing in the hub's project: a page doc in a view of its own, so that the landing
/// carries nothing the dump left pending.
fn probe_landing(source: &mut Rdy, run: usize) -> Result<(), String> {
    let name = format!("pull-probe-{run}");
    write(
        source,
        &name,
        json!([{"op": "create", "type": "doc", "fields": {"name": name, "title": name, "doc_type": "page"}}]),
    )
    .map_err(|e| probe_failed("the hub's write", e))?;
    land(source, &name).map_err(|e| probe_failed("the hub's landing", e))?;
    Ok(())
}

/// The hub serves the project `source` as it stands now; returns its canon head.
fn serve_source(hub: &Hub, source: &Rdy) -> Result<Hash, String> {
    let read = source.read();
    let tip = read
        .canon_head()
        .ok_or_else(|| probe_failed("the dump", "it holds no landing"))?;
    let repo_id = read
        .repo_id()
        .map_err(|e| probe_failed("the dump's repo id", e))?;
    hub.serve(read);
    hub.set_canon(Some(tip), Some(repo_id.to_string()));
    Ok(tip)
}

/// One timed `rdy pull` of the project at `client` through the library, as a command with no
/// daemon runs it: the transports for the hub's install, the project's open, the pull and the
/// close. Returns that time, the client's canon head before and after the pull, and the phases
/// of this thread, whose `other` is open for the whole of the time.
fn probe_pull(
    client: &Path,
    hub: &Hub,
    home: &Home,
    session: &Session,
) -> Result<(Duration, Hash, Hash, Vec<ProbePhase>), String> {
    let failed = |e: RdyError| probe_failed("the pull", e);
    let user_file = home.config();
    let install = Origin::parse(hub.origin()).map_err(failed)?;
    let _ = phase::take();
    let started = Instant::now();
    let whole = phase::enter("other");
    let setup = phase::enter("setup");
    let fence = HubConfig::load(Some(client), Some(&user_file))
        .and_then(|c| c.fence(&install))
        .map_err(failed)?;
    let api = HttpHubTransport::new(fence.clone()).map_err(failed)?;
    let wire = HttpSyncWire::new(HttpHubTransport::new(fence).map_err(failed)?);
    drop(setup);
    let engine = phase::time("open", || Local::open(client)).map_err(failed)?;
    let before = engine.read().canon_head();
    SyncService::new(
        client,
        &user_file,
        &api,
        &SystemHubClock,
        &wire,
        &NoPublication,
    )
    .pull(&engine, session, PullRequest::default())
    .map_err(failed)?;
    let after = engine.read().canon_head();
    phase::time("close", || engine.close()).map_err(failed)?;
    drop(whole);
    let total = started.elapsed();
    let mut phases = Vec::new();
    add_phases(&mut phases, "client", phase::take());
    match (before, after) {
        (Some(before), Some(after)) => Ok((total, before, after, phases)),
        _ => Err(probe_failed("the pull", "the client has no canon")),
    }
}

/// The pull probe: loads `dump`, the full dump of a project, into a scratch project that a
/// perf-mode loopback hub serves; clones it by URL into a second one; then, `runs` times, does
/// what `mode` says to the hub's project and times one pull of the clone ([`PullProbeRun`]). The
/// `pull_probe` example, the perf tier's pull rows and their test share it. It only reads
/// `dump`: everything it writes is in scratch directories that go when it returns, and every
/// request goes to the loopback hub. A pull that does not leave the clone's canon at the hub's
/// is an error, and so is the dump of a holder store, which holds no canon to serve.
pub fn pull_probe_run(
    dump: &Path,
    runs: usize,
    mode: PullProbeMode,
) -> Result<Vec<PullProbeRun>, String> {
    pull_probe_run_with(dump, runs, mode, false)
}

/// [`pull_probe_run`] on a hub that keeps each client's pull cursor when `cursors` says so
/// ([`Hub::keep_cursors`]): from the clone on, each pull with a base is prepared once with the
/// cursor of the client's last complete pull. With `cursors` false it is [`pull_probe_run`], the
/// full-walk baseline. The `pull_probe` example takes it with `--walk cursor` or `--walk full`.
pub fn pull_probe_run_with(
    dump: &Path,
    runs: usize,
    mode: PullProbeMode,
    cursors: bool,
) -> Result<Vec<PullProbeRun>, String> {
    let scratch = tempfile::tempdir().map_err(|e| probe_failed("a scratch directory", e))?;
    let source_dir = scratch.path().join("hub");
    rdy_engine::load::load(dump, &source_dir).map_err(|e| probe_failed("the dump's load", e))?;
    let mut source =
        Rdy::open(&source_dir).map_err(|e| probe_failed("the open of the dump's project", e))?;
    let hub = Hub::start_with(Capture::Perf);
    if cursors {
        hub.keep_cursors();
    }
    let mut tip = serve_source(&hub, &source)?;
    let home = Home::new(&hub);
    home.signed_in(hub.origin());
    let session = approver();
    let client = scratch.path().join("client");
    let url = format!("{}{REMOTE_PATH}", hub.origin());
    let cloned = rdy_engine::clone::clone_url_with_progress(
        &session,
        &url,
        &client,
        &home.config(),
        &mut |_| {},
    )
    .map_err(|e| probe_failed("the clone", e))?;
    if cloned.history_pending() {
        return Err(probe_failed("the clone", "its history is incomplete"));
    }
    // the clone's requests are not a pull's
    hub.keep_asked_keys();
    hub.take_perf()?;

    let mut out = Vec::with_capacity(runs);
    for run in 1..=runs {
        if mode == PullProbeMode::OneLanding {
            probe_landing(&mut source, run)?;
            tip = serve_source(&hub, &source)?;
        }
        // the pull's phases, the client's and the hub's: recorded for the pull alone
        let recording = phase::record();
        let (total, canon_before, canon_after, mut phases) =
            probe_pull(&client, &hub, &home, &session)?;
        drop(recording);
        if canon_after != tip {
            return Err(probe_failed(
                "the pull",
                "the client's canon is not the hub's",
            ));
        }
        let (stats, fetched) = hub.take_perf()?;
        phases.extend(stats.phases);
        out.push(PullProbeRun {
            total,
            requests: stats.entries,
            canon_before,
            canon_after,
            fetched,
            phases,
            known_walk_reads: stats.known_walk_reads,
            get_walk_reads: stats.get_walk_reads,
            cursor_walks: stats.cursor_walks,
        });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// r6704: the fixture hub gives the pull cursor and the client keeps it. On the second
    /// one-landing pull of the probe, the client sends the cursor of its last complete pull, the
    /// hub's known step takes it and its gets read that pull's one selection: their history
    /// walks read fewer records than the hub that walks in full, and the client fetches as many
    /// records.
    #[test]
    fn r6704_a_hub_cursor_reads_fewer_walk_records_on_the_second_pull() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir(&project).unwrap();
        let mut r = Rdy::init(&project, "rdy-standard").unwrap();
        land_doc(&mut r, "a");
        land_doc(&mut r, "b");
        land_doc(&mut r, "c");
        let dump = dir.path().join("p.rdydump");
        r.read().dump(&dump).unwrap();
        r.close().unwrap();

        let full = pull_probe_run_with(&dump, 2, PullProbeMode::OneLanding, false).unwrap();
        let cursor = pull_probe_run_with(&dump, 2, PullProbeMode::OneLanding, true).unwrap();
        let (f, c) = (&full[1], &cursor[1]);
        assert_eq!(f.cursor_walks, 0, "{f:?}");
        assert!(c.cursor_walks >= 1, "{c:?}");
        assert_eq!(c.fetched.len(), f.fetched.len(), "{c:?}\n{f:?}");
        assert!(
            c.known_walk_reads < f.known_walk_reads,
            "known: cursor {} full {}",
            c.known_walk_reads,
            f.known_walk_reads
        );
        assert!(
            c.get_walk_reads < f.get_walk_reads,
            "get: cursor {} full {}",
            c.get_walk_reads,
            f.get_walk_reads
        );
    }

    /// The status and JSON body of a reply the hub made.
    fn parts(reply: &[u8]) -> (u16, Value) {
        let at = find(reply, b"\r\n\r\n").expect("a head") + 4;
        (
            status_of(reply),
            serde_json::from_slice(&reply[at..]).unwrap_or(Value::Null),
        )
    }

    /// A known pull form request of canon `root` above `base`, with `cursor` as given.
    fn known_req(root: Hash, base: Option<Hash>, cursor: Value) -> Req {
        let mut body = json!({
            "after": null,
            "base": base.map(|b| key_json(LANDING, &b.to_string())),
            "purpose": "canon_history",
            "root": key_json(LANDING, &root.to_string()),
        });
        if !cursor.is_null() {
            body["cursor"] = cursor;
        }
        Req {
            method: "POST".into(),
            path: format!("{SYNC_BASE}/known"),
            query: BTreeMap::new(),
            headers: vec![],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    /// r6805 (D-5Y276, rdyhub-design D-F1GAV): the fixture hub speaks the client-held cursor.
    /// Through the probe's real client, each pull after the clone's first one sends the cursor
    /// its last complete pull kept, and fetches as many records as the hub that walks in full;
    /// the first pull after the clone sends none (a clone keeps none). At the hub: every page
    /// gives the 124-character cursor of its snapshot, a well-encoded cursor it cannot trust
    /// gives the full walk's keys, and a cursor that is not base64url with no padding of at most
    /// 1,024 characters is `E_HUB_BAD_INPUT`, on a hub that gives cursors or not.
    #[test]
    fn r6805_the_hub_cursor_is_held_by_the_client() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir(&project).unwrap();
        let mut r = Rdy::init(&project, "rdy-standard").unwrap();
        let a = land_doc(&mut r, "a");
        land_doc(&mut r, "b");
        let c = land_doc(&mut r, "c");
        let dump = dir.path().join("p.rdydump");
        r.read().dump(&dump).unwrap();

        let full = pull_probe_run_with(&dump, 3, PullProbeMode::OneLanding, false).unwrap();
        let cursor = pull_probe_run_with(&dump, 3, PullProbeMode::OneLanding, true).unwrap();
        for (i, (f, c)) in full.iter().zip(&cursor).enumerate() {
            assert_eq!(f.cursor_walks, 0, "run {i}: {f:?}");
            let kinds = |run: &PullProbeRun| {
                let mut k: Vec<u8> = run.fetched.iter().map(|k| k.kind).collect();
                k.sort();
                k
            };
            assert_eq!(kinds(c), kinds(f), "run {i}: the full walk's batch");
            if i == 0 {
                assert_eq!(c.cursor_walks, 0, "the clone kept no cursor");
            } else {
                assert!(c.cursor_walks >= 1, "run {i}: {c:?}");
            }
        }

        // at the hub
        let read = r.read();
        for gives in [true, false] {
            let hub = Hub::start_with(Capture::Perf);
            if gives {
                hub.keep_cursors();
            }
            hub.serve(Arc::clone(&read));
            let ask = |cursor: Value| {
                parts(&answer(&known_req(c, Some(a), cursor), &hub.shared).unwrap())
            };
            let (status, plain) = ask(Value::Null);
            assert_eq!(status, 200);
            let given = plain["cursor"].as_str().map(str::to_string);
            assert_eq!(given.as_ref().map(String::len), gives.then_some(124));
            let untrusted = rdy_engine::hub_cursor::encode_cursor(&[3u8; 93]);
            let (status, body) = ask(json!(untrusted));
            assert_eq!(status, 200);
            assert_eq!(
                body["keys"], plain["keys"],
                "an untrusted cursor walks in full"
            );
            if let Some(g) = &given {
                // the hub's own cursor of the same snapshot: nothing new above it
                let (status, body) = ask(json!(g));
                assert_eq!((status, body["cursor"].as_str()), (200, Some(g.as_str())));
            }
            for bad in [
                json!("AAE="),
                json!("AA+/"),
                json!(""),
                json!("A".repeat(1025)),
                json!(7),
            ] {
                let (status, body) = ask(bad.clone());
                assert_eq!(
                    (status, body["code"].as_str()),
                    (400, Some("E_HUB_BAD_INPUT")),
                    "{bad}"
                );
            }
            hub.finish();
        }
        r.close().unwrap();
    }
}
