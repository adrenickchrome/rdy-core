//! hpb14: the one publish coordinator (D-Q0AVZ, D-KDFZ3, D-48NYM, D-0VCQ5, D-QYCRB, D-VRW0A,
//! D-PJ65F, D-B8N21, D-WDKWQ, D-50JXR; hub i-6ZXW0, i-DETA1, i-F19YZ, r-K71GM). It composes
//! HA2a's settings and credentials, the typed wire, the history sender and the file sender over
//! one tagged snapshot, and stores nothing. Every test injects the credential transport, the
//! clock, the wire and the renderer; a real project and real sign-in file stand behind them.
//! Channels order the redaction race; nothing sleeps or measures time, and every wait of the
//! race is bounded so a broken run fails the test instead of hanging it.
//!
//! Its 0600 credential fixtures in private config directories go through `rdy_store::pio`
//! (FW-XP1 D-1RXEA).
use crate::common;
use crate::hub_tls;
use rdy_engine::hub_http::HttpHubTransport;

use rdy_engine::hub_config::{
    BAD_REMOTE_NAME_FIX, BAD_REMOTE_NAME_MESSAGE, Credential, CredentialFile, HubConfig,
    ReadyCredential, RemoteMode, encode_credentials, parse_credentials,
};
use rdy_engine::hub_publish::{
    INVENTORY_ROWS, PublishRenderer, PublishRequest, PublishResult, PublishService, RenderedUpload,
    result_json,
};
use rdy_engine::hub_publish_files::ArtifactSource;
use rdy_engine::hub_publish_wire::{
    Candidate, Discovery, FileBatch, FileIdentity, HttpPublishWire, ObjectPut, ProfileIdentity,
    PublicationInputs, PublishState, PublishWire, StateRequest, UploadContext, encode_publish,
};
use rdy_engine::hub_remotes::{RemoteLevel, RemoteService};
use rdy_engine::hub_types::{
    HubCall, HubClock, HubFailure, HubMetadata, HubOperation, HubReply, HubTransport, MeReply,
    Origin, OriginFence, RefreshReply, RequestClaim, Secret, TokenPair,
};
use rdy_engine::publication::{self, Audience, Resolved, reference_summary};
use rdy_engine::publication_manifest::{
    MANIFEST_RECIPE, Manifest, ManifestEntry, NOTICE_SLOT, manifest_hash,
};
use rdy_engine::redaction::RedactInput;
use rdy_engine::render_inputs::{RenderInputs, capture};
use rdy_engine::*;
use rdy_model::{BlockId, Hash, RepoId, Role};
use rdy_schema::{Issue, Severity};
use rdy_store::object_refs::ObjectKey;
use rdy_store::pio;
use serde_json::{Value, json};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::time::Duration;

const ACCOUNT: &str = "acc_00000000000000000000000001";
const HANDLE: &str = "test-person";
const NEW_HANDLE: &str = "renamed-person";
const SITE: &str = "docs";
const T0: i64 = 1_800_000_000_000;
const HOUR_MS: i64 = 3_600_000;
const SYNC_PATH: &str = "/sync";
const CANDIDATE_ID: &str = "pubc_00000000000000000000000001";
const ALPHABET: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const RENDER_WARNINGS: [&str; 2] = [
    "the org profile references blocks outside its selection",
    "the scope warns",
];

/// A hub token of kind `kind` whose secret starts with `tag`, padded with `0`, and its checksum.
fn token(kind: char, tag: &str) -> String {
    let mut secret: String = tag.chars().filter(char::is_ascii_alphanumeric).collect();
    while secret.len() < 40 {
        secret.push('0');
    }
    secret.truncate(40);
    let body = format!("rdyh_{kind}_{secret}");
    let mut crc = u64::from(crc32fast::hash(body.as_bytes()));
    let mut sum = [b'0'; 6];
    for slot in sum.iter_mut().rev() {
        *slot = ALPHABET[(crc % 62) as usize];
        crc /= 62;
    }
    format!("{body}{}", std::str::from_utf8(&sum).unwrap())
}

fn access1() -> String {
    token('a', "FIRSTACCESS")
}
fn refresh1() -> String {
    token('r', "FIRSTREFRESH")
}
fn access2() -> String {
    token('a', "SECONDACCESS")
}
fn refresh2() -> String {
    token('r', "SECONDREFRESH")
}

/// Two loopback install origins on ports generated at run time; nothing connects to them.
fn origins() -> &'static [String; 2] {
    static ORIGINS: OnceLock<[String; 2]> = OnceLock::new();
    ORIGINS.get_or_init(|| {
        let held: Vec<TcpListener> = (0..2)
            .map(|_| TcpListener::bind(("127.0.0.1", 0)).unwrap())
            .collect();
        let made = |i: usize| {
            let port = held[i].local_addr().unwrap().port();
            format!("https://127.0.0.1:{port}")
        };
        [made(0), made(1)]
    })
}

fn install() -> &'static str {
    &origins()[0]
}

fn other_install() -> &'static str {
    &origins()[1]
}

/// The URL of a second publish remote on the install.
fn second_remote() -> String {
    format!("{}/second", install())
}

fn candidate_url() -> String {
    format!("{}/app/publications/{CANDIDATE_ID}", install())
}

// ---------------------------------------------------------------------------------------------
// The source project
// ---------------------------------------------------------------------------------------------

fn writer() -> Session {
    Session::human("human:founder".into(), Role::Writer).unwrap()
}

fn founder() -> Session {
    Session::human("human:founder".into(), Role::Approver).unwrap()
}

/// The publishing session: an agent run, whose claim the hub binds byte for byte.
fn agent() -> Session {
    Session::agent("agent:publisher".into(), Some("run-7".into()), Role::Writer).unwrap()
}

fn write(r: &mut Rdy, ops: Value) -> WriteResult {
    r.write(
        &writer(),
        WriteRequest {
            view: "work".into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: "hpb14".into(),
        },
    )
    .unwrap()
}

fn land(r: &mut Rdy) {
    let p = r
        .propose(&writer(), "work", "batch", Some(common::TEST_SUMMARY))
        .unwrap();
    common::confirm_exceptions(r, &founder(), &p);
    r.land(&founder(), &p.id).unwrap();
}

fn tag(r: &mut Rdy, name: &str) -> (Hash, Hash) {
    r.tag(&founder(), name, None, None).unwrap();
    let (_, hash, tag) = r
        .store()
        .tags()
        .unwrap()
        .into_iter()
        .find(|(n, _, _)| n == name)
        .unwrap();
    (hash, tag.landing)
}

fn bid(w: &WriteResult, name: &str) -> BlockId {
    BlockId::parse(&w.created[name]).unwrap()
}

/// Removes every version of `targets` with a person's approval.
fn redact(r: &mut Rdy, targets: &[String]) {
    let s = writer();
    let res = r
        .redact_in(
            &s,
            "redact",
            RedactInput {
                targets: targets.to_vec(),
                reason_class: "secret".into(),
                reason: "a leaked code".into(),
                dry_run: false,
            },
        )
        .unwrap();
    assert!(res.redaction.is_some());
    let p = r
        .propose(&s, "redact", "Remove", Some("test summary"))
        .unwrap();
    r.land(&founder(), &p.id).unwrap();
}

/// The ids of the source: docs `a` (which references `b`) and `b`, and under `admin` the
/// profiles `site` (org, selects a: one excluded reference), `press` (public, selects b: clear)
/// and `leak` (public, selects a: blocked).
struct Ids {
    a: BlockId,
    b: BlockId,
    site: BlockId,
    press: BlockId,
    leak: BlockId,
}

fn source(r: &mut Rdy) -> Ids {
    let w = write(
        r,
        json!([
            {"op": "create", "type": "doc", "id": "$a", "fields": {"name": "a", "title": "A", "doc_type": "page"}},
            {"op": "create", "type": "prose", "parent": "$a", "body": "Text of a."},
            {"op": "create", "type": "doc", "id": "$b", "fields": {"name": "b", "title": "B", "doc_type": "page"}},
            {"op": "create", "type": "prose", "parent": "$b", "body": "Text of b."},
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}}
        ]),
    );
    let (a, b, admin) = (bid(&w, "$a"), bid(&w, "$b"), bid(&w, "$admin"));
    let w = write(
        r,
        json!([
            {"op": "create", "type": "prose", "parent": a.to_string(), "body": format!("See {{{{{b}}}}}.")},
            {"op": "create", "type": "publication_profile", "id": "$site", "parent": admin.to_string(),
                "fields": {"key": "site", "title": "Site", "audience": "org", "select": [a.to_string()]}},
            {"op": "create", "type": "publication_profile", "id": "$press", "parent": admin.to_string(),
                "fields": {"key": "press", "title": "Press", "audience": "public", "select": [b.to_string()]}},
            {"op": "create", "type": "publication_profile", "id": "$leak", "parent": admin.to_string(),
                "fields": {"key": "leak", "title": "Leak", "audience": "public", "select": [a.to_string()]}}
        ]),
    );
    land(r);
    Ids {
        a,
        b,
        site: bid(&w, "$site"),
        press: bid(&w, "$press"),
        leak: bid(&w, "$leak"),
    }
}

// ---------------------------------------------------------------------------------------------
// The environment: the project, its user config and the sign-in file
// ---------------------------------------------------------------------------------------------

struct Env {
    _home: tempfile::TempDir,
    _project: tempfile::TempDir,
    project: PathBuf,
    user_file: PathBuf,
    creds: PathBuf,
    r: Rdy,
    ids: Ids,
    tag_hash: Hash,
    landing: Hash,
}

fn private_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    pio::make_private_dir(dir.path()).unwrap();
    dir
}

/// The source tagged `v1.0.0`, a publish remote `hub` and a share remote `shared` on the
/// install, the user config `config` and a sign-in to the install that lasts an hour from T0.
fn env_with(config: &str) -> Env {
    let home_dir = private_dir();
    let project_dir = private_dir();
    let rdy = home_dir.path().join("rdy");
    pio::create_private_dir(&rdy).unwrap();
    let user_file = rdy.join("config.yaml");
    fs::write(&user_file, config).unwrap();
    #[cfg(unix)]
    fs::set_permissions(&user_file, pio::permissions(0o644)).unwrap();
    let project = project_dir.path().to_path_buf();
    let mut r = Rdy::init(&project, "rdy-standard").unwrap();
    let ids = source(&mut r);
    let (tag_hash, landing) = tag(&mut r, "v1.0.0");
    let remotes = RemoteService::new(&project, &user_file);
    remotes
        .add("hub", install(), RemoteMode::Publish, RemoteLevel::Project)
        .unwrap();
    remotes
        .add("shared", install(), RemoteMode::Share, RemoteLevel::Project)
        .unwrap();
    let e = Env {
        _home: home_dir,
        _project: project_dir,
        creds: rdy.join("credentials.yaml"),
        project,
        user_file,
        r,
        ids,
        tag_hash,
        landing,
    };
    seed(
        &e.creds,
        &[(install(), ready(HANDLE, &access1(), &refresh1()))],
    );
    e
}

fn env() -> Env {
    env_with("# person settings\n")
}

