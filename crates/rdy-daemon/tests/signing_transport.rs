//! sig5: a signing request goes to the process at the other end of the request's own
//! connection (D-QVH4N), over that connection, while the writer goes on (D-1Z951).

mod common;

use common::short_tempdir;
use rdy_daemon::signing_transport::{
    CALLBACK_MARK, CallerLink, CallerSigner, HostMcp, InterruptSource, MAX_CALLBACK_LINE_BYTES,
    RemoteAgent, Stop, host_mcp, never_interrupted, read_reply,
};
use rdy_daemon::*;
use rdy_engine::engine::{Engine, write_typed};
use rdy_engine::signing_crypto::{AgentIdentity, CallCancel, SigningAgent};
use rdy_engine::{E_NO_AGENT, NoAgentCause, Rdy, RdyError, Session, WriteRequest, no_agent};
use rdy_model::Role;
use serde_json::{Value, json};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, ready};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
    ReadBuf,
};
use tokio::sync::{mpsc, oneshot};

// ---- keys, payloads and the wire ----

fn string(b: &[u8]) -> Vec<u8> {
    let mut v = u32::try_from(b.len()).unwrap().to_be_bytes().to_vec();
    v.extend_from_slice(b);
    v
}

/// An Ed25519 public-key blob whose key bytes are all `n`.
fn key(n: u8) -> Vec<u8> {
    [string(b"ssh-ed25519"), string(&[n; 32])].concat()
}

/// SSHSIG signed data of an approval, as rdy asks an agent to sign it.
fn signed_data() -> Vec<u8> {
    [
        b"SSHSIG".to_vec(),
        string(b"rdy-approval-v1"),
        string(b""),
        string(b"sha512"),
        string(&[9; 64]),
    ]
    .concat()
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// What a fake agent signs `key`'s requests with.
fn fake_signature(key: &[u8]) -> Vec<u8> {
    [b"sig:".as_slice(), key].concat()
}

fn no_agent_text(cause: NoAgentCause) -> String {
    format!("the SSH agent could not sign: {cause}")
}

// ---- a fake caller agent with explicit signals ----

#[derive(Default)]
struct Gate {
    /// Releases not yet taken: a call takes one and answers.
    released: usize,
    /// Lets a lingering call end after its cancel.
    cleanup: bool,
}

/// A caller's agent holding `keys`. Each call is bound to its cancel: one that came first ends
/// the call before it reaches the agent. A gated one reports each call on `ready` and waits for
/// a release or its cancel; it never waits on a clock.
#[derive(Default)]
struct Fake {
    keys: Vec<Vec<u8>>,
    gated: bool,
    /// A cancelled call ends only once `cleanup` is called.
    linger: bool,
    gate: Arc<(Mutex<Gate>, Condvar)>,
    ready: Mutex<Option<std_mpsc::Sender<()>>>,
    /// Calls that reached the agent.
    calls: AtomicUsize,
    active: AtomicUsize,
    /// Calls the agent saw cancelled while it waited.
    cancels: AtomicUsize,
}

impl Fake {
    fn open(keys: Vec<Vec<u8>>) -> Arc<Fake> {
        Arc::new(Fake {
            keys,
            ..Fake::default()
        })
    }

    fn gated(keys: Vec<Vec<u8>>) -> (Arc<Fake>, std_mpsc::Receiver<()>) {
        let (tx, rx) = std_mpsc::channel();
        let fake = Fake {
            keys,
            gated: true,
            ready: Mutex::new(Some(tx)),
            ..Fake::default()
        };
        (Arc::new(fake), rx)
    }

    fn lingering(keys: Vec<Vec<u8>>) -> (Arc<Fake>, std_mpsc::Receiver<()>) {
        let (fake, rx) = Fake::gated(keys);
        let mut fake = Arc::into_inner(fake).unwrap();
        fake.linger = true;
        (Arc::new(fake), rx)
    }

    fn release(&self) {
        let (m, cv) = &*self.gate;
        m.lock().unwrap().released += 1;
        cv.notify_all();
    }

    fn cleanup(&self) {
        let (m, cv) = &*self.gate;
        m.lock().unwrap().cleanup = true;
        cv.notify_all();
    }

    fn wait(&self, cancel: &CallCancel) -> Result<(), RdyError> {
        let gate = Arc::clone(&self.gate);
        let Some(hook) = cancel.on_cancel(Box::new(move || {
            let (m, cv) = &*gate;
            let _g = m.lock().unwrap();
            cv.notify_all();
        })) else {
            // cancelled before the call started: the agent is never asked
            return Err(no_agent(NoAgentCause::Cancelled));
        };
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.active.fetch_add(1, Ordering::SeqCst);
        let out = self.gate_through(cancel);
        self.active.fetch_sub(1, Ordering::SeqCst);
        cancel.forget(hook);
        out
    }

    fn gate_through(&self, cancel: &CallCancel) -> Result<(), RdyError> {
        if !self.gated {
            return Ok(());
        }
        if let Some(tx) = &*self.ready.lock().unwrap() {
            let _ = tx.send(());
        }
        let (m, cv) = &*self.gate;
        let mut g = m.lock().unwrap();
        loop {
            if cancel.is_cancelled() {
                self.cancels.fetch_add(1, Ordering::SeqCst);
                while self.linger && !g.cleanup {
                    g = cv.wait(g).unwrap();
                }
                return Err(no_agent(NoAgentCause::Cancelled));
            }
            if g.released > 0 {
                g.released -= 1;
                return Ok(());
            }
            g = cv.wait(g).unwrap();
        }
    }
}

impl CallerSigner for Fake {
    fn identities_until(&self, cancel: &CallCancel) -> Result<Vec<AgentIdentity>, RdyError> {
        self.wait(cancel)?;
        Ok(self
            .keys
            .iter()
            .map(|k| AgentIdentity {
                public_key: k.clone(),
            })
            .collect())
    }

    fn sign_until(
        &self,
        public_key: &[u8],
        _payload: &[u8],
        cancel: &CallCancel,
    ) -> Result<Vec<u8>, RdyError> {
        self.wait(cancel)?;
        Ok(fake_signature(public_key))
    }
}

impl SigningAgent for Fake {
    fn identities(&self) -> Result<Vec<AgentIdentity>, RdyError> {
        self.identities_until(&CallCancel::new())
    }

    fn sign(&self, public_key: &[u8], payload: &[u8]) -> Result<Vec<u8>, RdyError> {
        self.sign_until(public_key, payload, &CallCancel::new())
    }
}

/// A fresh cancel for whatever request a callback names, as a ctl caller has.
fn fresh() -> impl FnOnce(&Value) -> Option<Arc<CallCancel>> {
    |_| Some(Arc::new(CallCancel::new()))
}

/// Waits on a std receiver without blocking the runtime.
async fn recv(rx: &mut std_mpsc::Receiver<()>) {
    tokio::task::block_in_place(|| rx.recv().unwrap());
}

// ---- a host handler that signs through each request's agent ----

#[derive(Default)]
struct Signer {
    engine: Option<Arc<dyn Engine>>,
    signs: AtomicUsize,
    /// Each agent result, as the handler saw it.
    results: Mutex<Option<mpsc::UnboundedSender<Result<Value, RdyError>>>>,
}

impl Signer {
    fn with_results() -> (
        Arc<Signer>,
        mpsc::UnboundedReceiver<Result<Value, RdyError>>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let s = Signer {
            results: Mutex::new(Some(tx)),
            ..Signer::default()
        };
        (Arc::new(s), rx)
    }

    fn report(&self, r: Result<Value, RdyError>) -> Result<Value, ErrorReply> {
        if let Some(tx) = &*self.results.lock().unwrap() {
            let _ = tx.send(r.clone());
        }
        r.map_err(ErrorReply::from)
    }
}

impl Handler for Signer {
    fn ctl(
        &self,
        _s: &SessionInfo,
        r: CtlRequest,
        agent: Arc<dyn SigningAgent>,
    ) -> Result<Value, ErrorReply> {
        match r.op.as_str() {
            "identities" => {
                let keys = agent
                    .identities()
                    .map(|ids| json!(ids.iter().map(|i| hex(&i.public_key)).collect::<Vec<_>>()));
                self.report(keys)
            }
            "sign" => {
                self.signs.fetch_add(1, Ordering::SeqCst);
                let n = u8::try_from(r.args["key"].as_u64().unwrap_or(1)).unwrap();
                let sig = agent
                    .sign(&key(n), &signed_data())
                    .map(|s| json!({"signature": hex(&s)}));
                self.report(sig)
            }
            "big" => {
                let keys = agent.identities().map_err(ErrorReply::from)?;
                let size = usize::try_from(r.args["size"].as_u64().unwrap()).unwrap();
                Ok(json!({"keys": keys.len(), "big": "x".repeat(size)}))
            }
            "write" => {
                let e = self.engine.as_ref().expect("an engine");
                write_typed(&**e, |r| {
                    let ops = serde_json::from_value(json!([{"op": "create", "type": "doc", "id": "$d", "fields": {"name": "w", "title": "W", "doc_type": "page"}}])).unwrap();
                    let s = Session::human("human:t".into(), Role::Writer).unwrap();
                    r.write(&s, WriteRequest { view: "work".into(), ops, justification: None, message: String::new() })
                })
                .map_err(ErrorReply::from)
            }
            other => Err(ErrorReply::new(
                E_BAD_INPUT,
                format!("unknown op {other:?}"),
                "use sign",
            )),
        }
    }
}

// ---- a daemon, and its clients ----

struct Up {
    dir: tempfile::TempDir,
    run: RunDir,
    handle: DaemonHandle,
}

impl Drop for Up {
    fn drop(&mut self) {
        self.handle.stop();
    }
}

async fn daemon_in(dir: tempfile::TempDir, handler: Arc<dyn Handler>) -> Up {
    let run = RunDir::of_project(dir.path());
    let mut d = Daemon::new(DaemonConfig::new(run.clone(), "1".into()), handler);
    d.bind().await.expect("bind");
    let handle = d.handle();
    d.readiness().ready();
    tokio::spawn(d.run());
    Up { dir, run, handle }
}

async fn daemon(handler: Arc<dyn Handler>) -> Up {
    daemon_in(short_tempdir(), handler).await
}

/// A ctl client of `up`, with no agent.
async fn bare_client(up: &Up) -> Client {
    let hello = Hello {
        mcp_tools: None,
        rdy: PROTO_VERSION,
        version: "1".into(),
        build: rdy_daemon::BUILD.to_string(),
        proto: Proto::Ctl,
        cwd: up.dir.path().to_path_buf(),
        project: up.run.project_id().unwrap(),
    };
    match connect(&up.run, &hello).await {
        Attempt::Ready(c) => c.with_interrupt(never_interrupted()),
        other => panic!("not ready: {other:?}"),
    }
}

/// A ctl client of `up` whose own agent is `agent`.
async fn client(up: &Up, agent: Arc<dyn CallerSigner>) -> Client {
    bare_client(up).await.with_agent(agent)
}

fn assert_no_agent(r: &Result<Value, ErrorReply>, cause: NoAgentCause) {
    let e = r.as_ref().expect_err("an E_NO_AGENT error");
    assert_eq!(e.code, E_NO_AGENT, "{e:?}");
    assert_eq!(e.message, no_agent_text(cause));
}

fn assert_cause(r: &Result<Value, RdyError>, cause: NoAgentCause) {
    let e = r.as_ref().expect_err("an E_NO_AGENT error");
    assert_eq!(e.code, E_NO_AGENT, "{e:?}");
    assert_eq!(e.message, no_agent_text(cause));
}

// ---- an in-memory ctl connection ----

fn info() -> DaemonInfo {
    DaemonInfo {
        pid: std::process::id(),
        version: "t".into(),
        build: BUILD.into(),
        started_at: std::time::Instant::now(),
        sessions: Sessions::default(),
        connections: Arc::new(AtomicUsize::new(1)),
        stop: Arc::new(tokio::sync::watch::channel(false).0),
    }
}

fn served(
    handler: Arc<dyn Handler>,
) -> (
    BufReader<DuplexStream>,
    tokio::task::JoinHandle<std::io::Result<()>>,
) {
    let i = info();
    let (client, server) = tokio::io::duplex(1 << 20);
    let session = i.sessions.insert(
        Proto::Ctl,
        "t".into(),
        BUILD.into(),
        "/".into(),
        sys::own_account().unwrap(),
    );
    let (r, w) = tokio::io::split(server);
    (
        BufReader::new(client),
        tokio::spawn(serve_ctl(r, w, session, handler, i)),
    )
}

async fn send(c: &mut BufReader<DuplexStream>, line: &[u8]) {
    c.get_mut().write_all(line).await.unwrap();
    c.get_mut().flush().await.unwrap();
}

async fn line(c: &mut BufReader<DuplexStream>) -> Vec<u8> {
    let mut out = Vec::new();
    c.read_until(b'\n', &mut out).await.unwrap();
    out
}

/// The next line, which must be a callback request; its JSON.
async fn callback(c: &mut BufReader<DuplexStream>) -> Value {
    let l = line(c).await;
    assert_eq!(
        l.first(),
        Some(&CALLBACK_MARK),
        "{:?}",
        String::from_utf8_lossy(&l)
    );
    serde_json::from_slice(&l[1..]).unwrap()
}

/// The next line, which must be an ordinary ctl reply; its JSON.
async fn reply(c: &mut BufReader<DuplexStream>) -> Value {
    let l = line(c).await;
    assert_ne!(
        l.first(),
        Some(&CALLBACK_MARK),
        "{:?}",
        String::from_utf8_lossy(&l)
    );
    serde_json::from_slice(&l).unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&l)))
}