fn ready(handle: &str, access: &str, refresh: &str) -> Credential {
    Credential::Ready(ReadyCredential {
        access_token: Secret::new(access),
        refresh_token: Secret::new(refresh),
        expires_at_ms: T0 + HOUR_MS,
        account: ACCOUNT.to_string(),
        handle: handle.to_string(),
    })
}

/// Writes the credential file (0600) holding exactly `records`.
fn seed(creds: &Path, records: &[(&str, Credential)]) {
    let mut file = CredentialFile::default();
    for (o, c) in records {
        file.set(Origin::parse(o).unwrap(), Some(c.clone()));
    }
    let bytes = encode_credentials(&file).unwrap();
    let tmp = creds.with_extension("seed");
    let mut f = fs::File::create(&tmp).unwrap();
    pio::make_private_file(&f).unwrap();
    f.write_all(&bytes).unwrap();
    drop(f);
    fs::rename(&tmp, creds).unwrap();
}

fn held(e: &Env) -> ReadyCredential {
    let bytes = fs::read(&e.creds).unwrap();
    match parse_credentials(&bytes)
        .unwrap()
        .get(&Origin::parse(install()).unwrap())
    {
        Some(Credential::Ready(r)) => r.clone(),
        other => panic!("not ready: {other:?}"),
    }
}

/// Every file below `dir`, by relative path, with its bytes. Left out, while empty: the lock
/// files of the project config (in the project) and of the user config and the credentials (in
/// the user's directory), which hold no setting.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let locks = [
        ".rdy.yaml.lock",
        "config.yaml.lock",
        "credentials.yaml.lock",
    ];
    let mut all = every_file(dir);
    all.retain(|p, b| !(b.is_empty() && locks.iter().any(|l| p == Path::new(l))));
    all
}

/// The store's files of the project at `project`, by their paths from the project's root.
fn store_tree(project: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut all = tree(project);
    all.retain(|p, _| p.starts_with(".rdy/store"));
    assert!(
        all.keys().any(|p| p.starts_with(".rdy/store/segments")),
        "the log is in the tree"
    );
    all
}

/// Takes remote `remote`'s floor record out of the project tree `files`: the one file a publish's
/// state step writes in the project, a cache outside the store (D-EJ93S).
fn take_floor(files: &mut BTreeMap<PathBuf, Vec<u8>>, remote: &str) -> Option<Value> {
    let path = Path::new(".rdy")
        .join("run")
        .join("hub-floor")
        .join(format!("{remote}.json"));
    files
        .remove(&path)
        .map(|b| serde_json::from_slice(&b).unwrap())
}

fn every_file(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                walk(root, &path, out);
            } else {
                let rel = path.strip_prefix(root).unwrap().to_path_buf();
                // On Windows the open store's two locked files, matched from the project's
                // root, cannot be read (byte-range locks are mandatory): its lock holds no
                // data, so it reads as empty, and its index stands in as its length. Every
                // other file is read.
                let locked = |e: &std::io::Error| cfg!(windows) && e.raw_os_error() == Some(33);
                let bytes = match fs::read(&path) {
                    Err(e) if locked(&e) && rel == Path::new(".rdy/store/lock") => vec![],
                    Err(e) if locked(&e) && rel == Path::new(".rdy/store/index.redb") => {
                        format!("locked, {} bytes", meta.len()).into_bytes()
                    }
                    other => other.unwrap_or_else(|e| panic!("{}: {e}", path.display())),
                };
                out.insert(rel, bytes);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

fn request(tag: &str, to: &str, site: &str) -> PublishRequest {
    PublishRequest {
        tag: tag.into(),
        to: to.into(),
        site: site.into(),
        keep_latest: None,
    }
}

fn standard() -> PublishRequest {
    request("v1.0.0", "hub", SITE)
}

// ---------------------------------------------------------------------------------------------
// The credential transport and the clock
// ---------------------------------------------------------------------------------------------

type Answer = Result<HubReply, HubFailure>;

fn op_name(op: &HubOperation) -> &'static str {
    match op {
        HubOperation::Metadata => "Metadata",
        HubOperation::Refresh { .. } => "Refresh",
        HubOperation::Me => "Me",
        _ => "Other",
    }
}

/// A credential transport that answers each request with the next queued reply, which must be
/// for that operation, and records every operation it saw. With nothing queued, any request
/// fails the test.
#[derive(Default)]
struct Api {
    queue: Mutex<VecDeque<(&'static str, Answer)>>,
    seen: Mutex<Vec<&'static str>>,
}

impl Api {
    fn reply(&self, op: &'static str, a: Answer) -> &Api {
        self.queue.lock().unwrap().push_back((op, a));
        self
    }

    fn ops(&self) -> Vec<&'static str> {
        self.seen.lock().unwrap().clone()
    }
}

impl HubTransport for Api {
    fn exchange(&self, call: HubCall) -> Answer {
        let op = op_name(&call.operation);
        self.seen.lock().unwrap().push(op);
        let (want, a) = self
            .queue
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| panic!("an unexpected {op} request"));
        assert_eq!(want, op, "the request order");
        a
    }
}

fn meta() -> Answer {
    let i = install();
    Ok(HubReply::Metadata(HubMetadata {
        issuer: format!("{i}/auth"),
        device_authorization_endpoint: format!("{i}/auth/device"),
        token_endpoint: format!("{i}/auth/token"),
        revocation_endpoint: format!("{i}/auth/revoke"),
    }))
}

fn refreshed() -> Answer {
    Ok(HubReply::Refresh(RefreshReply::Tokens(TokenPair {
        access_token: Secret::new(access2()),
        refresh_token: Secret::new(refresh2()),
        expires_in: 3600,
    })))
}

struct Clock(AtomicI64);

impl Clock {
    fn at(ms: i64) -> Clock {
        Clock(AtomicI64::new(ms))
    }
}

impl HubClock for Clock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------------------------
// The wire
// ---------------------------------------------------------------------------------------------

/// One wire request as the fake hub saw it.
#[derive(Clone, Debug)]
struct Call {
    step: &'static str,
    bearer: String,
    claim: RequestClaim,
    sync_base: Option<String>,
    push: Option<String>,
    /// Whether the context let a put body go as zstd.
    zstd: bool,
}

type Hook = Box<dyn FnMut(&'static str) + Send>;

/// A fake hub. It holds nothing, so every key and file is missing; each request is recorded
/// with its context. `fail` makes one step fail with a given error; `hook` runs at the start of
/// every request.
struct Wire {
    state: Mutex<PublishState>,
    candidate: Mutex<Candidate>,
    fail: Mutex<BTreeMap<&'static str, RdyError>>,
    hook: Mutex<Option<Hook>>,
    calls: Mutex<Vec<Call>>,
    /// Each objects batch's bytes, each sent file by hash, and the publish bodies.
    batches: Mutex<Vec<Vec<u8>>>,
    files: Mutex<BTreeMap<Hash, Vec<u8>>>,
    published: Mutex<Vec<(Value, Option<bool>)>>,
    /// Whether the hub already holds every artifact file (files/known answers none missing).
    holds_files: Mutex<bool>,
}

fn base_state() -> PublishState {
    PublishState {
        canon: None,
        repo_id: None,
        rdy: "0.11.0".into(),
        stream_read: vec![rdy_engine::formats::formats().stream],
        stream_write: vec![rdy_engine::formats::formats().stream],
        features: vec![],
        min_rdy: None,
        batch_bytes: 67_108_864,
        batch_records: 100_000,
        quarantine_seconds: 86_400,
        profile: None,
        audience: None,
        artifact_bytes: 201_326_592,
        artifact_files: 32_000,
        zstd: false,
        core_features: Some(
            rdy_store::format::registered_features()
                .into_iter()
                .map(|f| f.name)
                .collect(),
        ),
        published_tags: None,
    }
}

impl Wire {
    fn new() -> Wire {
        Wire {
            state: Mutex::new(base_state()),
            candidate: Mutex::new(Candidate {
                id: CANDIDATE_ID.into(),
                state: "candidate".into(),
                url: candidate_url(),
            }),
            fail: Mutex::new(BTreeMap::new()),
            hook: Mutex::new(None),
            calls: Mutex::new(Vec::new()),
            batches: Mutex::new(Vec::new()),
            files: Mutex::new(BTreeMap::new()),
            published: Mutex::new(Vec::new()),
            holds_files: Mutex::new(false),
        }
    }

    fn with_state(self, f: impl FnOnce(&mut PublishState)) -> Wire {
        f(&mut self.state.lock().unwrap());
        self
    }

    fn failing(self, step: &'static str, e: RdyError) -> Wire {
        self.fail.lock().unwrap().insert(step, e);
        self
    }

    fn on_step(&self, hook: impl FnMut(&'static str) + Send + 'static) {
        *self.hook.lock().unwrap() = Some(Box::new(hook));
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn steps(&self) -> Vec<&'static str> {
        self.calls().iter().map(|c| c.step).collect()
    }

    /// Records the request, runs the hook, then answers its configured failure, if any.
    fn enter(
        &self,
        step: &'static str,
        cx: &UploadContext,
        push: Option<&str>,
    ) -> Result<(), RdyError> {
        self.calls.lock().unwrap().push(Call {
            step,
            bearer: cx.bearer.expose().to_string(),
            claim: cx.claim.clone(),
            sync_base: cx.sync_base.clone(),
            push: push.map(str::to_string),
            zstd: cx.zstd,
        });
        if let Some(h) = self.hook.lock().unwrap().as_mut() {
            h(step);
        }
        match self.fail.lock().unwrap().get(step) {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }
}

impl PublishWire for Wire {
    fn discovery(&self, cx: &UploadContext, remote: &str) -> Result<Discovery, RdyError> {
        assert!(
            remote == install() || remote == second_remote(),
            "discovery reads the remote's URL"
        );
        self.enter("discovery", cx, None)?;
        Ok(Discovery {
            sync_base: format!("{}{SYNC_PATH}", install()),
            protocols: vec![1],
        })
    }

    fn state(&self, cx: &UploadContext, request: &StateRequest) -> Result<PublishState, RdyError> {
        self.enter("state", cx, None)?;
        assert_eq!(request.site, SITE);
        assert_eq!(
            request.actor, cx.claim.actor,
            "the state names the bound actor"
        );
        assert_eq!(request.run, cx.claim.run);
        Ok(self.state.lock().unwrap().clone())
    }

    fn known(
        &self,
        cx: &UploadContext,
        push: &str,
        keys: &[ObjectKey],
    ) -> Result<Vec<ObjectKey>, RdyError> {
        self.enter("known", cx, Some(push))?;
        Ok(keys.to_vec())
    }

    fn put_objects(
        &self,
        cx: &UploadContext,
        push: &str,
        body: &mut dyn Read,
        len: u64,
    ) -> Result<ObjectPut, RdyError> {
        self.enter("objects", cx, Some(push))?;
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len() as u64, len);
        let mut batches = self.batches.lock().unwrap();
        batches.push(bytes);
        let total: u64 = batches.iter().map(|b| b.len() as u64).sum();
        Ok(ObjectPut {
            records: batches.len() as u64,
            bytes: total,
        })
    }

    fn known_files(
        &self,
        cx: &UploadContext,
        push: &str,
        files: &[FileIdentity],
    ) -> Result<Vec<Hash>, RdyError> {
        self.enter("files_known", cx, Some(push))?;
        if *self.holds_files.lock().unwrap() {
            return Ok(Vec::new());
        }
        Ok(files.iter().map(|f| f.hash).collect())
    }

    fn put_file(
        &self,
        cx: &UploadContext,
        push: &str,
        file: &FileIdentity,
        _media_type: &str,
        body: &mut dyn Read,
    ) -> Result<FileIdentity, RdyError> {
        self.enter("file", cx, Some(push))?;
        let mut bytes = Vec::new();
        body.read_to_end(&mut bytes).unwrap();
        self.files.lock().unwrap().insert(file.hash, bytes);
        Ok(*file)
    }

    /// One request: one `file` step for the whole tar body.
    fn put_files(
        &self,
        cx: &UploadContext,
        push: &str,
        batch: &mut dyn FileBatch,
    ) -> Result<Vec<Result<FileIdentity, RdyError>>, RdyError> {
        self.enter("file", cx, Some(push))?;
        let files = batch.files().to_vec();
        let mut buf = vec![0u8; 65_536];
        for (index, file) in files.iter().enumerate() {
            let mut bytes = Vec::new();
            loop {
                let n = batch.read(index, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
            }
            self.files.lock().unwrap().insert(file.hash, bytes);
        }
        Ok(files.into_iter().map(Ok).collect())
    }

    fn publish(
        &self,
        cx: &UploadContext,
        push: &str,
        site: &str,
        record: &PublicationInputs,
        manifest: &Manifest,
        keep_latest: Option<bool>,
    ) -> Result<Candidate, RdyError> {
        self.enter("publish", cx, Some(push))?;
        let body = encode_publish(push, site, record, manifest, keep_latest).unwrap();
        self.published
            .lock()
            .unwrap()
            .push((serde_json::from_slice(&body).unwrap(), keep_latest));
        Ok(self.candidate.lock().unwrap().clone())
    }
}

// ---------------------------------------------------------------------------------------------
// The renderer
// ---------------------------------------------------------------------------------------------

/// An immutable two-file artifact: one page with its empty notice slot and one stylesheet.
struct Mem {
    manifest: Manifest,
    files: BTreeMap<String, Vec<u8>>,
    /// How often each path was opened; every open is read whole.
    opens: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl ArtifactSource for Mem {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    fn paths(&self) -> Vec<&str> {
        self.files.keys().map(String::as_str).collect()
    }

    fn open(&self, path: &str) -> Result<Box<dyn Read + '_>, RdyError> {
        *self.opens.lock().unwrap().entry(path.into()).or_default() += 1;
        Ok(Box::new(std::io::Cursor::new(self.files[path].as_slice())))
    }
}

fn page_artifact(profile: &str) -> Mem {
    let head = "<html><main>".to_string();
    let page = format!(
        "{head}{}<h1>{profile}</h1></main></html>",
        std::str::from_utf8(NOTICE_SLOT).unwrap()
    );
    let css = b"main { margin: 0 }".to_vec();
    let mut files = BTreeMap::new();
    files.insert("index.html".to_string(), page.clone().into_bytes());
    files.insert("assets/site.css".to_string(), css.clone());
    let manifest = Manifest {
        files: vec![
            ManifestEntry {
                path: "assets/site.css".into(),
                hash: Hash::of(&css),
                media_type: "text/css".into(),
                size: css.len() as u64,
                notice_offset: None,
            },
            ManifestEntry {
                path: "index.html".into(),
                hash: Hash::of(page.as_bytes()),
                media_type: "text/html".into(),
                size: page.len() as u64,
                notice_offset: Some(head.len() as u64),
            },
        ],
    };
    Mem {
        manifest,
        files,
        opens: Arc::default(),
    }
}

/// What the fake renderer was asked: the scope, the tag and the profile of each render.
#[derive(Default)]
struct Renderer {
    captures: AtomicUsize,
    renders: Mutex<Vec<(Scope, String, String)>>,
    manifest_hash: Mutex<Option<Hash>>,
    /// The opens of every artifact this renderer made.
    opens: Arc<Mutex<BTreeMap<String, usize>>>,
}

impl PublishRenderer for Renderer {
    fn capture(&self, read: &ReadState, _scope: &Scope) -> Result<RenderInputs, RdyError> {
        self.captures.fetch_add(1, Ordering::SeqCst);
        capture(read)
    }

    fn render(
        &self,
        _read: &ReadState,
        scope: &Scope,
        tag: &str,
        profile: &str,
        _inputs: &RenderInputs,
    ) -> Result<RenderedUpload, RdyError> {
        self.renders
            .lock()
            .unwrap()
            .push((scope.clone(), tag.to_string(), profile.to_string()));
        let mut artifact = page_artifact(profile);
        artifact.opens = Arc::clone(&self.opens);
        *self.manifest_hash.lock().unwrap() =
            Some(manifest_hash(&artifact.manifest, MANIFEST_RECIPE).unwrap());
        Ok(RenderedUpload {
            artifact: Box::new(artifact),
            warnings: RENDER_WARNINGS.iter().map(|w| w.to_string()).collect(),
        })
    }
}

fn run_with(
    e: &Env,
    api: &Api,
    clock: &Clock,
    wire: &Wire,
    session: &Session,
    req: PublishRequest,
    renderer: &Renderer,
) -> Result<PublishResult, RdyError> {
    PublishService::new(&e.project, &e.user_file, api, clock, wire).run(
        e.r.read(),
        session,
        req,
        renderer,
    )
}

fn run(e: &Env, wire: &Wire, req: PublishRequest) -> Result<PublishResult, RdyError> {
    run_with(
        e,
        &Api::default(),
        &Clock::at(T0),
        wire,
        &agent(),
        req,
        &Renderer::default(),
    )
}

fn triple(e: &RdyError) -> (&str, &str, &str) {
    (e.code, e.message.as_str(), e.fix.as_str())
}

fn resolved_at(e: &Env, selector: &str) -> Resolved {
    publication::resolve(&e.r.read(), &Scope::At(e.landing), selector).unwrap()
}

// ---------------------------------------------------------------------------------------------
// hpb14
// ---------------------------------------------------------------------------------------------

/// A full upload under one push id returns the hub's candidate, its page and `review: hub`,
/// and changes no byte of the project: no log record, ref, tag, config or receipt.
#[test]
fn hpb14_end_to_end_upload_returns_candidate_and_writes_no_project_record() {
    let e = env();
    let refs_before = e.r.read().reader().refs_with_prefix("").unwrap();
    let tree_before = tree(&e.project);
    let config_before = tree(e.user_file.parent().unwrap());
    let wire =
        Wire::new().with_state(|s| s.repo_id = Some(e.r.store().repo_id().unwrap().unwrap()));
    let renderer = Renderer::default();
    let mut req = standard();
    req.keep_latest = Some(false);
    let r = run_with(
        &e,
        &Api::default(),
        &Clock::at(T0),
        &wire,
        &agent(),
        req,
        &renderer,
    )
    .unwrap();

    // the candidate, as the hub made it
    assert_eq!(r.id, CANDIDATE_ID);
    assert_eq!(r.state, "candidate");
    assert_eq!(r.url, candidate_url());
    assert_eq!(r.review, "hub");
    assert_eq!(r.audience, Audience::Org, "implicit:org's audience");
    // the step order, one push id and one sync base after discovery
    let steps = wire.steps();
    assert_eq!(&steps[..3], ["discovery", "state", "known"]);
    let files_at = steps.iter().position(|s| *s == "files_known").unwrap();
    assert!(steps[3..files_at].iter().all(|s| *s == "objects") && files_at > 3);
    assert!(
        steps[files_at + 1..steps.len() - 1]
            .iter()
            .all(|s| *s == "file")
    );
    assert_eq!(
        steps.len() - files_at - 2,
        1,
        "one tar body holds both artifact files"
    );
    assert_eq!(steps.last(), Some(&"publish"));
    let calls = wire.calls();
    assert_eq!(calls[0].sync_base, None);
    let base = format!("{}{SYNC_PATH}", install());
    assert!(
        calls[1..]
            .iter()
            .all(|c| c.sync_base.as_deref() == Some(&base))
    );
    assert_eq!(r.push.len(), 26);
    assert!(
        calls[2..]
            .iter()
            .all(|c| c.push.as_deref() == Some(r.push.as_str())),
        "every upload request names the one push id"
    );
    // the record: the tag's stored name and landing, the implicit selection, the manifest
    let implicit = resolved_at(&e, "implicit:org");
    assert_eq!(r.record.tag, "v1.0.0");
    assert_eq!(r.record.landing, e.landing);
    assert_eq!(r.record.profile, None);
    assert_eq!(r.record.selection, implicit.entries);
    assert_eq!(r.record.selection_hash, implicit.selection_hash);
    assert_eq!(r.record.manifest_recipe, 1);
    assert_eq!(
        Some(r.record.manifest_hash),
        *renderer.manifest_hash.lock().unwrap()
    );
    assert_eq!(r.record.repo_id, e.r.store().repo_id().unwrap().unwrap());
    assert_eq!(r.record.render_inputs, capture(&e.r.read()).unwrap());
    let renders = renderer.renders.lock().unwrap().clone();
    assert_eq!(
        renders,
        vec![(
            Scope::At(e.landing),
            "v1.0.0".to_string(),
            "implicit:org".to_string()
        )]
    );
    // keep_latest went beside the record, unchanged
    let published = wire.published.lock().unwrap().clone();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].1, Some(false));
    assert_eq!(published[0].0["keep_latest"], json!(false));
    assert_eq!(published[0].0["site"], json!(SITE));
    // the history is the tag's: its batches carry its root
    assert!(!wire.batches.lock().unwrap().is_empty());
    let _ = e.tag_hash;

    // nothing local changed
    assert_eq!(
        e.r.read().reader().refs_with_prefix("").unwrap(),
        refs_before
    );
    let mut tree_after = tree(&e.project);
    let floor = take_floor(&mut tree_after, "hub").expect("the state step records the floor");
    let mut listed = base_state().core_features.unwrap();
    listed.sort();
    assert_eq!(floor["core_features"], json!(listed));
    assert_eq!(tree_after, tree_before, "no other project byte changed");
    assert_eq!(
        tree(e.user_file.parent().unwrap()),
        config_before,
        "no config or credential byte changed"
    );

    // absent keep_latest is absent on the wire
    let wire = Wire::new();
    run(&e, &wire, standard()).unwrap();
    let published = wire.published.lock().unwrap().clone();
    assert_eq!(published[0].1, None);
    assert!(published[0].0.get("keep_latest").is_none());
}

/// A publish reads each artifact file once for its check, and once more only while it is sent:
/// the check is not repeated before the files go up.
#[test]
fn hpb14_each_file_is_checked_once() {
    let e = env();
    let paths = ["assets/site.css", "index.html"];
    for (holds, want) in [(false, 2), (true, 1)] {
        let wire = Wire::new();
        *wire.holds_files.lock().unwrap() = holds;
        let renderer = Renderer::default();
        run_with(
            &e,
            &Api::default(),
            &Clock::at(T0),
            &wire,
            &agent(),
            standard(),
            &renderer,
        )
        .unwrap();
        let opens = renderer.opens.lock().unwrap().clone();
        let want: BTreeMap<String, usize> = paths.iter().map(|p| (p.to_string(), want)).collect();
        assert_eq!(opens, want, "hub holds the files: {holds}");
        let sent = wire.files.lock().unwrap().len();
        assert_eq!(sent, if holds { 0 } else { paths.len() });
    }
}

/// Two small files for a real tar body.
struct TwoFiles {
    files: Vec<FileIdentity>,
    bodies: Vec<std::io::Cursor<Vec<u8>>>,
}

impl FileBatch for TwoFiles {
    fn files(&self) -> &[FileIdentity] {
        &self.files
    }
    fn media_type(&self, _: usize) -> &str {
        "text/plain"
    }
    fn read(&mut self, index: usize, out: &mut [u8]) -> std::io::Result<usize> {
        self.bodies[index].read(out)
    }
}

/// A proxy's 502 page answering a write, at each write phase: the real HTTPS wire turns it into
/// the uncertain error with its status, and the publish keeps that status as a second issue
/// beside the phase's. No byte of the page reaches the error.
#[test]
fn hpb14_a_non_hub_reply_names_its_status_in_every_write_phase() {
    let e = env();
    // The record and manifest a real publish request carries.
    let done = run(&e, &Wire::new(), standard()).unwrap();
    let manifest = page_artifact("implicit:org").manifest;

    let mut server = hub_tls::Server::start();
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    fs::write(&ca, server.ca_pem()).unwrap();
    let origin = Origin::parse(server.origin()).unwrap();
    let http = HttpPublishWire::new(
        HttpHubTransport::new(OriginFence::new(origin.clone(), []).unwrap()).unwrap(),
    );
    let cx = UploadContext {
        install: origin.clone(),
        sync_base: Some(format!("{origin}{SYNC_PATH}")),
        ca_file: Some(ca),
        claim: RequestClaim::from_session(&agent()).unwrap(),
        bearer: Secret::new(access1()),
        zstd: false,
    };
    let page = b"<html><body>502 Bad Gateway from the proxy</body></html>";
    let headers = [
        "content-type: text/html".to_string(),
        format!("content-length: {}", page.len()),
        "connection: close".to_string(),
    ];
    let mut proxied = |call: &dyn Fn() -> RdyError| {
        server.reply(hub_tls::Reply::with_headers(502, &headers, page));
        server.accept_n(1);
        call()
    };
    let push = "0123456789abcdefghjkmnpqrs";
    let objects = proxied(&|| {
        let mut b = std::io::Cursor::new(b"abc".to_vec());
        http.put_objects(&cx, push, &mut b, 3).unwrap_err()
    });
    let files = proxied(&|| {
        let bodies: [&[u8]; 2] = [b"ab", b"cd"];
        let mut batch = TwoFiles {
            files: bodies
                .iter()
                .map(|b| FileIdentity {
                    hash: Hash::of(b),
                    size: b.len() as u64,
                })
                .collect(),
            bodies: bodies
                .iter()
                .map(|b| std::io::Cursor::new(b.to_vec()))
                .collect(),
        };
        http.put_files(&cx, push, &mut batch).unwrap_err()
    });
    let publish = proxied(&|| {
        http.publish(&cx, push, SITE, &done.record, &manifest, None)
            .unwrap_err()
    });

    for (phase, step, wire_error) in [
        ("objects", "objects", objects),
        ("files", "file", files),
        ("publish", "publish", publish),
    ] {
        assert_eq!(wire_error.code, E_UPSTREAM_UNCERTAIN, "{phase}");
        let wire = Wire::new().failing(step, wire_error);
        let err = run(&e, &wire, standard()).unwrap_err();
        let push = wire
            .calls()
            .iter()
            .find_map(|c| c.push.clone())
            .expect("a push id was sent");
        let fix = format!("check push {push} on the hub before publishing again");
        assert_eq!(
            triple(&err),
            (
                E_UPSTREAM_UNCERTAIN,
                "the publication upload may have completed",
                fix.as_str()
            ),
            "{phase}"
        );
        let issue = |message: String| Issue {
            severity: Severity::Error,
            code: E_UPSTREAM_UNCERTAIN,
            block: None,
            message,
            fix: fix.clone(),
        };
        assert_eq!(
            err.issues,
            vec![
                issue(format!("upload phase {phase}")),
                issue("upstream answered 502".to_string()),
            ],
            "{phase}"
        );
        let text = format!("{err:?} {}", serde_json::to_string(&err).unwrap());
        for body in ["Bad Gateway", "<html", "proxy"] {
            assert!(!text.contains(body), "{phase}: {text}");
        }
    }
}

/// The site's profile resolves at the tag, not in current canon: the tag's revision, its
/// selection and its audience, whatever canon holds now and whatever version the hub names.
#[test]
fn hpb14_site_profile_is_resolved_at_the_tag() {
    let mut e = env();
    let at_tag = resolved_at(&e, &e.ids.site.to_string());
    // canon moves on: the profile now selects both docs, for the public
    write(
        &mut e.r,
        json!([{"op": "update", "id": e.ids.site.to_string(),
            "fields": {"title": "Site now", "audience": "public", "select": [e.ids.a.to_string(), e.ids.b.to_string()]}}]),
    );
    land(&mut e.r);
    let canon = publication::resolve(&e.r.read(), &Scope::Canon, &e.ids.site.to_string()).unwrap();
    assert_ne!(canon.profile.version, at_tag.profile.version, "guard");
    assert_ne!(canon.entries, at_tag.entries, "guard");
    assert_eq!(canon.profile.audience, Audience::Public, "guard");

    for audience in [None, Some(Audience::Org)] {
        let site = e.ids.site.clone();
        let canon_version = canon.profile.version.unwrap();
        let wire = Wire::new().with_state(|s| {
            s.profile = Some(ProfileIdentity {
                id: site,
                version: canon_version,
            });
            s.audience = audience;
        });
        let renderer = Renderer::default();
        let r = run_with(
            &e,
            &Api::default(),
            &Clock::at(T0),
            &wire,
            &agent(),
            standard(),
            &renderer,
        )
        .unwrap();
        assert_eq!(
            r.record.profile,
            Some(ProfileIdentity {
                id: e.ids.site.clone(),
                version: at_tag.profile.version.unwrap(),
            }),
            "the tagged revision, not the hub's version"
        );
        assert_eq!(r.record.selection, at_tag.entries);
        assert_eq!(r.record.selection_hash, at_tag.selection_hash);
        assert_eq!(r.audience, Audience::Org, "the tagged profile's audience");
        assert_eq!(r.references, reference_summary(&at_tag.references));
        assert_eq!(
            renderer.renders.lock().unwrap().clone(),
            vec![(
                Scope::At(e.landing),
                "v1.0.0".to_string(),
                e.ids.site.to_string()
            )]
        );
        let doc_ids: Vec<&BlockId> = r.inventory.docs.iter().map(|d| &d.id).collect();
        assert_eq!(doc_ids, vec![&e.ids.a], "the tagged selection's docs");
    }
}

/// Each refusal before upload stops at its own step: request checks and settings send nothing;
/// a repo, audience or public reference refusal stops after state, before any render or upload.
#[test]
fn hpb14_wrong_remote_project_or_public_reference_stops_before_upload() {
    let e = env();
    let other_repo = RepoId::new();
    let long_tag = "v".repeat(1_048_577);
    let profile = |id: &BlockId| {
        let id = id.clone();
        move |s: &mut PublishState| {
            s.profile = Some(ProfileIdentity {
                id,
                version: Hash::of(b"any"),
            });
        }
    };
    type Setup = Box<dyn FnOnce(&mut PublishState)>;
    let none: fn() -> Setup = || Box::new(|_| {});
    type Case<'s> = (
        &'s str,
        PublishRequest,
        Setup,
        (String, String, String),
        Vec<&'s str>,
    );
    let cases: Vec<Case> = vec![
        (
            "missing remote",
            request("v1.0.0", "nowhere", SITE),
            none(),
            (
                E_NOT_FOUND.into(),
                "remote nowhere does not exist".into(),
                "list the remotes, then pass a listed name".into(),
            ),
            vec![],
        ),
        (
            "share remote",
            request("v1.0.0", "shared", SITE),
            none(),
            (
                E_BAD_INPUT.into(),
                "remote shared is not a publish remote".into(),
                "set its mode to publish, or choose a publish remote".into(),
            ),
            vec![],
        ),
        (
            "remote name",
            request("v1.0.0", "-bad", SITE),
            none(),
            (
                E_BAD_INPUT.into(),
                BAD_REMOTE_NAME_MESSAGE.into(),
                BAD_REMOTE_NAME_FIX.into(),
            ),
            vec![],
        ),
        (
            "site name",
            request("v1.0.0", "hub", "-docs"),
            none(),
            (
                E_BAD_INPUT.into(),
                "the site name is invalid".into(),
                "use 1 to 64 letters, digits, underscores or hyphens, starting with a letter or digit".into(),
            ),
            vec![],
        ),
        (
            "long site name",
            request("v1.0.0", "hub", &"d".repeat(65)),
            none(),
            (
                E_BAD_INPUT.into(),
                "the site name is invalid".into(),
                "use 1 to 64 letters, digits, underscores or hyphens, starting with a letter or digit".into(),
            ),
            vec![],
        ),
        (
            "tag bound",
            request(&long_tag, "hub", SITE),
            none(),
            (
                E_LIMIT.into(),
                "upload tag exceeds 1048576 bytes".into(),
                "reduce the tag name to the stated limit".into(),
            ),
            vec![],
        ),
        (
            "missing tag",
            request("v9.9.9", "hub", SITE),
            none(),
            (
                E_NOT_FOUND.into(),
                "no version v9.9.9".into(),
                "list versions with rdy tags".into(),
            ),
            vec![],
        ),
        (
            "another project",
            standard(),
            Box::new(move |s: &mut PublishState| s.repo_id = Some(other_repo)),
            (
                E_REPO_MISMATCH.into(),
                "the remote holds another source project".into(),
                "choose a remote for this project".into(),
            ),
            vec!["discovery", "state"],
        ),
        (
            "audience",
            standard(),
            Box::new(move |s: &mut PublishState| s.audience = Some(Audience::Public)),
            (
                E_BAD_INPUT.into(),
                "the tagged profile audience does not match the site".into(),
                "ask an owner to create a site for this audience".into(),
            ),
            vec!["discovery", "state"],
        ),
        (
            "explicit audience",
            standard(),
            {
                let set = profile(&e.ids.press);
                Box::new(move |s: &mut PublishState| {
                    set(s);
                    s.audience = Some(Audience::Org);
                })
            },
            (
                E_BAD_INPUT.into(),
                "the tagged profile audience does not match the site".into(),
                "ask an owner to create a site for this audience".into(),
            ),
            vec!["discovery", "state"],
        ),
        (
            "public reference",
            standard(),
            Box::new(profile(&e.ids.leak)),
            (E_PUBLICATION_REFERENCE.into(), String::new(), String::new()),
            vec!["discovery", "state"],
        ),
    ];
    for (name, req, setup, want, steps) in cases {
        let wire = Wire::new();
        setup(&mut wire.state.lock().unwrap());
        let api = Api::default();
        let renderer = Renderer::default();
        let err =
            run_with(&e, &api, &Clock::at(T0), &wire, &agent(), req, &renderer).expect_err(name);
        if want.0 == E_PUBLICATION_REFERENCE {
            assert_eq!(err.code, E_PUBLICATION_REFERENCE, "{name}: {err:?}");
        } else {
            assert_eq!(
                triple(&err),
                (want.0.as_str(), want.1.as_str(), want.2.as_str()),
                "{name}"
            );
        }
        assert_eq!(wire.steps(), steps, "{name}: the requests made");
        assert_eq!(
            renderer.captures.load(Ordering::SeqCst),
            0,
            "{name}: no capture"
        );
        assert!(
            renderer.renders.lock().unwrap().is_empty(),
            "{name}: no render"
        );
        assert!(
            wire.batches.lock().unwrap().is_empty(),
            "{name}: no history"
        );
        assert!(
            wire.published.lock().unwrap().is_empty(),
            "{name}: no publish"
        );
        assert!(api.ops().is_empty(), "{name}: access was current");
    }

    // the same project, the cleared public profile and the matching audience pass
    let wire = Wire::new().with_state(|s| {
        profile(&e.ids.press)(s);
        s.audience = Some(Audience::Public);
        s.repo_id = Some(e.r.store().repo_id().unwrap().unwrap());
    });
    let r = run(&e, &wire, standard()).unwrap();
    assert_eq!(r.audience, Audience::Public);
}