fn cb(json: &str) -> Vec<u8> {
    let mut v = vec![CALLBACK_MARK];
    v.extend_from_slice(json.as_bytes());
    v.push(b'\n');
    v
}

fn assert_reply_cause(v: &Value, cause: NoAgentCause) {
    assert_eq!(v["error"]["code"], E_NO_AGENT, "{v}");
    assert_eq!(v["error"]["message"], no_agent_text(cause), "{v}");
}

// ---- an in-memory MCP connection: the proxy, the host pump and a fake service ----

struct Mcp {
    /// The MCP client's stdin.
    input: DuplexStream,
    /// The MCP client's stdout.
    output: BufReader<DuplexStream>,
    /// Every line the service read, in order.
    seen: mpsc::UnboundedReceiver<String>,
    /// Each sign result the service saw.
    results: mpsc::UnboundedReceiver<Result<Vec<u8>, RdyError>>,
    proxy: tokio::task::JoinHandle<i32>,
}

fn notification(id: &Value, at: &str) -> String {
    json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"id": id, "at": at}})
        .to_string()
        + "\n"
}

/// A fake MCP service on the host's side: each `tools/call` writes a notification, signs with
/// the connection's agent, writes another notification, then answers with the signature and
/// `big` bytes of padding. A reader task records every line as it arrives.
fn fake_service(
    host: HostMcp,
    big: usize,
) -> (
    mpsc::UnboundedReceiver<String>,
    mpsc::UnboundedReceiver<Result<Vec<u8>, RdyError>>,
) {
    let HostMcp {
        stream,
        agent,
        pump,
    } = host;
    tokio::spawn(pump);
    let (seen_tx, seen) = mpsc::unbounded_channel();
    let (calls_tx, mut calls) = mpsc::unbounded_channel::<Value>();
    let (results_tx, results) = mpsc::unbounded_channel();
    let (r, mut w) = tokio::io::split(stream);
    tokio::spawn(async move {
        let mut r = BufReader::new(r);
        loop {
            let mut l = String::new();
            if r.read_line(&mut l).await.unwrap_or(0) == 0 {
                break;
            }
            let v: Value = serde_json::from_str(&l).unwrap_or(Value::Null);
            let _ = seen_tx.send(l);
            if v["method"] == "tools/call" {
                let _ = calls_tx.send(v);
            }
        }
    });
    tokio::spawn(async move {
        while let Some(call) = calls.recv().await {
            let id = call["id"].clone();
            w.write_all(notification(&id, "before").as_bytes())
                .await
                .unwrap();
            w.flush().await.unwrap();
            // the service's signer for this call names its request, as rdy's MCP server does
            let a: Arc<RemoteAgent> = agent.for_request(id.clone());
            let out = tokio::task::spawn_blocking(move || a.sign(&key(1), &signed_data()))
                .await
                .unwrap();
            let _ = results_tx.send(out.clone());
            w.write_all(notification(&id, "after").as_bytes())
                .await
                .unwrap();
            let reply = match out {
                Ok(sig) => {
                    json!({"jsonrpc": "2.0", "id": id, "result": {"signature": hex(&sig), "big": "y".repeat(big)}})
                }
                Err(e) => {
                    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32000, "message": e.message}})
                }
            };
            w.write_all((reply.to_string() + "\n").as_bytes())
                .await
                .unwrap();
            w.flush().await.unwrap();
        }
        let _ = w.shutdown().await;
    });
    (seen, results)
}

fn mcp(agent: Arc<dyn CallerSigner>, big: usize) -> Mcp {
    mcp_with_socket(agent, big, |s| s)
}

/// As [`mcp`], with the proxy's socket end wrapped by `wrap`.
fn mcp_with_socket<S>(
    agent: Arc<dyn CallerSigner>,
    big: usize,
    wrap: impl FnOnce(DuplexStream) -> S,
) -> Mcp
where
    S: AsyncRead + AsyncWrite + Send + Unpin + 'static,
{
    let (client_end, host_end) = tokio::io::duplex(1 << 16);
    let (seen, results) = fake_service(host_mcp(host_end), big);
    let (input, proxy_in) = tokio::io::duplex(1 << 16);
    let (proxy_out, output) = tokio::io::duplex(1 << 16);
    let proxy = tokio::spawn(rdy_daemon::proxy::run_proxy(
        proxy_in,
        proxy_out,
        wrap(client_end),
        agent,
    ));
    Mcp {
        input,
        output: BufReader::new(output),
        seen,
        results,
        proxy,
    }
}

fn tool_call(id: u64) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "rdy_sign", "arguments": {}}})
        .to_string()
        + "\n"
}