/// Each request gets current access right before it is sent: an expiry mid-upload renews the
/// token once, every later request carries the new one, and every request carries the same
/// bound claim.
#[test]
fn hpb14_each_request_uses_current_access_and_the_same_claim() {
    let e = env();
    let clock = Arc::new(Clock::at(T0));
    let api = Api::default();
    api.reply("Metadata", meta()).reply("Refresh", refreshed());
    let wire = Wire::new();
    let later = Arc::clone(&clock);
    let mut moved = false;
    wire.on_step(move |step| {
        if step == "objects" && !moved {
            moved = true;
            // the token now has less than a minute left
            later.0.store(T0 + HOUR_MS - 30_000, Ordering::SeqCst);
        }
    });
    // a person's session: the claim is bound to the account's handle
    let person = Session::human("human:founder".into(), Role::Writer).unwrap();
    let r = run_with(
        &e,
        &api,
        &clock,
        &wire,
        &person,
        standard(),
        &Renderer::default(),
    )
    .unwrap();
    assert_eq!(r.state, "candidate");
    assert_eq!(api.ops(), ["Metadata", "Refresh"], "one renewal");
    let calls = wire.calls();
    let first_objects = calls.iter().position(|c| c.step == "objects").unwrap();
    for (i, c) in calls.iter().enumerate() {
        let want = if i <= first_objects {
            access1()
        } else {
            access2()
        };
        assert_eq!(
            c.bearer, want,
            "request {i} ({}) carries current access",
            c.step
        );
        assert_eq!(
            c.claim, calls[0].claim,
            "request {i} ({}): one claim",
            c.step
        );
    }
    assert_eq!(
        calls[0].claim.actor,
        format!("human:{HANDLE}"),
        "bound to the handle"
    );
    assert!(
        calls
            .iter()
            .skip(first_objects + 1)
            .any(|c| c.step == "publish")
    );
    let now = held(&e);
    assert_eq!(
        now.access_token.expose(),
        access2(),
        "the renewal was saved"
    );
}

/// How long either side of the race harness waits for the other before it fails the test.
const RACE_LIMIT: Duration = Duration::from_secs(120);

/// What the publish thread tells the race harness.
enum Race {
    /// The run is held at the request.
    Reached,
    /// The run returned, or panicked.
    Ended(Box<std::thread::Result<Result<PublishResult, RdyError>>>),
}

/// Runs the standard publish on its own thread and holds it at the first `during` request
/// while `between` runs on this thread, then lets it go on, and returns the run's outcome.
/// Every wait is bounded by [`RACE_LIMIT`], and a run that ends before `during` fails the test
/// at once with its outcome, so a broken run cannot hold the test binary.
fn hold_at(
    e: &mut Env,
    wire: &Arc<Wire>,
    during: &'static str,
    between: impl FnOnce(&mut Env),
) -> Result<PublishResult, RdyError> {
    let (events, seen) = mpsc::channel::<Race>();
    let (go, resume) = mpsc::channel::<()>();
    let reached = events.clone();
    let mut held_once = false;
    wire.on_step(move |step| {
        if step == during && !held_once {
            held_once = true;
            reached
                .send(Race::Reached)
                .expect("the race harness waits for the held request");
            match resume.recv_timeout(RACE_LIMIT) {
                Ok(()) => {}
                // the test failed while the run was held; it reports its own failure
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("held at {during}: the test stopped before it let the run go on")
                }
                Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                    "held at {during}: the test did not let the run go on within {RACE_LIMIT:?}"
                ),
            }
        }
    });
    let read = e.r.read();
    let (project, user_file) = (e.project.clone(), e.user_file.clone());
    let wire = Arc::clone(wire);
    // not a scoped thread: a run stuck past RACE_LIMIT must not hold the test at the scope's join
    std::thread::spawn(move || {
        let (api, clock) = (Api::default(), Clock::at(T0));
        let outcome = panic::catch_unwind(AssertUnwindSafe(|| {
            PublishService::new(&project, &user_file, &api, &clock, &*wire).run(
                read,
                &agent(),
                standard(),
                &Renderer::default(),
            )
        }));
        let _ = events.send(Race::Ended(Box::new(outcome)));
    });
    let next = |what: &str| {
        seen.recv_timeout(RACE_LIMIT).unwrap_or_else(|e| {
            panic!("held at {during}: no {what} within {RACE_LIMIT:?} ({e}); the run is stuck")
        })
    };
    match next("held request") {
        Race::Reached => {}
        Race::Ended(outcome) => match *outcome {
            Ok(outcome) => panic!("the run ended before it reached {during}: {outcome:?}"),
            Err(p) => panic!(
                "the run ended before it reached {during}: it panicked: {}",
                panic_text(&*p)
            ),
        },
    }
    between(e);
    go.send(()).expect("the held run waits to go on");
    match next("end of the run") {
        Race::Ended(outcome) => match *outcome {
            Ok(outcome) => outcome,
            Err(p) => panic::resume_unwind(p),
        },
        Race::Reached => unreachable!("the run is held once"),
    }
}

/// The text of a panic payload.
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_else(|| "a panic without text".into())
}

/// A redaction applied while the upload runs stops it before its next phase: no later request
/// and no publish is sent, and no success is returned. A redaction that lands while the publish
/// request is in flight returns no success either, though the hub answered with a valid
/// candidate: the refusal keeps the push id, since the candidate may exist, and nothing is
/// sent again.
#[test]
fn hpb14_redaction_between_phases_aborts_before_publish() {
    for during in ["objects", "file", "publish"] {
        let mut e = env();
        let wire = Arc::new(Wire::new());
        let target = e.ids.b.to_string();
        let outcome = hold_at(&mut e, &wire, during, |e| redact(&mut e.r, &[target]));
        let err = outcome.expect_err(during);
        assert_eq!(err.code, E_REDACTED_STATE, "{during}: {err:?}");
        let steps = wire.steps();
        let at = steps.iter().position(|s| *s == during).unwrap();
        if during == "publish" {
            let push = wire
                .calls()
                .iter()
                .find_map(|c| c.push.clone())
                .expect("a push id was sent");
            assert_eq!(
                err.issues,
                vec![Issue {
                    severity: Severity::Error,
                    code: E_UPSTREAM_UNCERTAIN,
                    block: None,
                    message: "upload phase publish".into(),
                    fix: format!("check push {push} on the hub before publishing again"),
                }],
                "the refusal keeps the push id"
            );
            assert_eq!(
                &steps[at..],
                ["publish"],
                "publish is sent once and nothing after it: {steps:?}"
            );
            continue;
        }
        assert!(
            !steps.contains(&"publish"),
            "{during}: no publish after a redaction: {steps:?}"
        );
        match during {
            "objects" => assert_eq!(&steps[at + 1..], [] as [&str; 0], "no files phase"),
            _ => assert_eq!(steps.iter().filter(|s| **s == "file").count(), 1),
        }
    }
}

/// The race harness never outwaits a run that ends before the held request: it returns
/// that outcome (a failed run here) at once, so a broken run fails the test and does not hold
/// the test binary for hours (the M3a gate hangs).
#[test]
fn hpb14_the_race_harness_returns_when_the_run_ends_before_the_held_request() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut e = env();
        let wire = Arc::new(Wire::new().failing("state", upstream_transport()));
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hold_at(&mut e, &wire, "objects", |_| {
                panic!("the run never reached objects, so nothing runs between")
            })
        }));
        let _ = tx.send(outcome.map(|o| o.map(|_| ()).map_err(|e| e.code)));
    });
    let outcome = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the race harness returns within 30 s when the run ends before the held request");
    let refused = outcome.expect_err("hold_at reports a run that ended early as a panic");
    let text = panic_text(&*refused);
    assert!(
        text.contains("ended before it reached objects") && text.contains(E_UPSTREAM_TRANSPORT),
        "the panic names the held request and the run's outcome: {text}"
    );
}

/// The race harness never outwaits a step between the held request and its release that fails:
/// the held run is let go, and the failure (a panic of the redaction here) reaches the test at
/// once. The M3a gates hung here when `redact` failed while the run was held.
#[test]
fn hpb14_the_race_harness_returns_when_the_step_between_fails() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut e = env();
        let wire = Arc::new(Wire::new());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            hold_at(&mut e, &wire, "objects", |_| panic!("the redaction failed"))
        }));
        let _ = tx.send(outcome.map(|o| o.map(|_| ()).map_err(|e| e.code)));
    });
    let outcome = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the race harness returns within 30 s when the step between fails");
    let refused = outcome.expect_err("the failure of the step between reaches the test");
    let text = panic_text(&*refused);
    assert_eq!(text, "the redaction failed", "the step's own panic");
}