fn cancelled(id: u64) -> String {
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}})
        .to_string()
        + "\n"
}

async fn out_line(m: &mut Mcp) -> String {
    let mut l = Vec::new();
    m.output.read_until(b'\n', &mut l).await.unwrap();
    assert!(
        !l.contains(&CALLBACK_MARK),
        "a callback byte reached stdout"
    );
    String::from_utf8(l).unwrap()
}

/// Waits until the service has read a line that contains `needle`.
async fn service_saw(m: &mut Mcp, needle: &str) {
    loop {
        let l = m.seen.recv().await.expect("the service ended");
        if l.contains(needle) {
            return;
        }
    }
}

// ---- the tests ----

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_two_callers_use_two_agents_not_the_daemon_agent() {
    // The daemon has no agent of its own: its handler signs only through the per-connection
    // agent, which is each caller's.
    let up = daemon(Arc::new(Signer::default())).await;
    let (a, mut a_ready) = Fake::gated(vec![key(1)]);
    let (b, mut b_ready) = Fake::gated(vec![key(2), key(3)]);
    let mut ca = client(&up, a.clone()).await;
    let mut cb = client(&up, b.clone()).await;
    let ta = tokio::spawn(async move {
        let r = ca.ctl("identities", json!({})).await;
        (ca, r)
    });
    let tb = tokio::spawn(async move {
        let r = cb.ctl("identities", json!({})).await;
        (cb, r)
    });
    // both callers are asked at the same time, each by its own connection
    recv(&mut a_ready).await;
    recv(&mut b_ready).await;
    b.release();
    let (mut cb, rb) = tb.await.unwrap();
    a.release();
    let (mut ca, ra) = ta.await.unwrap();
    assert_eq!(ra.unwrap(), json!([hex(&key(1))]));
    assert_eq!(rb.unwrap(), json!([hex(&key(2)), hex(&key(3))]));

    // each sign goes to the agent of the connection that asked
    a.release();
    b.release();
    let (sa, sb) = tokio::join!(
        ca.ctl("sign", json!({"key": 1})),
        cb.ctl("sign", json!({"key": 2}))
    );
    assert_eq!(sa.unwrap()["signature"], hex(&fake_signature(&key(1))));
    assert_eq!(sb.unwrap()["signature"], hex(&fake_signature(&key(2))));
    assert_eq!(a.calls.load(Ordering::SeqCst), 2);
    assert_eq!(b.calls.load(Ordering::SeqCst), 2);

    // a caller without an agent is told so; nothing falls back to another agent
    let mut none = bare_client(&up).await;
    assert_no_agent(
        &none.ctl("identities", json!({})).await,
        NoAgentCause::Unset,
    );
    assert_eq!(
        a.calls.load(Ordering::SeqCst) + b.calls.load(Ordering::SeqCst),
        4
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_callbacks_are_invisible_to_mcp_and_ctl_clients() {
    // MCP: three pipelined calls; each answers with two notifications and a 2 MiB reply, and
    // signs between them. The client sees exactly the service's lines, in order.
    let big = 2 << 20;
    let mut m = mcp(Fake::open(vec![key(1)]), big);
    let calls: String = (1..=3).map(tool_call).collect();
    m.input.write_all(calls.as_bytes()).await.unwrap();
    for id in 1..=3u64 {
        let id = json!(id);
        assert_eq!(out_line(&mut m).await, notification(&id, "before"));
        assert_eq!(out_line(&mut m).await, notification(&id, "after"));
        let reply: Value = serde_json::from_str(&out_line(&mut m).await).unwrap();
        assert_eq!(reply["id"], id);
        assert_eq!(reply["result"]["signature"], hex(&fake_signature(&key(1))));
        assert_eq!(reply["result"]["big"].as_str().unwrap().len(), big);
    }
    // the service read the three calls and nothing else: the callback replies were taken out
    for id in 1..=3 {
        assert_eq!(m.seen.recv().await.unwrap(), tool_call(id));
    }
    drop(m.input);
    assert_eq!(m.proxy.await.unwrap(), 0);
    assert!(
        m.seen.try_recv().is_err(),
        "the service read a callback line"
    );

    // ctl: three pipelined requests that each ask the agent and answer 3 MiB, and a built-in
    let (mut c, _h) = served(Arc::new(Signer::default()));
    let size = 3 << 20;
    let mut pipelined = String::new();
    for id in 1..=3 {
        pipelined += &(json!({"id": id, "op": "big", "args": {"size": size}}).to_string() + "\n");
    }
    pipelined += &(json!({"id": 4, "op": "ping"}).to_string() + "\n");
    send(&mut c, pipelined.as_bytes()).await;
    let mut link = CallerLink::new(Some(Fake::open(vec![key(1), key(2)])), never_interrupted());
    for id in 1..=3 {
        let l = read_reply(&mut link, &mut c)
            .await
            .unwrap()
            .expect("a reply");
        let v: Value = serde_json::from_slice(&l).unwrap();
        assert_eq!(v["id"], id, "replies keep request order");
        assert_eq!(v["ok"]["keys"], 2);
        assert_eq!(v["ok"]["big"].as_str().unwrap().len(), size);
    }
    let l = read_reply(&mut link, &mut c)
        .await
        .unwrap()
        .expect("a reply");
    let v: Value = serde_json::from_slice(&l).unwrap();
    assert_eq!(v["id"], 4);
    assert!(v["ok"]["pid"].is_number(), "{v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_waiting_for_an_agent_leaves_the_writer_available() {
    let dir = short_tempdir();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    let shared = Shared::new(common::open_for_bind(dir.path()));
    let signer = Signer {
        engine: Some(shared.engine()),
        ..Signer::default()
    };
    let up = daemon_in(dir, Arc::new(signer)).await;
    let (a, mut a_ready) = Fake::gated(vec![key(1)]);
    let mut waiting = client(&up, a.clone()).await;
    let signing = tokio::spawn(async move { waiting.ctl("sign", json!({"key": 1})).await });
    // the caller's agent waits (a person has not touched the key yet)
    recv(&mut a_ready).await;
    // another connection writes, and its write lands before the agent answers
    let mut writer = bare_client(&up).await;
    let wrote = writer
        .ctl("write", json!({}))
        .await
        .expect("the write lands");
    assert!(wrote.is_object(), "{wrote}");
    assert_eq!(a.active.load(Ordering::SeqCst), 1, "the agent still waits");
    a.release();
    let signed = signing.await.unwrap().unwrap();
    assert_eq!(signed["signature"], hex(&fake_signature(&key(1))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_disconnect_and_cancel_release_the_signer() {
    // 1. The caller's socket closes while the host waits for its callback reply.
    let (signer, mut results) = Signer::with_results();
    let (mut c, served_task) = served(signer.clone());
    send(&mut c, br#"{"id":1,"op":"sign","args":{"key":1}}"#).await;
    send(&mut c, b"\n").await;
    let ask = callback(&mut c).await;
    assert_eq!(ask["op"], "sign");
    drop(c);
    assert_cause(
        &results.recv().await.unwrap(),
        NoAgentCause::ConnectionFailed,
    );
    let _ = served_task.await.unwrap();
    assert_eq!(
        signer.signs.load(Ordering::SeqCst),
        1,
        "the write is not retried"
    );

    // 2. The host goes away while the caller's agent waits: the caller cancels its agent and
    // its worker ends.
    let (host, caller) = tokio::io::duplex(1 << 16);
    let (fake, mut ready) = Fake::gated(vec![key(1)]);
    let mut link = CallerLink::new(Some(fake.clone()), never_interrupted());
    let mut caller = BufReader::new(caller);
    let mut host = host;
    host.write_all(&cb(r#"{"id":1,"request":1,"op":"identities"}"#))
        .await
        .unwrap();
    let reading = tokio::spawn(async move { read_reply(&mut link, &mut caller).await });
    recv(&mut ready).await;
    drop(host);
    let out = reading.await.unwrap();
    assert!(
        !matches!(out, Ok(Some(_))),
        "no reply from a gone host: {out:?}"
    );
    assert_eq!(fake.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker remains"
    );

    // 3. MCP: a cancel of another request leaves the signer waiting; a cancel of the active
    // request ends it.
    let (fake, mut ready) = Fake::gated(vec![key(1)]);
    let mut m = mcp(fake.clone(), 0);
    m.input.write_all(tool_call(7).as_bytes()).await.unwrap();
    recv(&mut ready).await;
    m.input.write_all(cancelled(99).as_bytes()).await.unwrap();
    service_saw(&mut m, "notifications/cancelled").await;
    assert_eq!(
        fake.cancels.load(Ordering::SeqCst),
        0,
        "request 99 is not the active one"
    );
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        1,
        "the signer still waits"
    );
    fake.release();
    assert_eq!(
        m.results.recv().await.unwrap().unwrap(),
        fake_signature(&key(1))
    );
    assert_eq!(out_line(&mut m).await, notification(&json!(7), "before"));
    assert_eq!(out_line(&mut m).await, notification(&json!(7), "after"));
    let v: Value = serde_json::from_str(&out_line(&mut m).await).unwrap();
    assert_eq!(v["id"], 7);
    assert_eq!(v["result"]["signature"], hex(&fake_signature(&key(1))));

    m.input.write_all(tool_call(8).as_bytes()).await.unwrap();
    recv(&mut ready).await;
    m.input.write_all(cancelled(8).as_bytes()).await.unwrap();
    assert_cause(
        &m.results.recv().await.unwrap().map(|_| Value::Null),
        NoAgentCause::Cancelled,
    );
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker remains"
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2, "nothing is retried");
}

/// The caller's interrupt while its agent waits cancels the request and ends the worker. `deliver`
/// makes the interrupt once the agent waits; `inject` is the interrupt source the client uses, or
/// `None` for the caller's own (the platform's handler).
async fn interrupt_cancels_a_waiting_request(
    inject: Option<InterruptSource>,
    deliver: impl FnOnce(),
) {
    let (signer, mut results) = Signer::with_results();
    let up = daemon(signer.clone()).await;
    let (fake, mut ready) = Fake::gated(vec![key(1)]);
    let hello = Hello {
        mcp_tools: None,
        rdy: PROTO_VERSION,
        version: "1".into(),
        build: rdy_daemon::BUILD.to_string(),
        proto: Proto::Ctl,
        cwd: up.dir.path().to_path_buf(),
        project: up.run.project_id().unwrap(),
    };
    let Attempt::Ready(c) = connect(&up.run, &hello).await else {
        panic!("not ready")
    };
    let mut c = c.with_agent(fake.clone());
    if let Some(source) = inject {
        c = c.with_interrupt(source);
    }
    let signing = tokio::spawn(async move { c.ctl("sign", json!({"key": 1})).await });
    recv(&mut ready).await;
    deliver();
    assert_no_agent(&signing.await.unwrap(), NoAgentCause::Cancelled);
    assert_cause(&results.recv().await.unwrap(), NoAgentCause::Cancelled);
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker remains"
    );
    assert_eq!(
        signer.signs.load(Ordering::SeqCst),
        1,
        "the write is not retried"
    );
}

/// The Windows counterpart of the Unix `SIGINT` case below runs the real Ctrl-C and Ctrl-Break in
/// the daemon's `sys::catch_interrupt` tests. Here the interrupt comes through the client's
/// interrupt source, on every platform.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_an_interrupt_cancels_a_request_while_the_callers_agent_waits() {
    let (fire, _) = tokio::sync::watch::channel(0u64);
    let (source, armed) = armed_interrupt(&fire);
    interrupt_cancels_a_waiting_request(Some(source), || {
        armed.recv().unwrap();
        fire.send_replace(1);
    })
    .await;
}

/// A real `SIGINT` to this process, caught by the caller's own handler (no injected interrupt).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_unix_sigint_cancels_a_request_while_the_callers_agent_waits() {
    interrupt_cancels_a_waiting_request(None, || {
        let status = std::process::Command::new("kill")
            .args(["-INT", &std::process::id().to_string()])
            .status()
            .unwrap();
        assert!(status.success());
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_callback_ids_and_bounds_are_connection_local() {
    let ask = br#"{"id":1,"op":"identities","args":{}}
"#;
    let ask2 = br#"{"id":2,"op":"identities","args":{}}
"#;
    // the request is exact, and a good reply is taken
    let (mut c, _h) = served(Arc::new(Signer::default()));
    send(&mut c, ask).await;
    let l = line(&mut c).await;
    assert_eq!(l, cb(r#"{"id":1,"request":1,"op":"identities"}"#));
    send(
        &mut c,
        &cb(&format!(
            r#"{{"id":1,"request":1,"ok":{{"keys":["{}"]}}}}"#,
            hex(&key(4))
        )),
    )
    .await;
    assert_eq!(reply(&mut c).await["ok"], json!([hex(&key(4))]));
    // a repeated id closes the channel: the next ask fails without a callback
    send(&mut c, &cb(r#"{"id":1,"request":1,"ok":{"keys":[]}}"#)).await;
    send(&mut c, ask2).await;
    assert_reply_cause(&reply(&mut c).await, NoAgentCause::InvalidReply);

    // each bad reply fails the waiting ask, and every later one, as `invalid reply`
    let bad: Vec<Vec<u8>> = vec![
        cb(r#"{"id":1,"request":1,"ok":{"keys":[]},"extra":1}"#),
        cb(r#"{"id":1,"request":1,"ok":{"keys":[],"extra":1}}"#),
        cb(r#"{"id":1,"request":1,"ok":{"keys":["0A"]}}"#),
        cb(r#"{"id":1,"request":1,"ok":{"keys":["abc"]}}"#),
        cb(r#"{"id":1,"request":1,"op":"identities"}"#),
        cb(r#"{"id":1,"request":1,"ok":{"signature":"00"}}"#),
        cb(r#"{"id":1,"request":1,"error":{"code":"E_NO_AGENT","cause":"the agent said no"}}"#),
        cb(r#"{"id":0,"request":1,"ok":{"keys":[]}}"#),
        cb(r#"{"id":2,"request":1,"ok":{"keys":[]}}"#),
        // the reply must name the request it answers
        cb(r#"{"id":1,"ok":{"keys":[]}}"#),
        cb(r#"{"id":1,"request":2,"ok":{"keys":[]}}"#),
        cb(r#"{"id":1,"request":"1","ok":{"keys":[]}}"#),
        {
            let mut over = vec![CALLBACK_MARK];
            over.extend(std::iter::repeat_n(b'x', MAX_CALLBACK_LINE_BYTES));
            over.push(b'\n');
            over
        },
    ];
    for (i, b) in bad.iter().enumerate() {
        let (mut c, _h) = served(Arc::new(Signer::default()));
        send(&mut c, ask).await;
        assert_eq!(callback(&mut c).await["id"], 1);
        send(&mut c, b).await;
        assert_reply_cause(&reply(&mut c).await, NoAgentCause::InvalidReply);
        send(&mut c, ask2).await;
        let v = reply(&mut c).await;
        assert_eq!(v["id"], 2, "case {i}");
        assert_reply_cause(&v, NoAgentCause::InvalidReply);
        // the connection itself lives
        send(&mut c, b"{\"id\":3,\"op\":\"ping\"}\n").await;
        assert!(reply(&mut c).await["ok"]["pid"].is_number(), "case {i}");
    }

    // an error reply with a closed cause is that cause, and the channel stays open
    let (mut c, _h) = served(Arc::new(Signer::default()));
    send(&mut c, ask).await;
    callback(&mut c).await;
    send(
        &mut c,
        &cb(r#"{"id":1,"request":1,"error":{"code":"E_NO_AGENT","cause":"key is not held"}}"#),
    )
    .await;
    assert_reply_cause(&reply(&mut c).await, NoAgentCause::NotHeld);
    send(&mut c, ask2).await;
    assert_eq!(callback(&mut c).await["id"], 2, "ids increase");

    // ids are the connection's own: another connection's id fails this one only
    let (mut x, _hx) = served(Arc::new(Signer::default()));
    let (mut y, _hy) = served(Arc::new(Signer::default()));
    send(&mut x, ask).await;
    callback(&mut x).await;
    send(&mut x, &cb(r#"{"id":1,"request":1,"ok":{"keys":[]}}"#)).await;
    reply(&mut x).await;
    send(&mut x, ask2).await;
    assert_eq!(callback(&mut x).await["id"], 2);
    send(&mut y, ask).await;
    assert_eq!(callback(&mut y).await["id"], 1);
    // y's id sent on x
    send(&mut x, &cb(r#"{"id":1,"request":1,"ok":{"keys":[]}}"#)).await;
    assert_reply_cause(&reply(&mut x).await, NoAgentCause::InvalidReply);
    send(&mut y, &cb(r#"{"id":1,"request":1,"ok":{"keys":[]}}"#)).await;
    assert_eq!(reply(&mut y).await["ok"], json!([]));

    // the caller's side fails closed too: a reply-shaped ask, a repeated id, a raw-sign ask
    let fake = Fake::open(vec![key(1)]);
    let mut link = CallerLink::new(Some(fake.clone()), never_interrupted());
    let never = || std::future::pending::<Stop>();
    let identities = cb(r#"{"id":1,"request":7,"op":"identities"}"#);
    let line_of = |v: Option<Vec<u8>>| String::from_utf8(v.expect("a reply")).unwrap();
    assert_eq!(
        line_of(
            link.answer(&identities[..identities.len() - 1], fresh(), never())
                .await
        ),
        format!(
            "\u{1e}{{\"id\":1,\"request\":7,\"ok\":{{\"keys\":[\"{}\"]}}}}\n",
            hex(&key(1))
        )
    );
    let raw_sign = format!(
        r#"{{"id":2,"request":7,"op":"sign","key":"{}","payload":"{}"}}"#,
        hex(&key(1)),
        hex(b"raw bytes")
    );
    assert_eq!(
        line_of(link.answer(raw_sign.as_bytes(), fresh(), never()).await),
        "\u{1e}{\"id\":2,\"request\":7,\"error\":{\"code\":\"E_NO_AGENT\",\"cause\":\"request refused\"}}\n"
    );
    let good_sign = format!(
        r#"{{"id":3,"request":"seven","op":"sign","key":"{}","payload":"{}"}}"#,
        hex(&key(1)),
        hex(&signed_data())
    );
    assert_eq!(
        line_of(link.answer(good_sign.as_bytes(), fresh(), never()).await),
        format!(
            "\u{1e}{{\"id\":3,\"request\":\"seven\",\"ok\":{{\"signature\":\"{}\"}}}}\n",
            hex(&fake_signature(&key(1)))
        )
    );
    assert_eq!(
        line_of(
            link.answer(
                br#"{"id":3,"request":7,"op":"identities"}"#,
                fresh(),
                never()
            )
            .await
        ),
        "\u{1e}{\"id\":3,\"request\":7,\"error\":{\"code\":\"E_NO_AGENT\",\"cause\":\"invalid reply\"}}\n",
        "a repeated id"
    );
    assert_eq!(
        line_of(
            link.answer(
                br#"{"id":9,"request":7,"op":"identities"}"#,
                fresh(),
                never()
            )
            .await
        ),
        "\u{1e}{\"id\":9,\"request\":7,\"error\":{\"code\":\"E_NO_AGENT\",\"cause\":\"invalid reply\"}}\n",
        "closed after a bad ask"
    );
    let mut other = CallerLink::new(Some(fake.clone()), never_interrupted());
    assert_eq!(
        line_of(
            other
                .answer(
                    br#"{"id":1,"request":7,"ok":{"keys":[]}}"#,
                    fresh(),
                    never()
                )
                .await
        ),
        "\u{1e}{\"id\":1,\"request\":null,\"error\":{\"code\":\"E_NO_AGENT\",\"cause\":\"invalid reply\"}}\n",
        "a reply sent to the caller"
    );
    assert_eq!(
        fake.calls.load(Ordering::SeqCst),
        2,
        "only the two good asks reached the agent"
    );
}

/// A fake SSH agent on the native endpoint (identities requests only): it answers each with one
/// identity, `key(5)`, and counts the requests it answered.
fn agent_endpoint() -> (common::agent::Fake, Arc<AtomicUsize>) {
    let served = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&served);
    let script: common::agent::Script = Arc::new(move |ty, body| {
        if ty != 11 || !body.is_empty() {
            return vec![];
        }
        let mut answer = vec![12u8];
        answer.extend(1u32.to_be_bytes());
        answer.extend(string(&key(5)));
        answer.extend(string(b""));
        let mut packet = u32::try_from(answer.len()).unwrap().to_be_bytes().to_vec();
        packet.extend(answer);
        count.fetch_add(1, Ordering::SeqCst);
        packet
    });
    (
        common::agent::start(common::agent::Act::Reply(script), |_| {}),
        served,
    )
}

/// Runs this test again in a child process, in `mode`, with `env` (SSH_AUTH_SOCK removed
/// unless `env` sets it) and a home whose `.ssh` holds a private key file that must never be
/// read.
fn run_child(mode: &str, env: &[(&str, &std::path::Path)]) {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir(home.path().join(".ssh")).unwrap();
    std::fs::write(
        home.path().join(".ssh/id_ed25519"),
        "not a key, never read\n",
    )
    .unwrap();
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "sig5_direct_cli_and_stdio_receive_the_caller_agent",
    ])
    .env_remove("SSH_AUTH_SOCK")
    .env("HOME", home.path())
    .env("USERPROFILE", home.path())
    .env("RDY_SIG5_CHILD", mode)
    .stdin(std::process::Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let child = cmd.output().unwrap();
    assert!(
        child.status.success(),
        "{mode}: {}{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sig5_direct_cli_and_stdio_receive_the_caller_agent() {
    // In a child process, so the environment is the child's own: the production constructors
    // of the two no-daemon paths, the CLI's direct context and `mcp --no-daemon`'s server.
    match std::env::var("RDY_SIG5_CHILD").as_deref() {
        Ok("unset") => {
            // no SSH_AUTH_SOCK: E_NO_AGENT, even with private key files in the caller's home
            let agent = rdy_daemon::signing_transport::direct_agent();
            assert_cause(
                &agent.identities().map(|_| Value::Null),
                NoAgentCause::Unset,
            );
            assert_cause(
                &agent.sign(&key(1), &signed_data()).map(|_| Value::Null),
                NoAgentCause::Unset,
            );
            return;
        }
        Ok("agent") => {
            // the CLI's direct run: reads never ask the agent; the op's signer is the one the
            // environment names
            let dir = tempfile::tempdir().unwrap();
            let local =
                rdy_engine::engine::Local::new(Rdy::init(dir.path(), "rdy-standard").unwrap());
            let s = Session::human("human:t".into(), Role::Writer).unwrap();
            let keys =
                rdy_daemon::ops::with_direct_context(&local, &s, "human:t", dir.path(), |cx| {
                    for op in ["status", "ls", "log", "tags"] {
                        dispatch(cx, op, json!({})).unwrap_or_else(|e| panic!("{op}: {e}"));
                    }
                    cx.agent.identities()
                })
                .unwrap();
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].public_key, key(5));
            // `mcp --no-daemon`: the session's server signs through the same agent
            let dir = tempfile::tempdir().unwrap();
            drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
            let (tx, rx) = std_mpsc::channel();
            let _ = rdy_mcp::server::serve_stdio_with(
                dir.path().to_path_buf(),
                rdy_daemon::signing_transport::direct_agent(),
                move |server| {
                    let _ = tx.send(server.agent());
                },
            )
            .await;
            let agent = rx.recv().unwrap();
            let keys = tokio::task::spawn_blocking(move || agent.identities())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(keys.len(), 1);
            assert_eq!(keys[0].public_key, key(5));
            return;
        }
        _ => {}
    }
    run_child("unset", &[]);
    let (agent, served) = agent_endpoint();
    run_child("agent", &[("SSH_AUTH_SOCK", &agent.path)]);
    assert_eq!(
        served.load(Ordering::SeqCst),
        2,
        "each no-daemon path asked the configured caller agent"
    );

    // An MCP state starts with no agent: nothing falls back to private files.
    let dir = tempfile::tempdir().unwrap();
    let engine: Arc<dyn Engine> = Arc::new(rdy_engine::engine::Local::new(
        Rdy::init(dir.path(), "rdy-standard").unwrap(),
    ));
    let st = rdy_mcp::tools::McpState::new(engine);
    assert_cause(
        &st.agent.identities().map(|_| Value::Null),
        NoAgentCause::Unset,
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_stdin_eof_preserves_an_inflight_signed_request() {
    let (fake, mut ready) = Fake::gated(vec![key(1)]);
    let mut m = mcp(fake.clone(), 0);
    m.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    recv(&mut ready).await;
    // the host closes stdin while its signed request is in flight
    m.input.shutdown().await.unwrap();
    drop(m.input);
    fake.release();
    assert_eq!(
        m.results.recv().await.unwrap().unwrap(),
        fake_signature(&key(1))
    );
    let mut rest = String::new();
    m.output.read_to_string(&mut rest).await.unwrap();
    let lines: Vec<&str> = rest.lines().collect();
    assert_eq!(lines.len(), 3, "{rest}");
    let v: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"]["signature"], hex(&fake_signature(&key(1))));
    assert_eq!(m.proxy.await.unwrap(), 0);
}

// ---- the proxy against a raw host end (the test plays the daemon) ----

/// The proxy's three other ends: the MCP client's stdin and stdout, and the daemon's socket end.
struct Raw {
    input: DuplexStream,
    output: BufReader<DuplexStream>,
    host: BufReader<DuplexStream>,
}

/// A proxy (not yet run) with `agent`, and its ends.
fn raw(agent: Arc<dyn CallerSigner>) -> (Raw, impl std::future::Future<Output = i32>) {
    let (client_end, host_end) = tokio::io::duplex(1 << 16);
    let (input, proxy_in) = tokio::io::duplex(1 << 16);
    let (proxy_out, output) = tokio::io::duplex(1 << 16);
    let proxy = rdy_daemon::proxy::run_proxy(proxy_in, proxy_out, client_end, agent);
    let ends = Raw {
        input,
        output: BufReader::new(output),
        host: BufReader::new(host_end),
    };
    (ends, proxy)
}

/// The next line the host reads, as JSON.
async fn host_json(p: &mut Raw) -> Value {
    let l = line(&mut p.host).await;
    serde_json::from_slice(&l).unwrap_or_else(|e| panic!("{e}: {:?}", String::from_utf8_lossy(&l)))
}

/// The next line the host reads, which must be a callback reply; its JSON.
async fn host_callback(p: &mut Raw) -> Value {
    callback(&mut p.host).await
}

/// A callback ask to sign, id `id`, for the MCP request `request`.
fn sign_ask(id: u64, request: u64) -> Vec<u8> {
    cb(&format!(
        r#"{{"id":{id},"request":{request},"op":"sign","key":"{}","payload":"{}"}}"#,
        hex(&key(1)),
        hex(&signed_data())
    ))
}

/// A callback ask for the identities, id `id`, for the MCP request `request`.
fn identities_ask(id: u64, request: u64) -> Vec<u8> {
    cb(&format!(
        r#"{{"id":{id},"request":{request},"op":"identities"}}"#
    ))
}

/// The caller's reply to callback `id` of the request `request`, refused with `cause`.
fn refused(id: u64, request: Value, cause: NoAgentCause) -> Value {
    json!({"id": id, "request": request, "error": {"code": E_NO_AGENT, "cause": cause.as_str()}})
}

/// A std receiver's signals, as an async receiver.
fn bridged(rx: std_mpsc::Receiver<()>) -> mpsc::UnboundedReceiver<()> {
    let (tx, out) = mpsc::unbounded_channel();
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            if tx.send(()).is_err() {
                return;
            }
        }
    });
    out
}

/// Releases a fake's calls when dropped, so a failed assertion leaves no worker behind.
struct Unblock(Arc<Fake>);

impl Drop for Unblock {
    fn drop(&mut self) {
        self.0.cleanup();
        for _ in 0..8 {
            self.0.release();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_cancel_before_the_first_callback_refuses_it() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(tool_call(7).as_bytes()).await.unwrap();
    p.input.write_all(cancelled(7).as_bytes()).await.unwrap();
    // both reach the host before the body's first callback
    assert_eq!(host_json(&mut p).await["id"], 7);
    assert_eq!(host_json(&mut p).await["method"], "notifications/cancelled");
    send(&mut p.host, &sign_ask(1, 7)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(1, json!(7), NoAgentCause::Cancelled)
    );
    assert_eq!(
        fake.calls.load(Ordering::SeqCst),
        0,
        "the cancelled request never reaches the agent"
    );
    // an unrelated request after it still signs
    p.input.write_all(tool_call(8).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 8);
    send(&mut p.host, &identities_ask(2, 8)).await;
    assert_eq!(
        host_callback(&mut p).await,
        json!({"id": 2, "request": 8, "ok": {"keys": [hex(&key(1))]}})
    );
    send(
        &mut p.host,
        (json!({"jsonrpc": "2.0", "id": 8, "result": {}}).to_string() + "\n").as_bytes(),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&raw_out(&mut p.output).await).unwrap()["id"],
        8
    );
    drop(p.input);
    let mut rest = Vec::new();
    p.host.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 0);
}

async fn raw_out(output: &mut BufReader<DuplexStream>) -> String {
    let mut l = Vec::new();
    output.read_until(b'\n', &mut l).await.unwrap();
    assert!(
        !l.contains(&CALLBACK_MARK),
        "a callback byte reached stdout"
    );
    String::from_utf8(l).unwrap()
}

/// An interrupt that reports on `armed` when it is made (just before the worker is spawned) and
/// comes when `fire` changes.
fn armed_interrupt(
    fire: &tokio::sync::watch::Sender<u64>,
) -> (InterruptSource, std_mpsc::Receiver<()>) {
    let (armed_tx, armed) = std_mpsc::channel();
    let armed_tx = Mutex::new(armed_tx);
    let fire = fire.clone();
    let source: InterruptSource = Arc::new(move || {
        let mut rx = fire.subscribe();
        let _ = armed_tx.lock().unwrap().send(());
        Box::pin(async move {
            let _ = rx.changed().await;
        })
    });
    (source, armed)
}

#[test]
fn sig5_cancel_reaches_a_queued_signing_worker() {
    // one blocking thread: while it is busy, a signing worker can only queue
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let occupy = || {
        let (free_tx, free_rx) = std_mpsc::channel::<()>();
        let (busy_tx, busy_rx) = std_mpsc::channel();
        rt.spawn_blocking(move || {
            busy_tx.send(()).unwrap();
            let _ = free_rx.recv();
        });
        busy_rx.recv().unwrap();
        free_tx
    };
    let (fake, ready) = Fake::gated(vec![key(1)]);
    let _unblock = Unblock(fake.clone());
    let identities = br#"{"id":1,"request":1,"op":"identities"}"#;

    // 1. the request's cancel comes while its worker waits for the blocking thread
    let free = occupy();
    let (fire, _) = tokio::sync::watch::channel(0u64);
    let (interrupt, armed) = armed_interrupt(&fire);
    let mut link = CallerLink::new(Some(fake.clone()), interrupt);
    let cancel = Arc::new(CallCancel::new());
    let answering = {
        let cancel = Arc::clone(&cancel);
        rt.spawn(async move {
            link.answer(identities, move |_| Some(cancel), std::future::pending())
                .await
        })
    };
    armed.recv().unwrap();
    cancel.cancel();
    free.send(()).unwrap();
    let reply = rt.block_on(answering).unwrap().expect("a reply");
    assert_eq!(
        serde_json::from_slice::<Value>(&reply[1..]).unwrap(),
        refused(1, json!(1), NoAgentCause::Cancelled)
    );
    assert!(
        ready.try_recv().is_err(),
        "the queued worker never reaches the agent"
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);

    // 2. so does the caller's interrupt (the CLI's SIGINT)
    let free = occupy();
    let (interrupt, armed) = armed_interrupt(&fire);
    let mut link = CallerLink::new(Some(fake.clone()), interrupt);
    let answering = rt.spawn(async move {
        link.answer(identities, fresh(), std::future::pending())
            .await
    });
    armed.recv().unwrap();
    fire.send_replace(1);
    free.send(()).unwrap();
    let reply = rt.block_on(answering).unwrap().expect("a reply");
    assert_eq!(
        serde_json::from_slice::<Value>(&reply[1..]).unwrap(),
        refused(1, json!(1), NoAgentCause::Cancelled)
    );
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker remains"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_proxy_exit_joins_its_signing_worker() {
    let (fake, ready) = Fake::lingering(vec![key(1)]);
    let _unblock = Unblock(fake.clone());
    let mut ready = bridged(ready);
    let (mut p, proxy) = raw(fake.clone());
    tokio::pin!(proxy);
    // the steps run beside the proxy, which this task polls
    macro_rules! beside {
        ($f:expr) => {
            tokio::select! {
                biased;
                r = &mut proxy => panic!("the proxy ended early ({r})"),
                out = $f => out,
            }
        };
    }
    let call = tool_call(1);
    beside!(p.input.write_all(call.as_bytes())).unwrap();
    assert_eq!(beside!(host_json(&mut p))["id"], 1);
    let ask = sign_ask(1, 1);
    beside!(send(&mut p.host, &ask));
    beside!(ready.recv()).unwrap();
    // stdin and the daemon's socket close while the agent is asked
    drop(p.input);
    drop(p.host);
    let mut done = None;
    let mut out = Vec::new();
    loop {
        tokio::select! {
            biased;
            r = &mut proxy, if done.is_none() => done = Some(r),
            n = p.output.read_buf(&mut out) => if n.unwrap() == 0 { break },
        }
    }
    assert_eq!(
        done, None,
        "run_proxy returned while its signing worker was still in the agent"
    );
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        1,
        "the worker is in the agent"
    );
    // the worker may end once its cancel has come and the test lets it clean up
    fake.cleanup();
    let code = proxy.await;
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker outlives the proxy (exit {code})"
    );
    assert_eq!(
        fake.cancels.load(Ordering::SeqCst),
        1,
        "the proxy cancelled the ask"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_stdin_eof_after_a_reply_over_the_tracked_bound() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 1);
    // a complete reply over 16 MiB, forwarded as it streams
    let big = 16 * 1024 * 1024 + 1024;
    let reply =
        json!({"jsonrpc": "2.0", "id": 1, "result": {"big": "y".repeat(big)}}).to_string() + "\n";
    let len = reply.len();
    let mut host = p.host;
    let writing = tokio::spawn(async move {
        host.get_mut().write_all(reply.as_bytes()).await.unwrap();
        host.get_mut().flush().await.unwrap();
        host
    });
    let got = raw_out(&mut p.output).await;
    assert_eq!(got.len(), len, "the reply is forwarded whole");
    p.host = writing.await.unwrap();
    // request 1 is answered: request 2 is cancelled, and its callback is refused
    p.input.write_all(tool_call(2).as_bytes()).await.unwrap();
    p.input.write_all(cancelled(2).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 2);
    assert_eq!(host_json(&mut p).await["method"], "notifications/cancelled");
    send(&mut p.host, &identities_ask(1, 2)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(1, json!(2), NoAgentCause::Cancelled)
    );
    // at stdin's end nothing is awaited: the proxy's EOF reaches the daemon
    drop(p.input);
    let mut rest = Vec::new();
    p.host.read_to_end(&mut rest).await.unwrap();
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 0);
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_stdin_eof_after_a_reply_with_a_long_id() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    // a tool call whose string id is far over the 1024 bytes the request-side scanner keeps
    let long = json!("i".repeat(64 * 1024));
    let call = json!({"jsonrpc": "2.0", "id": long, "method": "tools/call", "params": {"name": "rdy_sign", "arguments": {}}})
        .to_string()
        + "\n";
    p.input.write_all(call.as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], long);
    let reply = json!({"jsonrpc": "2.0", "id": long, "result": {}}).to_string() + "\n";
    send(&mut p.host, reply.as_bytes()).await;
    let got: Value = serde_json::from_str(&raw_out(&mut p.output).await).unwrap();
    assert_eq!(got["id"], long);
    // the long-id call is answered: request 2 is cancelled, and its callback is refused
    p.input.write_all(tool_call(2).as_bytes()).await.unwrap();
    p.input.write_all(cancelled(2).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 2);
    assert_eq!(host_json(&mut p).await["method"], "notifications/cancelled");
    send(&mut p.host, &identities_ask(1, 2)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(1, json!(2), NoAgentCause::Cancelled)
    );
    // at stdin's end nothing is awaited: the proxy's EOF reaches the daemon
    drop(p.input);
    let mut rest = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(30),
        p.host.read_to_end(&mut rest),
    )
    .await
    .expect("the proxy kept its writing half open for a call already answered")
    .unwrap();
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 0);
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_proxy_fails_closed_on_an_oversized_callback() {
    let open = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(open.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 1);
    // an oversized callback with a readable id, then a valid one: the first fails the channel
    let mut over = br#"{"id":1,"request":1,"op":"identities","pad":""#.to_vec();
    over.extend(std::iter::repeat_n(b'x', MAX_CALLBACK_LINE_BYTES));
    over.extend_from_slice(b"\"}");
    send(&mut p.host, &cb(std::str::from_utf8(&over).unwrap())).await;
    send(&mut p.host, &identities_ask(2, 1)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(1, Value::Null, NoAgentCause::InvalidReply)
    );
    assert_eq!(
        host_callback(&mut p).await,
        refused(2, json!(1), NoAgentCause::InvalidReply),
        "the channel is closed"
    );
    // one with no readable id is answered at the next id, so the host's waiter wakes
    let mut junk = vec![CALLBACK_MARK];
    junk.extend(std::iter::repeat_n(b'x', MAX_CALLBACK_LINE_BYTES + 1));
    junk.push(b'\n');
    send(&mut p.host, &junk).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(3, Value::Null, NoAgentCause::InvalidReply)
    );
    assert_eq!(open.calls.load(Ordering::SeqCst), 0);
    drop(p.input);
    drop(p.host);
    let _ = proxy.await;

    // an oversized callback while the agent is asked stops that ask
    let (fake, ready) = Fake::gated(vec![key(1)]);
    let _unblock = Unblock(fake.clone());
    let mut ready = bridged(ready);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 1);
    send(&mut p.host, &sign_ask(1, 1)).await;
    ready.recv().await.unwrap();
    send(&mut p.host, &junk).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(1, json!(1), NoAgentCause::InvalidReply)
    );
    assert_eq!(
        host_callback(&mut p).await,
        refused(2, Value::Null, NoAgentCause::InvalidReply)
    );
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker remains"
    );
    assert_eq!(fake.cancels.load(Ordering::SeqCst), 1);
    drop(p.input);
    drop(p.host);
    let _ = proxy.await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_unexpected_bytes_while_the_agent_waits_fail_closed() {
    let (host, caller) = tokio::io::duplex(1 << 16);
    let (fake, mut ready) = Fake::gated(vec![key(1)]);
    let _unblock = Unblock(fake.clone());
    let mut link = CallerLink::new(Some(fake.clone()), never_interrupted());
    let mut caller = BufReader::new(caller);
    let mut host = BufReader::new(host);
    send(&mut host, &identities_ask(1, 1)).await;
    let reading = tokio::spawn(async move { read_reply(&mut link, &mut caller).await });
    recv(&mut ready).await;
    // one byte the host must not send while its callback is outstanding
    host.get_mut().write_all(b"x").await.unwrap();
    assert_eq!(
        callback(&mut host).await,
        refused(1, json!(1), NoAgentCause::InvalidReply)
    );
    assert_eq!(fake.cancels.load(Ordering::SeqCst), 1);
    assert_eq!(
        fake.active.load(Ordering::SeqCst),
        0,
        "no signing worker remains"
    );
    drop(host);
    let out = reading.await.unwrap();
    assert!(matches!(out, Ok(None)), "{out:?}");

    // an oversized or malformed callback line closes the caller's channel too, and its reply
    // wakes the host (at the next id when none can be read); the reply after it still arrives
    let (host, caller) = tokio::io::duplex(1 << 16);
    let fake = Fake::open(vec![key(1)]);
    let mut link = CallerLink::new(Some(fake.clone()), never_interrupted());
    let mut caller = BufReader::new(caller);
    let mut host = BufReader::new(host);
    let reading = tokio::spawn(async move { read_reply(&mut link, &mut caller).await });
    let mut junk = vec![CALLBACK_MARK];
    junk.extend(std::iter::repeat_n(b'x', MAX_CALLBACK_LINE_BYTES + 1));
    junk.push(b'\n');
    send(&mut host, &junk).await;
    assert_eq!(
        callback(&mut host).await,
        refused(1, Value::Null, NoAgentCause::InvalidReply)
    );
    send(&mut host, &cb("not json")).await;
    assert_eq!(
        callback(&mut host).await,
        refused(2, Value::Null, NoAgentCause::InvalidReply)
    );
    send(&mut host, &identities_ask(3, 1)).await;
    assert_eq!(
        callback(&mut host).await,
        refused(3, json!(1), NoAgentCause::InvalidReply)
    );
    send(&mut host, b"{\"id\":1,\"ok\":{}}\n").await;
    let out = reading.await.unwrap().unwrap().expect("the ctl reply");
    assert_eq!(out, b"{\"id\":1,\"ok\":{}}");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_held_ctl_lines_are_bounded_by_count_and_bytes() {
    let (mut c, _h) = served(Arc::new(Signer::default()));
    // blank lines are dropped, not kept, while a callback is outstanding
    send(&mut c, b"{\"id\":1,\"op\":\"identities\"}\n").await;
    assert_eq!(callback(&mut c).await["id"], 1);
    send(&mut c, &vec![b'\n'; 100_000]).await;
    send(&mut c, &cb(r#"{"id":1,"request":1,"ok":{"keys":[]}}"#)).await;
    assert_eq!(reply(&mut c).await["ok"], json!([]));
    // many small lines count by number as well as bytes
    send(&mut c, b"{\"id\":2,\"op\":\"identities\"}\n").await;
    assert_eq!(callback(&mut c).await["id"], 2);
    send(&mut c, &b"{}\n".repeat(5000)).await;
    send(&mut c, &cb(r#"{"id":2,"request":2,"ok":{"keys":[]}}"#)).await;
    let v = reply(&mut c).await;
    assert_eq!(v["id"], 2);
    assert_reply_cause(&v, NoAgentCause::InvalidReply);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sig5_a_callback_belongs_to_the_request_it_names() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    // 7 and 8 pipelined; 7 is cancelled before the daemon's callback for it arrives
    p.input.write_all(tool_call(7).as_bytes()).await.unwrap();
    p.input.write_all(tool_call(8).as_bytes()).await.unwrap();
    p.input.write_all(cancelled(7).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 7);
    assert_eq!(host_json(&mut p).await["id"], 8);
    assert_eq!(host_json(&mut p).await["method"], "notifications/cancelled");
    send(&mut p.host, &sign_ask(1, 7)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(1, json!(7), NoAgentCause::Cancelled),
        "the cancelled request's callback is not the next request's"
    );
    assert_eq!(
        fake.calls.load(Ordering::SeqCst),
        0,
        "no signer is asked for a cancelled request"
    );
    // a cancel of an unrelated id changes nothing
    p.input.write_all(cancelled(99).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["method"], "notifications/cancelled");
    // a callback naming a request the proxy never sent is refused, unasked
    send(&mut p.host, &identities_ask(2, 42)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(2, json!(42), NoAgentCause::Cancelled)
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
    // 8 signs normally
    send(&mut p.host, &sign_ask(3, 8)).await;
    let ok = host_callback(&mut p).await;
    assert_eq!((&ok["id"], &ok["request"]), (&json!(3), &json!(8)), "{ok}");
    assert_eq!(ok["ok"]["signature"], hex(&fake_signature(&key(1))), "{ok}");
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    // once 8 is answered, its later callback is refused too
    send(
        &mut p.host,
        (json!({"jsonrpc": "2.0", "id": 8, "result": {}}).to_string() + "\n").as_bytes(),
    )
    .await;
    assert_eq!(
        serde_json::from_str::<Value>(&raw_out(&mut p.output).await).unwrap()["id"],
        8
    );
    send(&mut p.host, &sign_ask(4, 8)).await;
    assert_eq!(
        host_callback(&mut p).await,
        refused(4, json!(8), NoAgentCause::Cancelled)
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    drop(p.input);
    let mut rest = Vec::new();
    p.host.read_to_end(&mut rest).await.unwrap();
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 0);
}

// ---- plb3: the proxy's own half-close is not the daemon's loss ----

/// A socket end that holds its half-close: `poll_shutdown` first shuts the inner end down, then
/// signals `shut` and stays pending until `release` resolves. A read that finds the socket's EOF
/// into a buffer with room signals `eof`. Each signal is sent once; I/O errors pass through.
struct ShutdownGate<S> {
    inner: S,
    shut: Option<oneshot::Sender<()>>,
    eof: Option<oneshot::Sender<()>>,
    release: Option<oneshot::Receiver<()>>,
    closed: bool,
}

impl<S> ShutdownGate<S> {
    fn new(
        inner: S,
        shut: oneshot::Sender<()>,
        eof: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    ) -> ShutdownGate<S> {
        ShutdownGate {
            inner,
            shut: Some(shut),
            eof: Some(eof),
            release: Some(release),
            closed: false,
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ShutdownGate<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let room = buf.remaining();
        let before = buf.filled().len();
        ready!(Pin::new(&mut this.inner).poll_read(cx, buf))?;
        // a zero-capacity read reads nothing without being the end
        if room > 0
            && buf.filled().len() == before
            && let Some(eof) = this.eof.take()
        {
            let _ = eof.send(());
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ShutdownGate<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        if !this.closed {
            ready!(Pin::new(&mut this.inner).poll_shutdown(cx))?;
            this.closed = true;
            if let Some(shut) = this.shut.take() {
                let _ = shut.send(());
            }
        }
        if let Some(release) = &mut this.release {
            // a dropped sender releases too: a failed test leaves no task behind
            let _ = ready!(Pin::new(release).poll(cx));
            this.release = None;
        }
        Poll::Ready(Ok(()))
    }
}

/// The JSON-RPC error the proxy writes for a request the daemon left unanswered.
fn gone_error() -> Value {
    json!({
        "code": -32000,
        "message": "E_DAEMON_GONE: the daemon closed the connection before answering; a write may or may not have committed",
        "data": {
            "code": "E_DAEMON_GONE",
            "fix": "check rdy status; a write may or may not have committed; it is not retried"
        }
    })
}

/// Asserts `out` is exactly one line: the `E_DAEMON_GONE` error response to request 1.
fn assert_one_gone_reply(out: &str) {
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 1, "{out}");
    let v: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(
        v,
        json!({"jsonrpc": "2.0", "id": 1, "error": gone_error()}),
        "{out}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn plb3_socket_eof_before_stdin_task_completion_is_clean() {
    let (fake, ready) = Fake::gated(vec![key(1)]);
    let _unblock = Unblock(fake.clone());
    let mut ready = bridged(ready);
    let (shut_tx, shut) = oneshot::channel();
    let (eof_tx, eof) = oneshot::channel();
    let (release, release_rx) = oneshot::channel();
    let mut m = mcp_with_socket(fake.clone(), 0, move |s| {
        ShutdownGate::new(s, shut_tx, eof_tx, release_rx)
    });
    m.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    ready.recv().await.unwrap();
    // the host closes stdin while its signed request is in flight
    m.input.shutdown().await.unwrap();
    drop(m.input);
    fake.release();
    // the proxy's own half-close reaches the daemon, which closes the socket, before the task
    // that shut the socket down completes
    shut.await.unwrap();
    eof.await.unwrap();
    assert!(
        !m.proxy.is_finished(),
        "the proxy ended before its stdin task completed"
    );
    release.send(()).unwrap();
    assert_eq!(
        m.results.recv().await.unwrap().unwrap(),
        fake_signature(&key(1))
    );
    let mut rest = String::new();
    m.output.read_to_string(&mut rest).await.unwrap();
    assert_eq!(m.proxy.await.unwrap(), 0, "{rest}");
    assert!(!rest.contains("E_DAEMON_GONE"), "{rest}");
    assert!(
        !rest.as_bytes().contains(&CALLBACK_MARK),
        "a callback byte reached stdout"
    );
    let lines: Vec<&str> = rest.lines().collect();
    assert_eq!(lines.len(), 3, "{rest}");
    let v: Value = serde_json::from_str(lines[2]).unwrap();
    assert_eq!(v["id"], 1);
    assert_eq!(v["result"]["signature"], hex(&fake_signature(&key(1))));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plb3_remote_eof_without_local_shutdown_still_fails() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 1);
    // the daemon goes while stdin stays open
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 1);
    let mut out = String::new();
    p.output.read_to_string(&mut out).await.unwrap();
    assert_one_gone_reply(&out);
    drop(p.input);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plb3_daemon_loss_after_stdin_eof_still_fails() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(tool_call(1).as_bytes()).await.unwrap();
    assert_eq!(host_json(&mut p).await["id"], 1);
    // stdin ends, then the daemon goes before it answers the call
    p.input.shutdown().await.unwrap();
    drop(p.input);
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 1);
    let mut out = String::new();
    p.output.read_to_string(&mut out).await.unwrap();
    assert_one_gone_reply(&out);
}

/// A tool call of the read tool `rdy_log`, id `id`.
fn read_call(id: u64) -> String {
    json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": "rdy_log", "arguments": {}}})
        .to_string()
        + "\n"
}

/// The JSON-RPC error the proxy writes for a read request the daemon left unanswered.
fn read_gone_error() -> Value {
    json!({
        "code": -32000,
        "message": "E_DAEMON_GONE: the daemon closed the connection before answering",
        "data": {
            "code": "E_DAEMON_GONE",
            "fix": "nothing was written; run the command again"
        }
    })
}

/// Sends `lines` as the host, reads each back at the daemon's end, and returns the proxy's
/// output after the daemon goes: its exit code and the reply lines.
async fn lose_daemon(lines: &[String], replies: &[&str]) -> (i32, Vec<Value>, usize) {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    for l in lines {
        p.input.write_all(l.as_bytes()).await.unwrap();
    }
    for _ in lines {
        host_json(&mut p).await;
    }
    for r in replies {
        p.host
            .get_mut()
            .write_all(format!("{r}\n").as_bytes())
            .await
            .unwrap();
        let mut forwarded = Vec::new();
        p.output.read_until(b'\n', &mut forwarded).await.unwrap();
    }
    // the daemon goes while stdin stays open
    let mut extra = String::new();
    drop(p.host);
    let code = proxy.await.unwrap();
    p.output.read_to_string(&mut extra).await.unwrap();
    drop(p.input);
    let out = extra
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    (code, out, lines.len())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6110_mcp_mixed_requests_keep_their_own_effect() {
    let lines = [read_call(1), tool_call(2), read_call(3)];
    let (code, out, _) = lose_daemon(&lines, &[]).await;
    assert_eq!(code, 1);
    assert_eq!(
        out,
        vec![
            json!({"jsonrpc": "2.0", "id": 1, "error": read_gone_error()}),
            json!({"jsonrpc": "2.0", "id": 2, "error": gone_error()}),
            json!({"jsonrpc": "2.0", "id": 3, "error": read_gone_error()}),
        ]
    );
    // a lone read: the read wording
    let (code, out, _) = lose_daemon(&[read_call(1)], &[]).await;
    assert_eq!(code, 1);
    assert_eq!(
        out,
        vec![json!({"jsonrpc": "2.0", "id": 1, "error": read_gone_error()})]
    );
    // a lone write keeps its bytes
    let (_, out, _) = lose_daemon(&[tool_call(1)], &[]).await;
    assert_eq!(
        out,
        vec![json!({"jsonrpc": "2.0", "id": 1, "error": gone_error()})]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6110_replies_out_of_order_and_duplicate_ids_keep_each_effect() {
    // the answer to id 2 first: only the read of id 1 is left, and it is worded as a read
    let lines = [read_call(1), tool_call(2)];
    let (_, out, _) = lose_daemon(&lines, &[r#"{"jsonrpc":"2.0","id":2,"result":{}}"#]).await;
    assert_eq!(
        out.last().unwrap(),
        &json!({"jsonrpc": "2.0", "id": 1, "error": read_gone_error()})
    );
    assert_eq!(out.len(), 1);
    // two requests with one id: the first matching answer forgets the first sent (the read);
    // the write stays unanswered and keeps the write wording
    let lines = [read_call(1), tool_call(1)];
    let (_, out, _) = lose_daemon(&lines, &[r#"{"jsonrpc":"2.0","id":1,"result":{}}"#]).await;
    assert_eq!(
        out,
        vec![json!({"jsonrpc": "2.0", "id": 1, "error": gone_error()})]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6110_a_cancelled_read_is_still_worded_as_a_read() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(read_call(1).as_bytes()).await.unwrap();
    p.input.write_all(cancelled(1).as_bytes()).await.unwrap();
    host_json(&mut p).await;
    host_json(&mut p).await;
    drop(p.host);
    assert_eq!(proxy.await.unwrap(), 1);
    let mut out = String::new();
    p.output.read_to_string(&mut out).await.unwrap();
    assert_eq!(
        out.lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect::<Vec<_>>(),
        vec![json!({"jsonrpc": "2.0", "id": 1, "error": read_gone_error()})]
    );
    drop(p.input);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn r6110_no_lost_request_is_retried() {
    let fake = Fake::open(vec![key(1)]);
    let (mut p, proxy) = raw(fake.clone());
    let proxy = tokio::spawn(proxy);
    p.input.write_all(read_call(1).as_bytes()).await.unwrap();
    p.input.write_all(tool_call(2).as_bytes()).await.unwrap();
    host_json(&mut p).await;
    host_json(&mut p).await;
    // the daemon's end closes at once; nothing the proxy wrote after is another copy
    let mut rest = Vec::new();
    p.host.get_mut().shutdown().await.unwrap();
    assert_eq!(proxy.await.unwrap(), 1);
    p.host.read_to_end(&mut rest).await.unwrap_or(0);
    assert!(rest.is_empty(), "{}", String::from_utf8_lossy(&rest));
    drop(p.input);
}