/// A lost publish reply, or a reply that breaks the candidate contract, may mean the candidate
/// exists: the push id is kept in the uncertainty and nothing is sent again. A lost write in an
/// earlier phase names that phase; a failed read stays a transport failure.
#[test]
fn hpb14_lost_publish_reply_preserves_push_and_never_retries() {
    let e = env();
    let check = |wire: &Wire, phase: &str, step: &str| {
        let err = run(&e, wire, standard()).unwrap_err();
        let push = wire
            .calls()
            .iter()
            .find_map(|c| c.push.clone())
            .expect("a push id was sent");
        let fix = format!("check push {push} on the hub before publishing again");
        assert_eq!(
            triple(&err),
            (
                E_UPSTREAM_UNCERTAIN,
                "the publication upload may have completed",
                fix.as_str()
            ),
            "{phase}"
        );
        assert_eq!(
            err.issues,
            vec![Issue {
                severity: Severity::Error,
                code: E_UPSTREAM_UNCERTAIN,
                block: None,
                message: format!("upload phase {phase}"),
                fix: fix.clone(),
            }],
            "{phase}"
        );
        assert!(
            wire.calls()
                .iter()
                .filter_map(|c| c.push.as_deref())
                .all(|p| p == push),
            "{phase}: one push id"
        );
        assert_eq!(
            wire.steps().iter().filter(|s| **s == step).count(),
            1,
            "{phase}: {step} sent once"
        );
        assert_eq!(
            wire.steps().last(),
            Some(&step),
            "{phase}: nothing after it"
        );
    };
    check(
        &Wire::new().failing("publish", upstream_uncertain()),
        "publish",
        "publish",
    );
    check(
        &Wire::new().failing("objects", upstream_uncertain()),
        "objects",
        "objects",
    );
    let wire = Wire::new().failing("file", upstream_uncertain());
    check(&wire, "files", "file");
    for url in [
        format!("http://{}/app/c", install().trim_start_matches("https://")),
        format!("{}/app/c", other_install()),
        format!(
            "https://user@{}/app/c",
            install().trim_start_matches("https://")
        ),
        format!("{}/app/c#review", install()),
        "/app/c".to_string(),
    ] {
        let wire = Wire::new();
        wire.candidate.lock().unwrap().url = url;
        check(&wire, "publish", "publish");
    }

    // a failed read is no uncertainty
    let wire = Wire::new().failing("state", upstream_transport());
    let err = run(&e, &wire, standard()).unwrap_err();
    assert_eq!(triple(&err), triple(&upstream_transport()));
    assert!(err.issues.is_empty());
    assert_eq!(wire.steps(), ["discovery", "state"]);
    let wire = Wire::new().failing("files_known", upstream_transport());
    let err = run(&e, &wire, standard()).unwrap_err();
    assert_eq!(err.code, E_UPSTREAM_TRANSPORT);
    assert_eq!(wire.steps().last(), Some(&"files_known"));
}

/// The result names the hub as the review and gives a bounded local inventory: never a first
/// publication, a baseline or a disclosure comparison.
#[test]
fn hpb14_result_never_claims_a_missing_baseline_is_first() {
    let mut e = env();
    let extra = 205;
    let ops: Vec<Value> = (0..extra)
        .map(|i| json!({"op": "create", "type": "doc", "fields": {"name": format!("n{i:03}"), "title": format!("N {i}"), "doc_type": "page"}}))
        .collect();
    write(&mut e.r, Value::Array(ops));
    let blob = e.r.store_mut().put_blob(b"figure bytes").unwrap();
    write(
        &mut e.r,
        json!([{"op": "create", "type": "figure", "parent": e.ids.a.to_string(),
            "fields": {"blob": blob.to_string(), "media_type": "application/octet-stream", "alt": "fig"}}]),
    );
    land(&mut e.r);
    let (_, landing) = tag(&mut e.r, "v1.1.0");
    let resolved = publication::resolve(&e.r.read(), &Scope::At(landing), "implicit:org").unwrap();
    assert!(resolved.docs.len() > INVENTORY_ROWS, "guard");
    let wire = Wire::new();
    let r = run(&e, &wire, request("v1.1.0", "hub", SITE)).unwrap();
    let v = result_json(&r).unwrap();
    let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
    let mut want = vec![
        "id",
        "state",
        "url",
        "push",
        "audience",
        "record",
        "references",
        "inventory",
        "warnings",
        "render_warnings",
        "review",
    ];
    want.sort();
    let mut sorted = keys.clone();
    sorted.sort();
    assert_eq!(sorted, want);
    assert_eq!(v["review"], "hub");
    assert_eq!(v["state"], "candidate");
    assert_eq!(v["audience"], "org");
    let inv = v["inventory"].as_object().unwrap();
    let mut inv_keys: Vec<&str> = inv.keys().map(String::as_str).collect();
    inv_keys.sort();
    assert_eq!(
        inv_keys,
        [
            "attachments",
            "attachments_omitted",
            "docs",
            "docs_omitted",
            "selection_count"
        ]
    );
    assert_eq!(inv["docs"].as_array().unwrap().len(), INVENTORY_ROWS);
    assert_eq!(
        inv["docs_omitted"],
        json!(resolved.docs.len() - INVENTORY_ROWS)
    );
    assert_eq!(inv["selection_count"], json!(resolved.entries.len()));
    assert_eq!(inv["attachments_omitted"], json!(0));
    let first_doc = &inv["docs"][0];
    let d = &resolved.docs[0];
    assert_eq!(
        *first_doc,
        json!({"id": d.id.to_string(), "path": d.path, "digest": d.digest.to_string(), "redacted": d.redacted})
    );
    let att = &inv["attachments"][0];
    let a = &resolved.attachments[0];
    assert_eq!(
        *att,
        json!({"block": a.block.to_string(), "home_doc": a.home_doc.to_string(), "blob": a.blob.to_string(), "available": true})
    );
    let hex = att["blob"].as_str().unwrap();
    assert!(
        hex.len() == 64
            && hex
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    );
    let docs: Vec<String> = inv["docs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap().to_string())
        .collect();
    let want_docs: Vec<String> = resolved.docs[..INVENTORY_ROWS]
        .iter()
        .map(|d| d.id.to_string())
        .collect();
    assert_eq!(docs, want_docs, "the first rows in the resolution's order");
    // the record as sent, lowercase hashes; no key outside it claims a baseline
    assert_eq!(
        v["record"]["selection"].as_array().unwrap().len(),
        resolved.entries.len()
    );
    assert_eq!(v["record"]["landing"], json!(landing.to_string()));
    assert_eq!(v["record"]["profile"], Value::Null);
    fn keys_of(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                for (k, x) in m {
                    out.push(k.clone());
                    keys_of(x, out);
                }
            }
            Value::Array(a) => a.iter().for_each(|x| keys_of(x, out)),
            _ => {}
        }
    }
    let mut all = Vec::new();
    for (k, x) in v.as_object().unwrap() {
        if k != "record" {
            keys_of(x, &mut all);
        }
    }
    for word in [
        "first",
        "baseline",
        "previous",
        "added",
        "comparison",
        "disclosure",
        "new",
    ] {
        assert!(!all.iter().any(|k| k.contains(word)), "{word} in {all:?}");
    }
}

/// Settings warnings are kept in first-seen order with exact repeats removed, the renderer's
/// warnings unchanged in theirs; a failure carries the same warnings as issues, and a refused
/// actor claim adds the handle warning without sending anything again.
#[test]
fn hpb14_warnings_survive_success_and_failure() {
    let mut e = env_with("hub:\n  bogus: 1\n  other: 2\n");
    // the same unknown setting in the project's own config: the same issue again
    let project_cfg = e.project.join(".rdy.yaml");
    let mut text = fs::read_to_string(&project_cfg).unwrap();
    text.push_str("hub:\n  bogus: 1\n");
    fs::write(&project_cfg, text).unwrap();
    let settings = HubConfig::load(Some(&e.project), Some(&e.user_file)).unwrap();
    assert!(
        settings.warnings.len() >= 2,
        "guard: {:?}",
        settings.warnings
    );
    let mut once: Vec<Issue> = Vec::new();
    for w in &settings.warnings {
        if !once.contains(w) {
            once.push(w.clone());
        }
    }
    assert!(
        once.len() < settings.warnings.len(),
        "guard: an exact repeat"
    );

    let r = run(&e, &Wire::new(), standard()).unwrap();
    assert_eq!(r.warnings, once, "first seen, each once");
    assert_eq!(
        r.render_warnings, RENDER_WARNINGS,
        "the renderer's, in its order"
    );

    // a failure: the same warnings, as issues after the error's own
    let wire = Wire::new().failing("state", upstream_transport());
    let err = run(&e, &wire, standard()).unwrap_err();
    assert_eq!(err.issues, once);
    let err = run(&e, &Wire::new(), request("v1.0.0", "shared", SITE)).unwrap_err();
    assert_eq!(err.code, E_BAD_INPUT);
    assert_eq!(err.issues, once, "a settings refusal carries them too");
    let err = run(&e, &Wire::new(), request("v1.0.0", "nowhere", SITE)).unwrap_err();
    assert_eq!(err.issues, once);
    // an uncertain upload: its one phase issue, then the warnings
    let wire = Wire::new().failing("publish", upstream_uncertain());
    let err = run(&e, &wire, standard()).unwrap_err();
    assert_eq!(err.issues.len(), 1 + once.len());
    assert_eq!(err.issues[0].message, "upload phase publish");
    assert_eq!(&err.issues[1..], once.as_slice());

    // a refused actor claim: /me once, the handle warning, the original refusal, no resend
    let person = Session::human("human:founder".into(), Role::Writer).unwrap();
    let refusal = RdyError::new("E_HUB_ACTOR_CLAIM", "the hub's message", "the hub's fix");
    let wire = Wire::new().failing("objects", refusal.clone());
    let api = Api::default();
    api.reply(
        "Me",
        Ok(HubReply::Me(MeReply {
            account: ACCOUNT.into(),
            handle: NEW_HANDLE.into(),
        })),
    );
    let err = run_with(
        &e,
        &api,
        &Clock::at(T0),
        &wire,
        &person,
        standard(),
        &Renderer::default(),
    )
    .unwrap_err();
    assert_eq!(triple(&err), triple(&refusal), "the original refusal");
    assert_eq!(api.ops(), ["Me"]);
    assert_eq!(wire.steps().iter().filter(|s| **s == "objects").count(), 1);
    assert_eq!(wire.steps().last(), Some(&"objects"), "nothing sent again");
    assert_eq!(&err.issues[..once.len()], once.as_slice());
    let handle: Vec<&Issue> = err.issues[once.len()..].iter().collect();
    assert_eq!(handle.len(), 1, "{:?}", err.issues);
    assert_eq!(handle[0].code, W_UPSTREAM_HANDLE_CHANGED);
    assert_eq!(held(&e).handle, NEW_HANDLE);
    e.r.invalidate();
}

/// An engine that runs without a daemon has no publisher: it refuses and names both ways on.
#[test]
fn hpb14_an_engine_without_a_daemon_refuses_to_publish() {
    let dir = tempfile::tempdir().unwrap();
    let local = rdy_engine::engine::Local::new(Rdy::init(dir.path(), "rdy-standard").unwrap());
    let err = local.publish(standard(), &agent()).unwrap_err();
    assert_eq!(
        triple(&err),
        (
            E_BAD_INPUT,
            "rdy_publish runs in the daemon, and this session runs without one",
            "drop --no-daemon, or run rdy publish <tag> --to <remote> --site <site>"
        )
    );
}

/// The request is strict: unknown keys and a `keep_latest` that is not a boolean or null are
/// refused; absent and null are both no value.
#[test]
fn hpb14_the_request_is_strict_and_keep_latest_is_optional() {
    let parse = |v: Value| serde_json::from_value::<PublishRequest>(v);
    let base = json!({"tag": "v1.0.0", "to": "hub", "site": SITE});
    assert_eq!(parse(base.clone()).unwrap().keep_latest, None);
    let mut with = base.clone();
    with["keep_latest"] = Value::Null;
    assert_eq!(parse(with.clone()).unwrap().keep_latest, None);
    with["keep_latest"] = json!(true);
    assert_eq!(parse(with.clone()).unwrap().keep_latest, Some(true));
    with["keep_latest"] = json!(false);
    assert_eq!(parse(with.clone()).unwrap().keep_latest, Some(false));
    for bad in [json!("true"), json!(1), json!([]), json!({})] {
        with["keep_latest"] = bad.clone();
        assert!(parse(with.clone()).is_err(), "{bad}");
    }
    let mut extra = base.clone();
    extra["audience"] = json!("public");
    assert!(parse(extra).is_err(), "no caller audience");
    let mut extra = base;
    extra["profile"] = json!("implicit:org");
    assert!(parse(extra).is_err(), "no caller profile");
}

// ---------------------------------------------------------------------------------------------
// upfast: zstd put bodies and publish resume (D-SEGWK)
// ---------------------------------------------------------------------------------------------

/// The state reply's `zstd: true` reaches the context of every request after the state step
/// (the wire compresses only the objects and files bodies; hpb7's upfast tests pin that), and
/// discovery and state go without it. The batches and the files are the same with zstd and
/// without, since the limits count the bytes before compression.
#[test]
fn upfast_zstd_reaches_only_the_put_steps_and_leaves_the_plan_unchanged() {
    let e = env();
    let small = |s: &mut PublishState| s.batch_records = 3;
    let plain = Wire::new().with_state(small);
    run(&e, &plain, standard()).unwrap();
    let zstd = Wire::new().with_state(|s| {
        small(s);
        s.zstd = true;
    });
    run(&e, &zstd, standard()).unwrap();
    assert!(plain.calls().iter().all(|c| !c.zstd));
    for c in zstd.calls() {
        assert_eq!(
            c.zstd,
            !matches!(c.step, "discovery" | "state"),
            "{}",
            c.step
        );
    }
    assert_eq!(plain.steps(), zstd.steps());
    assert!(
        zstd.steps().iter().filter(|s| **s == "objects").count() > 1,
        "several batches"
    );
    assert_eq!(
        *plain.batches.lock().unwrap(),
        *zstd.batches.lock().unwrap()
    );
    assert_eq!(*plain.files.lock().unwrap(), *zstd.files.lock().unwrap());
}

/// Where a stopped publish keeps its push id: the project's local state, outside the log.
fn resume_file(e: &Env) -> PathBuf {
    e.project.join(".rdy").join("publish-resume.json")
}

/// The one push id every upload request of `wire` named.
#[track_caller]
fn push_of(wire: &Wire) -> String {
    let pushes: std::collections::BTreeSet<String> =
        wire.calls().into_iter().filter_map(|c| c.push).collect();
    assert_eq!(pushes.len(), 1, "one push id: {pushes:?}");
    pushes.into_iter().next().unwrap()
}

/// A run of `req` that stops at the objects step; its push id.
fn stopped(e: &Env, req: PublishRequest) -> String {
    let wire = Wire::new().failing("objects", upstream_uncertain());
    let err = run(e, &wire, req).unwrap_err();
    assert_eq!(err.code, E_UPSTREAM_UNCERTAIN);
    push_of(&wire)
}

/// The hub's refusal of a write, as the real wire reads it: a 409 hub error object.
fn hub_refusal(e: &Env) -> RdyError {
    hub_refusal_of(e, 409, "E_HUB_SITE_AUDIENCE", None)
}

/// The hub's refusal `code` at `status`, with `retry_after` when given, as the real wire reads
/// it from a publish reply.
fn hub_refusal_of(e: &Env, status: u16, code: &str, retry_after: Option<u64>) -> RdyError {
    let done = run(e, &Wire::new(), standard()).unwrap();
    let manifest = page_artifact("implicit:org").manifest;
    let mut server = hub_tls::Server::start();
    let dir = private_dir();
    let ca = dir.path().join("ca.pem");
    fs::write(&ca, server.ca_pem()).unwrap();
    let origin = Origin::parse(server.origin()).unwrap();
    let http = HttpPublishWire::new(
        HttpHubTransport::new(OriginFence::new(origin.clone(), []).unwrap()).unwrap(),
    );
    let cx = UploadContext {
        install: origin.clone(),
        sync_base: Some(format!("{origin}{SYNC_PATH}")),
        ca_file: Some(ca),
        claim: RequestClaim::from_session(&agent()).unwrap(),
        bearer: Secret::new(access1()),
        zstd: false,
    };
    let mut body = json!({"code": code, "message": "the hub refused it",
        "fix": "do what the code says", "request_id": "req_00000000000000000000000009",
        "issues": []});
    if let Some(n) = retry_after {
        body["retry_after"] = json!(n);
    }
    server.reply(hub_tls::Reply::json(status, &body.to_string()));
    server.accept_n(1);
    let push = "0123456789abcdefghjkmnpqrs";
    let refused = http
        .publish(&cx, push, SITE, &done.record, &manifest, None)
        .unwrap_err();
    assert_eq!(refused.code, code);
    assert_eq!(server.finish(), 0);
    refused
}

/// A publish that stops before its publish write keeps its push id, with the remote, the hub
/// repo, the root tag and the redaction epoch, in the project's local state and not in the log:
/// written before the first known request. The next publish of the same tag to the same remote
/// and repo at the same epoch names that push id, until a reply to the publish write.
#[test]
fn upfast_a_stopped_publish_resumes_under_its_push_id() {
    let e = env();
    let path = resume_file(&e);
    let refs_before = e.r.read().reader().refs_with_prefix("").unwrap();
    let store_before = store_tree(&e.project);

    // the record is in place when the first known request goes
    let wire = Wire::new().failing("known", upstream_transport());
    let seen: Arc<Mutex<Option<Option<Vec<u8>>>>> = Arc::default();
    {
        let (path, seen) = (path.clone(), Arc::clone(&seen));
        wire.on_step(move |step| {
            let mut seen = seen.lock().unwrap();
            if step == "known" && seen.is_none() {
                *seen = Some(fs::read(&path).ok());
            }
        });
    }
    assert_eq!(
        run(&e, &wire, standard()).unwrap_err().code,
        E_UPSTREAM_TRANSPORT
    );
    let first = push_of(&wire);
    let at_known = seen.lock().unwrap().clone().expect("known was sent");
    let at_known = String::from_utf8(at_known.expect("the record was written first")).unwrap();
    assert!(at_known.contains(&first), "{at_known}");

    // every transport failure, lost reply or rdy-side stop before the publish write keeps it
    let refusal = hub_refusal(&e);
    assert!(!path.exists(), "the publish reply cleared it");
    let wire = Wire::new().failing("known", upstream_transport());
    run(&e, &wire, standard()).unwrap_err();
    let first = push_of(&wire);
    for (step, failure) in [
        ("known", upstream_uncertain()),
        ("objects", upstream_uncertain()),
        ("objects", upstream_transport()),
        ("files_known", upstream_transport()),
        ("file", upstream_uncertain()),
        // a publish request certainly not sent
        ("publish", upstream_transport()),
    ] {
        let wire = Wire::new().failing(step, failure);
        run(&e, &wire, standard()).unwrap_err();
        assert_eq!(push_of(&wire), first, "{step}");
        assert!(path.exists(), "{step}");
    }
    let _ = refusal;
    // the record is local state: no log record, ref or store byte changed
    assert_eq!(
        e.r.read().reader().refs_with_prefix("").unwrap(),
        refs_before
    );
    assert_eq!(store_tree(&e.project), store_before);

    // the next whole publish resumes it, and its reply clears it
    let wire = Wire::new();
    let done = run(&e, &wire, standard()).unwrap();
    assert_eq!(done.push, first);
    assert_eq!(push_of(&wire), first);
    assert!(!path.exists());
    let wire = Wire::new();
    let next = run(&e, &wire, standard()).unwrap();
    assert_ne!(
        next.push, first,
        "a finished publish leaves nothing to resume"
    );
}

/// A reply to the publish write clears the record: the candidate, the hub's refusal, and a
/// reply that breaks the candidate contract. So does `E_UPSTREAM_UNCERTAIN` on that write, and
/// the error still names the push id. The publish after each takes a new push id.
#[test]
fn upfast_a_publish_reply_or_an_uncertain_publish_write_clears_the_record() {
    let e = env();
    let path = resume_file(&e);
    let refusal = hub_refusal(&e);
    let outside = Wire::new();
    outside.candidate.lock().unwrap().url = format!("{}/app/c", other_install());
    let cases: [(&str, Wire); 4] = [
        ("the candidate", Wire::new()),
        ("the hub's refusal", Wire::new().failing("publish", refusal)),
        ("a reply outside the contract", outside),
        (
            "an uncertain write",
            Wire::new().failing("publish", upstream_uncertain()),
        ),
    ];
    for (case, wire) in cases {
        let kept = stopped(&e, standard());
        assert!(path.exists(), "{case}");
        let r = run(&e, &wire, standard());
        assert_eq!(push_of(&wire), kept, "{case}: resumed");
        assert!(!path.exists(), "{case}: cleared");
        if let Err(err) = r
            && err.code == E_UPSTREAM_UNCERTAIN
        {
            assert!(err.fix.contains(&kept), "{case}: {err:?}");
        }
        let wire = Wire::new();
        assert_ne!(run(&e, &wire, standard()).unwrap().push, kept, "{case}");
    }
}

/// Another tag, another remote, another hub repo or another redaction epoch takes a new push id
/// and replaces the record, so the publish after it does not resume the first.
#[test]
fn upfast_another_tag_remote_repo_or_epoch_takes_a_new_push_id() {
    let mut e = env();
    let path = resume_file(&e);
    tag(&mut e.r, "v1.1.0");
    RemoteService::new(&e.project, &e.user_file)
        .add(
            "second",
            &second_remote(),
            RemoteMode::Publish,
            RemoteLevel::Project,
        )
        .unwrap();
    let v1 = standard();
    let v11 = request("v1.1.0", "hub", SITE);
    let second = request("v1.0.0", "second", SITE);

    // another tag, then the first again
    let a = stopped(&e, v1.clone());
    assert_eq!(stopped(&e, v1.clone()), a, "the same publish resumes");
    let b = stopped(&e, v11.clone());
    assert_ne!(b, a, "another tag");
    let c = stopped(&e, v1.clone());
    assert!(c != a && c != b, "the record was replaced");
    // another remote, then the first again
    let d = stopped(&e, second.clone());
    assert_ne!(d, c, "another remote");
    let f = stopped(&e, v1.clone());
    assert!(f != c && f != d);

    // another hub repo, then another epoch, as the record names them
    let edit = |member: &str, value: Value| {
        let mut v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert!(v.get(member).is_some(), "{member}: {v}");
        v[member] = value;
        fs::write(&path, serde_json::to_vec(&v).unwrap()).unwrap();
    };
    let g = stopped(&e, v1.clone());
    assert_eq!(g, f);
    edit("repo_id", json!(RepoId([7; 16]).to_string()));
    let h = stopped(&e, v1.clone());
    assert_ne!(h, g, "another hub repo");
    let v: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit("epoch", json!(v["epoch"].as_u64().unwrap() + 1));
    let i = stopped(&e, v1.clone());
    assert_ne!(i, h, "another epoch");

    // a real redaction moves the epoch
    assert_eq!(stopped(&e, v1.clone()), i);
    let target = e.ids.b.to_string();
    redact(&mut e.r, &[target]);
    let j = stopped(&e, v1.clone());
    assert_ne!(j, i, "a redaction landed since");
    assert_eq!(stopped(&e, v1), j);
}

/// D-YXX9Y: the hub's refusal of a known or put request removes the record, and the run still
/// stops with the hub's code; the next publish takes a new push id. A transport failure or a
/// lost reply at the same step keeps it.
#[test]
fn upfast_a_hub_refusal_at_known_or_put_clears_the_record() {
    let e = env();
    let path = resume_file(&e);
    let refusal = hub_refusal(&e);
    for step in ["known", "objects", "files_known", "file"] {
        let kept = stopped(&e, standard());
        // a transport failure keeps it
        let wire = Wire::new().failing(step, upstream_transport());
        run(&e, &wire, standard()).unwrap_err();
        assert_eq!(push_of(&wire), kept, "{step}");
        assert!(path.exists(), "{step}: a transport failure keeps it");
        // the hub's refusal clears it
        let wire = Wire::new().failing(step, refusal.clone());
        let err = run(&e, &wire, standard()).unwrap_err();
        assert_eq!(err.code, "E_HUB_SITE_AUDIENCE", "{step}");
        assert_eq!(push_of(&wire), kept, "{step}");
        assert!(!path.exists(), "{step}: the hub's refusal clears it");
        assert_ne!(stopped(&e, standard()), kept, "{step}: a new push id");
    }
}

/// D-YXX9Y: a publish write refused with a retry code keeps the record, so the next publish
/// names the same push id; any other refusal of the publish write clears it.
#[test]
fn upfast_a_retry_code_on_the_publish_write_keeps_the_record() {
    let e = env();
    let path = resume_file(&e);
    for (status, code) in [
        (503, "E_HUB_BUSY"),
        (429, "E_HUB_OVER_BUDGET"),
        (503, "E_HUB_READ_ONLY"),
    ] {
        let refused = hub_refusal_of(&e, status, code, Some(30));
        let kept = stopped(&e, standard());
        let wire = Wire::new().failing("publish", refused);
        assert_eq!(run(&e, &wire, standard()).unwrap_err().code, code);
        assert_eq!(push_of(&wire), kept, "{code}");
        assert!(path.exists(), "{code} keeps it");
        let wire = Wire::new();
        assert_eq!(run(&e, &wire, standard()).unwrap().push, kept, "{code}");
    }
    let other = hub_refusal(&e);
    let kept = stopped(&e, standard());
    let wire = Wire::new().failing("publish", other);
    run(&e, &wire, standard()).unwrap_err();
    assert!(!path.exists(), "another refusal clears it");
    assert_ne!(stopped(&e, standard()), kept);
}

/// A record that is not exactly one record (corrupt, oversized, or naming a bad push id) gives
/// a new push id, and the record rdy writes is private to its owner (0600).
#[test]
fn upfast_a_bad_record_gives_a_new_push_id_and_the_record_is_private() {
    let e = env();
    let path = resume_file(&e);
    let first = stopped(&e, standard());
    // Private as rdy makes a private file (on Unix, mode 0o600), read through the pio seam.
    let privacy = pio::privacy(&fs::File::open(&path).unwrap()).unwrap();
    assert!(privacy.mine && privacy.private, "{privacy:?}");
    let good: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut bad_id = good.clone();
    bad_id["push"] = json!("NOT-A-PUSH-ID");
    let mut extra = good.clone();
    extra["account"] = json!("acc_1");
    let mut padded = serde_json::to_vec(&good).unwrap();
    padded.resize(5000, b' ');
    let mut last = first;
    for (case, bytes) in [
        ("corrupt", b"{\"push\":".to_vec()),
        ("oversized", padded),
        ("a bad push id", serde_json::to_vec(&bad_id).unwrap()),
        ("an unknown member", serde_json::to_vec(&extra).unwrap()),
    ] {
        // the record as it stands resumes; the bad one does not
        assert_eq!(stopped(&e, standard()), last, "{case}");
        fs::write(&path, bytes).unwrap();
        let next = stopped(&e, standard());
        assert_ne!(next, last, "{case}");
        last = next;
    }
}

/// D-NS20R: a publish upload whose tagged history needs a store feature the hub's core does not
/// know stops after the state step, before its first put, and writes nothing here.
#[test]
fn r6508_publish_checks_the_floor_first() {
    let e = env();
    RemoteService::new(&e.project, &e.user_file)
        .add(
            "second",
            &second_remote(),
            RemoteMode::Publish,
            RemoteLevel::Project,
        )
        .unwrap();
    let needs =
        rdy_engine::hub_publish_stream::PreparedHistory::capture(&e.r.read(), e.tag_hash).unwrap();
    assert!(
        needs
            .features()
            .features
            .iter()
            .any(|f| f.name == "neighbor_plan")
    );
    drop(needs);
    let floor_stop = |rdy: &str| {
        (
            E_STORE_FORMAT.to_string(),
            format!(
                "hub repo second runs rdy {rdy}, which does not know store feature \
                 neighbor_plan (rdy 0.61.0)"
            ),
            "ask the hub's owner to upgrade the hub; your work stays in the local project"
                .to_string(),
        )
    };
    let listed: Vec<String> = base_state()
        .core_features
        .unwrap()
        .into_iter()
        .filter(|n| n != "neighbor_plan")
        .collect();
    // a listed floor without neighbor_plan, then no list on a hub core at 0.60.0
    for (name, rdy, core_features) in [
        ("listed", "0.64.0", Some(listed)),
        ("from rdy", "0.60.0", None),
    ] {
        let setup = |s: &mut PublishState| {
            s.rdy = rdy.into();
            s.core_features = core_features;
        };
        let mut before = tree(&e.project);
        take_floor(&mut before, "second");
        let wire = Wire::new().with_state(setup);
        let x = run(&e, &wire, request("v1.0.0", "second", SITE)).unwrap_err();
        let want = floor_stop(rdy);
        assert_eq!(
            triple(&x),
            (want.0.as_str(), want.1.as_str(), want.2.as_str()),
            "{name}"
        );
        assert_eq!(wire.steps(), ["discovery", "state"], "{name}");
        assert!(wire.batches.lock().unwrap().is_empty(), "{name}");
        assert!(wire.files.lock().unwrap().is_empty(), "{name}");
        assert!(wire.published.lock().unwrap().is_empty(), "{name}");
        let mut after = tree(&e.project);
        // the refused upload still records the floor of its state step
        let floor = take_floor(&mut after, "second").expect(name);
        assert_eq!(floor["rdy"], json!(rdy), "{name}");
        assert_eq!(after, before, "{name}: nothing else written");
    }

    // a hub core at 0.61.0 knows every need: the upload goes
    let wire = Wire::new().with_state(|s| {
        s.rdy = "0.61.0".into();
        s.core_features = None;
    });
    run(&e, &wire, request("v1.0.0", "second", SITE)).unwrap();
    assert!(!wire.batches.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------------------------
// A tag the site has already published (D-775RA, D-SV47P)
// ---------------------------------------------------------------------------------------------

/// A state reply that lists the tag stops the publish right after the state step, before the
/// profile, the render and any upload, with the hub's own refusal text; a resume record of that
/// tag on that remote is removed, and any other record stays.
#[test]
fn r66012_a_listed_tag_stops_before_the_render() {
    let mut e = env();
    let path = resume_file(&e);
    let listed = |s: &mut PublishState| {
        s.published_tags = Some(vec!["v0.9.0".into(), "v1.0.0".into()]);
        // a profile the tag does not hold: the stop comes before the profile is resolved
        s.profile = Some(ProfileIdentity {
            id: BlockId::parse("tb-ZZZZZ").unwrap(),
            version: Hash::of(b"any"),
        });
    };
    let refused = |e: &Env, wire: &Wire| {
        let renderer = Renderer::default();
        let x = run_with(
            e,
            &Api::default(),
            &Clock::at(T0),
            wire,
            &agent(),
            standard(),
            &renderer,
        )
        .unwrap_err();
        assert_eq!(
            triple(&x),
            (
                "E_HUB_TAG_PUBLISHED",
                "the site docs already holds a publication of the tag v1.0.0",
                "publish another tag"
            )
        );
        assert!(x.issues.is_empty(), "{:?}", x.issues);
        assert_eq!(wire.steps(), ["discovery", "state"]);
        assert_eq!(renderer.captures.load(Ordering::SeqCst), 0);
        assert!(renderer.renders.lock().unwrap().is_empty());
    };

    // with no resume record
    refused(&e, &Wire::new().with_state(listed));
    assert!(!path.exists(), "no record is written");

    // a stopped publish of the tag leaves a record, which the refusal removes
    stopped(&e, standard());
    assert!(path.exists());
    refused(&e, &Wire::new().with_state(listed));
    assert!(!path.exists(), "the record of the published tag is gone");

    // a record of another tag stays
    write(
        &mut e.r,
        json!([{"op": "create", "type": "prose", "parent": e.ids.b.to_string(), "body": "More of b."}]),
    );
    land(&mut e.r);
    tag(&mut e.r, "v1.1.0");
    stopped(&e, request("v1.1.0", "hub", SITE));
    let kept = fs::read(&path).unwrap();
    refused(&e, &Wire::new().with_state(listed));
    assert_eq!(fs::read(&path).unwrap(), kept, "another tag's record stays");

    // a record of the tag on another remote stays: that remote's hub listed nothing
    RemoteService::new(&e.project, &e.user_file)
        .add(
            "second",
            &second_remote(),
            RemoteMode::Publish,
            RemoteLevel::Project,
        )
        .unwrap();
    stopped(&e, request("v1.0.0", "second", SITE));
    let kept = fs::read(&path).unwrap();
    refused(&e, &Wire::new().with_state(listed));
    assert_eq!(
        fs::read(&path).unwrap(),
        kept,
        "another remote's record stays"
    );
}

/// With no list, as an older hub replies, and with a list that lacks the tag, the publish runs
/// whole; the final publish refusal of a tag published during the run stays.
#[test]
fn r66012_an_absent_list_runs_as_today() {
    let e = env();
    for published in [
        None,
        Some(Vec::new()),
        Some(vec!["v0.9.0".to_string(), "v1.0.1".to_string()]),
    ] {
        let wire = Wire::new().with_state(|s| s.published_tags = published.clone());
        let renderer = Renderer::default();
        let done = run_with(
            &e,
            &Api::default(),
            &Clock::at(T0),
            &wire,
            &agent(),
            standard(),
            &renderer,
        )
        .unwrap();
        assert_eq!(done.state, "candidate", "{published:?}");
        assert_eq!(renderer.renders.lock().unwrap().len(), 1, "{published:?}");
        assert_eq!(wire.steps().last(), Some(&"publish"), "{published:?}");
    }
    let late = hub_refusal_of(&e, 409, "E_HUB_TAG_PUBLISHED", None);
    let wire = Wire::new().failing("publish", late);
    let x = run(&e, &wire, standard()).unwrap_err();
    assert_eq!(x.code, "E_HUB_TAG_PUBLISHED");
    assert_eq!(wire.steps().last(), Some(&"publish"));
}
