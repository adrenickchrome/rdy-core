//! The typed publication upload protocol (D-Q0AVZ; hub D-6BXJY, i-6ZXW0): discovery, state,
//! known, objects, files and publish, over HA2a's HTTPS sender ([`HttpHubTransport::upload`]).
//!
//! - **Fixed spellings.** Each request and reply is one fixed JSON object. Hashes and repo ids
//!   are lowercase text; an object key is `{kind, hash}`. Every reply object refuses duplicate
//!   keys and wrong types, and each nullable member must be present. A reply member the client
//!   does not know is ignored, never stored, logged or quoted (D-N8PR2), object keys in a known
//!   reply included: they are read through an open wire type, then built as the store's closed
//!   `ObjectKey`. The one optional request member is `keep_latest`, beside `record` in the
//!   publish body and absent when not given (D-50JXR); core never computes its default.
//! - **Bounds before allocation.** Each request is checked against its count bounds and
//!   encoded through a capped writer. Each reply is read within its byte cap and walked by the
//!   bounded JSON guard, whose value budget a known step sets from its own request (four times
//!   the values of each element plus 64, for members the hub may add; never over
//!   [`MAX_JSON_VALUES`]), before it is decoded. A list with a smaller bound of its own stops at that bound while it is decoded,
//!   before a further element is built.
//! - **Origins.** Discovery's sync base is a path on the install or an HTTPS URL the install's
//!   origin fence admits, kept in the URL parser's canonical form; its raw path is checked for
//!   dot segments before the parser could remove them. Fixed routes are appended as path segments and the push id and hash
//!   as query pairs; no supplied text is concatenated into a URL. A redirect is never followed.
//! - **Refusals.** A hub error object keeps a recognized hub or core code with its bounded
//!   message and fix, its valid issues and a request-id issue. Any other code, at the top or in
//!   an issue, is `E_UPSTREAM_REFUSED`, whose message names the code and quotes the hub's
//!   message, with the hub's fix (D-VYRZC). One file of an upload has a code alone, so an
//!   unknown one there keeps core's own text. A body that echoes the bearer or a token prefix,
//!   or that breaks the object's bounds, is discarded.
//! - **Secrets in replies.** Every reply, success or refusal, is scanned whole for the bearer
//!   and the token prefixes: its raw body, and every key and string at any depth, ignored
//!   members included, as given and percent-decoded (D-N8PR2). A reply that holds one is
//!   invalid. Debug prints a sync base only as its origin and a feature only by its class.
//! - **Effects.** Discovery, state and both known steps are reads: a failed exchange is
//!   `E_UPSTREAM_TRANSPORT` and an invalid reply `E_UPSTREAM_PROTOCOL`. Objects, file and publish
//!   are writes: once the request may have been sent, a lost or invalid reply is
//!   `E_UPSTREAM_UNCERTAIN`. Nothing is retried.
//! - **zstd put bodies (D-SEGWK; rdyhub D-2TDK5).** When the state reply holds `zstd: true`, the
//!   upload context says so, and each objects/put and files/put body goes as one zstd frame at
//!   level 3 with `Content-Encoding: zstd`, unless the frame is not smaller than the body
//!   (D-YXX9Y); else, and in every other step, bodies go as they are.
//!   The batch limits, the upload bounds and the replies' counts are of the bytes before
//!   compression.
use crate::error::{
    E_BAD_INPUT, E_LIMIT, E_UPSTREAM_REFUSED, RdyError, UPSTREAM_REFUSED_MESSAGE, actor_unbound,
    core_error_code, upstream_protocol, upstream_refused, upstream_transport, upstream_uncertain,
};
use crate::formats::formats;
use crate::hub_http::{
    BodyEncoding, HttpHubTransport, JsonLimits, Prefixes, ReplyEncoding, ReplySink,
    UploadHttpRequest, UploadMethod, api_error_entry, decode_bounded_json, reply_echoes,
    zstd_frame,
};
use crate::hub_publish_stream::PreparedObjectBody;
use crate::hub_types::{
    HubFailure, LimitUnit, MAX_ID_BYTES, MAX_URL_BYTES, Origin, OriginFence, RemoteUrl,
    RequestClaim, Secret, check_count, hub_limit,
};
use crate::publication::{Audience, SelectionEntry};
use crate::publication_manifest::{Manifest, ManifestEntry, manifest_hash};
use crate::render_inputs::{RenderInputs, validate_inputs};
use crate::version::parse_version;
use rdy_model::{BlockId, Hash, RepoId};
use rdy_schema::{Issue, Severity};
use rdy_store::object_refs::ObjectKey;
use rdy_store::take_batch::MAX_UPLOAD_TAG_BYTES;
use serde::de::{self, DeserializeOwned, IgnoredAny, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::io::{Cursor, Read, Write};
use std::marker::PhantomData;
use std::path::PathBuf;

/// The media type a discovery request accepts.
pub const SYNC_MEDIA_TYPE: &str = "application/vnd.rdy.sync+json";
/// The sync protocol version this client speaks.
pub const SYNC_PROTOCOL: u32 = 1;
/// The push id's length: 26 lower-case Crockford base32 characters (hub D-6BXJY, D-502J1).
pub const PUSH_ID_CHARS: usize = 26;

/// Core's caps on the state reply's limits: a larger advertised value is clamped to them.
pub const CORE_BATCH_BYTES: u64 = 2_147_483_648;
pub const CORE_BATCH_RECORDS: u64 = 1_000_000;
pub const CORE_QUARANTINE_SECONDS: u64 = 31_536_000;
pub const CORE_ARTIFACT_BYTES: u64 = 2_147_483_648;
pub const CORE_ARTIFACT_FILES: u64 = 32_000;

/// The most object keys one known request names.
pub const MAX_KNOWN_KEYS: usize = 100_000;
/// The most distinct file hashes one files/known request names.
pub const MAX_KNOWN_FILES: usize = 32_000;
/// The most selection rows in a publication record.
pub const MAX_SELECTION_ROWS: usize = 100_000;
/// The most features a state reply lists, and the longest feature name.
pub const MAX_FEATURES: usize = 100_000;
pub const MAX_FEATURE_NAME_BYTES: usize = 128;
/// The most published tags a state reply lists (D-775RA).
pub const MAX_PUBLISHED_TAGS: usize = 100_000;
/// The longest site name.
pub const MAX_SITE_BYTES: usize = 64;
/// The bounds of a hub error object: its code, each message and fix, its issues and its wait.
pub const MAX_ERROR_CODE_BYTES: usize = 64;
pub const MAX_ERROR_TEXT_BYTES: usize = 4096;
pub const MAX_ERROR_ISSUES: usize = 200;
pub const MAX_RETRY_AFTER_SECONDS: u64 = 31_536_000;

/// Request body caps, in bytes. Discovery has no body.
pub const STATE_REQUEST_BYTES: usize = 1_048_576;
pub const KNOWN_REQUEST_BYTES: usize = 16_777_216;
pub const FILES_KNOWN_REQUEST_BYTES: usize = 8_388_608;
pub const PUBLISH_REQUEST_BYTES: usize = 268_435_456;
/// Reply body caps, in bytes: discovery, state, objects, file and publish share the first.
pub const REPLY_BYTES: usize = 1_048_576;
pub const KNOWN_REPLY_BYTES: usize = 16_777_216;
pub const FILES_KNOWN_REPLY_BYTES: usize = 8_388_608;
/// The JSON bounds of every reply: depth, scalar length and total members and elements.
pub const MAX_JSON_DEPTH: usize = 32;
pub const MAX_JSON_SCALAR_BYTES: usize = 1_048_576;
pub const MAX_JSON_VALUES: usize = 1_000_000;

/// The most stream formats or protocol versions one list holds.
pub(crate) const MAX_FORMATS: usize = 16;
const MAX_PROTOCOLS: usize = 64;
/// The hub codes that always carry `retry_after`.
const RETRY_CODES: [&str; 4] = [
    "E_HUB_OVER_BUDGET",
    "E_HUB_BUSY",
    "E_HUB_REPO_MOVING",
    "E_HUB_READ_ONLY",
];
/// The incompatible store features this client knows. HA1 has no feature registry, so it
/// knows none, and any incompatible feature the hub repo uses is refused (D-WWAK7).
const KNOWN_INCOMPATIBLE: [&str; 0] = [];
/// The texts of the issues a refusal appends.
const REQUEST_ID_FIX: &str = "quote this request id when you contact the operator";
const RETRY_FIX: &str = "wait before trying again";

// ---------------------------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------------------------

/// What every upload call needs: the selected install and its sync base (`None` before
/// discovery), the user CA bundle, the bound request claim and the current access token. Debug
/// never prints the bearer, and prints the sync base, which a hub reply supplied, only as its
/// origin.
#[derive(Clone)]
pub struct UploadContext {
    pub install: Origin,
    pub sync_base: Option<String>,
    pub ca_file: Option<PathBuf>,
    pub claim: RequestClaim,
    pub bearer: Secret,
    /// Whether an objects/put or files/put body goes as one zstd frame: the state reply's
    /// `zstd` member. No other step reads it.
    pub zstd: bool,
}

impl fmt::Debug for UploadContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadContext")
            .field("install", &self.install)
            .field("sync_base", &self.sync_base.as_deref().map(BaseShown))
            .field("ca_file", &self.ca_file)
            .field("actor", &self.claim.actor)
            .field("run", &self.claim.run)
            .field("zstd", &self.zstd)
            .finish_non_exhaustive()
    }
}

/// A discovery reply: the absolute sync base and the protocol versions the install speaks.
/// Debug prints the sync base only as its origin.
#[derive(Clone, PartialEq, Eq)]
pub struct Discovery {
    pub sync_base: String,
    pub protocols: Vec<u32>,
}

impl fmt::Debug for Discovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Discovery")
            .field("sync_base", &BaseShown(&self.sync_base))
            .field("protocols", &self.protocols)
            .finish()
    }
}

/// A sync base in Debug: its origin, and its path only when that is the root. The path is hub
/// text, so a path that might hold a secret is never printed; anything that is not a URL is
/// hidden whole.
struct BaseShown<'a>(&'a str);

impl fmt::Debug for BaseShown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match url::Url::parse(self.0) {
            Ok(u) if u.has_host() => {
                let origin = u.origin().ascii_serialization();
                let path = if u.path() == "/" { "/" } else { "/<path>" };
                write!(f, "\"{origin}{path}\"")
            }
            _ => f.write_str("<hidden>"),
        }
    }
}

/// The state step's request. `actor` and `run` must be the context claim's; a `None` run is
/// JSON null, and the request then has no `Rdy-Run` header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StateRequest {
    pub rdy: String,
    pub stream_read: Vec<u32>,
    pub stream_write: Vec<u32>,
    pub actor: String,
    pub run: Option<String>,
    pub site: String,
}

impl StateRequest {
    /// The request of this rdy for `site` under `claim`: its version and its stream format.
    pub fn new(claim: &RequestClaim, site: &str) -> StateRequest {
        let f = formats();
        StateRequest {
            rdy: f.rdy,
            stream_read: vec![f.stream],
            stream_write: vec![f.stream],
            actor: claim.actor.clone(),
            run: claim.run.clone(),
            site: site.to_string(),
        }
    }
}

/// A profile revision: its block id and version (hub D-6BXJY). In the state reply it is hub
/// metadata; in the record it is the revision the tag pins. It is decoded only from the state
/// reply, so an unknown member is ignored there (D-N8PR2); the record only serializes it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileIdentity {
    pub id: BlockId,
    #[serde(with = "hex")]
    pub version: Hash,
}

/// A store feature's class (D-WWAK7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeatureClass {
    Compatible,
    ReadOnly,
    Incompatible,
}

/// A feature the hub repo's records use. Debug prints only its class: the name is hub text.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeatureUse {
    pub name: String,
    pub class: FeatureClass,
}

impl fmt::Debug for FeatureUse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FeatureUse")
            .field("class", &self.class)
            .finish_non_exhaustive()
    }
}

/// The state reply, validated: limits are positive and clamped to core's caps. `min_rdy` is
/// null in H1 (hub i-DETA1). Debug prints each feature by its class only.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct PublishState {
    #[serde(deserialize_with = "nullable_hash")]
    pub canon: Option<Hash>,
    #[serde(deserialize_with = "nullable_repo_id")]
    pub repo_id: Option<RepoId>,
    pub rdy: String,
    #[serde(deserialize_with = "at_most::<_, _, MAX_FORMATS>")]
    pub stream_read: Vec<u32>,
    #[serde(deserialize_with = "at_most::<_, _, MAX_FORMATS>")]
    pub stream_write: Vec<u32>,
    #[serde(deserialize_with = "at_most::<_, _, MAX_FEATURES>")]
    pub features: Vec<FeatureUse>,
    #[serde(deserialize_with = "nullable")]
    pub min_rdy: Option<String>,
    pub batch_bytes: u64,
    pub batch_records: u64,
    pub quarantine_seconds: u64,
    #[serde(deserialize_with = "nullable")]
    pub profile: Option<ProfileIdentity>,
    #[serde(deserialize_with = "nullable")]
    pub audience: Option<Audience>,
    pub artifact_bytes: u64,
    pub artifact_files: u64,
    /// Whether the hub takes a files/put or objects/put body with `Content-Encoding: zstd`
    /// (rdyhub D-2TDK5). Optional: absent is false.
    #[serde(default)]
    pub zstd: bool,
    /// The store features the hub's core knows, by name (rdyhub D-CPCZH; D-NS20R). Optional:
    /// absent is none, and the floor then comes from `rdy`. `null` is refused. The names are
    /// not checked.
    #[serde(default, deserialize_with = "present")]
    pub core_features: Option<Vec<String>>,
    /// The names of the tags the requested site has published (D-775RA): the set for which the
    /// hub's publish step answers `E_HUB_TAG_PUBLISHED`. Optional: absent is not known. `null`
    /// is refused. At most [`MAX_PUBLISHED_TAGS`] names, each a tag name.
    #[serde(default, deserialize_with = "present")]
    pub published_tags: Option<Vec<String>>,
}

/// An objects/put reply: the push quarantine's distinct records and bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct ObjectPut {
    pub records: u64,
    pub bytes: u64,
}

/// One artifact file by content: its hash and size. It is decoded only from a file reply, so an
/// unknown member is ignored there (D-N8PR2); requests only serialize it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FileIdentity {
    #[serde(with = "hex")]
    pub hash: Hash,
    pub size: u64,
}

/// A publish reply: the candidate's hub id, its state and its page link.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub state: String,
    pub url: String,
}

/// The publication record's inputs (hub i-F19YZ). `profile` is null for `implicit:org`. The
/// record carries no audience and no selection identity: the hub reads both from the tagged
/// profile and core's take.
#[derive(Clone, Debug, PartialEq)]
pub struct PublicationInputs {
    pub repo_id: RepoId,
    pub tag: String,
    pub landing: Hash,
    pub profile: Option<ProfileIdentity>,
    pub selection: Vec<SelectionEntry>,
    pub selection_hash: Hash,
    pub manifest_recipe: u32,
    pub manifest_hash: Hash,
    pub render_inputs: RenderInputs,
}

/// The upload steps. [`HttpPublishWire`] sends them; tests inject another implementation.
pub trait PublishWire: Send + Sync {
    /// `GET <remote>` with the sync media type.
    fn discovery(&self, cx: &UploadContext, remote: &str) -> Result<Discovery, RdyError>;
    /// `POST <base>/state`.
    fn state(&self, cx: &UploadContext, request: &StateRequest) -> Result<PublishState, RdyError>;
    /// `POST <base>/known`: the keys of `keys` the hub lacks.
    fn known(
        &self,
        cx: &UploadContext,
        push: &str,
        keys: &[ObjectKey],
    ) -> Result<Vec<ObjectKey>, RdyError>;
    /// `POST <base>/objects/put?push=<push>`: one batch of `len` bytes.
    fn put_objects(
        &self,
        cx: &UploadContext,
        push: &str,
        body: &mut dyn Read,
        len: u64,
    ) -> Result<ObjectPut, RdyError>;
    /// `POST <base>/objects/put?push=<push>`: one prepared batch. The default sends the batch's
    /// own bytes through [`PublishWire::put_objects`].
    fn put_objects_prepared(
        &self,
        cx: &UploadContext,
        push: &str,
        body: &mut PreparedObjectBody,
    ) -> Result<ObjectPut, RdyError> {
        let (raw, len) = body.identity()?;
        self.put_objects(cx, push, raw, len)
    }
    /// `POST <base>/files/known`: the hashes of `files` the hub repo lacks.
    fn known_files(
        &self,
        cx: &UploadContext,
        push: &str,
        files: &[FileIdentity],
    ) -> Result<Vec<Hash>, RdyError>;
    /// `POST <base>/files/put?push=<push>&hash=<hash>`: one file's bytes.
    fn put_file(
        &self,
        cx: &UploadContext,
        push: &str,
        file: &FileIdentity,
        media_type: &str,
        body: &mut dyn Read,
    ) -> Result<FileIdentity, RdyError>;
    /// `POST <base>/files/put?push=<push>`: the files of `batch` in one tar body, in its order.
    /// The answer has one item per file, in that order: the file storage holds, or the hub's
    /// refusal of that entry. The default sends each file in the one-file form instead.
    fn put_files(
        &self,
        cx: &UploadContext,
        push: &str,
        batch: &mut dyn FileBatch,
    ) -> Result<Vec<Result<FileIdentity, RdyError>>, RdyError> {
        put_each(self, cx, push, batch)
    }
    /// `POST <base>/publish`.
    fn publish(
        &self,
        cx: &UploadContext,
        push: &str,
        site: &str,
        record: &PublicationInputs,
        manifest: &Manifest,
        keep_latest: Option<bool>,
    ) -> Result<Candidate, RdyError>;
}

/// The files of one files/put tar body: each file's identity and media type, and its bytes,
/// read in order. A file is opened at its first read, so one file at a time is open.
pub trait FileBatch {
    /// The files, in body order, each hash once.
    fn files(&self) -> &[FileIdentity];
    /// The media type of the file at `index`, for the one-file form.
    fn media_type(&self, index: usize) -> &str;
    /// Reads the next bytes of the file at `index` into `out`, as [`Read::read`] does.
    fn read(&mut self, index: usize, out: &mut [u8]) -> std::io::Result<usize>;
}

/// The bytes of one file of a batch, as a reader.
struct BatchFile<'a> {
    batch: &'a mut dyn FileBatch,
    index: usize,
}

impl Read for BatchFile<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        self.batch.read(self.index, out)
    }
}

/// Sends each file of `batch` in the one-file form, in order. The first failed request ends the
/// batch with its error.
pub fn put_each<W: PublishWire + ?Sized>(
    wire: &W,
    cx: &UploadContext,
    push: &str,
    batch: &mut dyn FileBatch,
) -> Result<Vec<Result<FileIdentity, RdyError>>, RdyError> {
    let mut held = Vec::new();
    for index in 0..batch.files().len() {
        let file = batch.files()[index];
        let media_type = batch.media_type(index).to_string();
        let mut body = BatchFile {
            batch: &mut *batch,
            index,
        };
        held.push(Ok(wire.put_file(
            cx,
            push,
            &file,
            &media_type,
            &mut body,
        )?));
    }
    Ok(held)
}

/// The media type of a files/put tar body.
pub const TAR_MEDIA_TYPE: &str = "application/x-tar";
/// A tar block: each header, and the unit file content is padded to.
pub const TAR_BLOCK: u64 = 512;

/// The bytes a tar body of `files` takes: a header and the content padded to a block for each
/// file, then two zero blocks. `None` past `u64`.
pub fn tar_len(files: &[FileIdentity]) -> Option<u64> {
    files.iter().try_fold(2 * TAR_BLOCK, |n, f| {
        n.checked_add(TAR_BLOCK)?
            .checked_add(f.size.checked_next_multiple_of(TAR_BLOCK)?)
    })
}

/// The ustar header of `file`: a regular file whose name is its hash as 64 lower-case hex
/// digits, mode 0644, owner 0, time 0.
pub fn tar_header(file: &FileIdentity) -> [u8; 512] {
    fn octal(field: &mut [u8], value: u64) {
        // the digits fill the field but its last byte, which stays NUL
        let digits = field.len() - 1;
        let text = format!("{value:0digits$o}");
        field[..digits].copy_from_slice(text.as_bytes());
    }
    let mut h = [0u8; 512];
    let name = file.hash.to_string();
    h[..name.len()].copy_from_slice(name.as_bytes());
    octal(&mut h[100..108], 0o644);
    octal(&mut h[108..116], 0);
    octal(&mut h[116..124], 0);
    octal(&mut h[124..136], file.size);
    octal(&mut h[136..148], 0);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    // the checksum counts its own field as spaces
    h[148..156].copy_from_slice(b"        ");
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    let text = format!("{sum:06o}");
    h[148..154].copy_from_slice(text.as_bytes());
    h[154] = 0;
    h[155] = b' ';
    h
}

/// Where a tar body's reader is.
#[derive(Clone, Copy)]
enum TarAt {
    Header { index: usize, pos: usize },
    Content { index: usize, left: u64 },
    Pad { index: usize, left: u64 },
    End { left: u64 },
}

/// A tar body over a batch: each file's header, content and padding, then two zero blocks.
struct TarBody<'a> {
    batch: &'a mut dyn FileBatch,
    header: [u8; 512],
    at: TarAt,
}

impl<'a> TarBody<'a> {
    fn new(batch: &'a mut dyn FileBatch) -> TarBody<'a> {
        let mut body = TarBody {
            batch,
            header: [0; 512],
            at: TarAt::End { left: 0 },
        };
        body.start(0);
        body
    }

    /// Moves to the header of the file at `index`, or to the end blocks after the last file.
    fn start(&mut self, index: usize) {
        match self.batch.files().get(index) {
            Some(f) => {
                self.header = tar_header(f);
                self.at = TarAt::Header { index, pos: 0 };
            }
            None => {
                self.at = TarAt::End {
                    left: 2 * TAR_BLOCK,
                }
            }
        }
    }

    /// Moves past the content of the file at `index`.
    fn pad(&mut self, index: usize) {
        let size = self.batch.files()[index].size;
        let left = size.next_multiple_of(TAR_BLOCK) - size;
        self.at = TarAt::Pad { index, left };
    }
}

fn zeros(out: &mut [u8], left: u64) -> usize {
    let n = usize::try_from(left).map_or(out.len(), |l| l.min(out.len()));
    out[..n].fill(0);
    n
}

impl Read for TarBody<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if out.is_empty() {
                return Ok(0);
            }
            match self.at {
                TarAt::Header { index, pos } => {
                    let n = (self.header.len() - pos).min(out.len());
                    out[..n].copy_from_slice(&self.header[pos..pos + n]);
                    if pos + n == self.header.len() {
                        let left = self.batch.files()[index].size;
                        self.at = TarAt::Content { index, left };
                    } else {
                        self.at = TarAt::Header {
                            index,
                            pos: pos + n,
                        };
                    }
                    return Ok(n);
                }
                TarAt::Content { index, left: 0 } => self.pad(index),
                TarAt::Content { index, left } => {
                    let want = usize::try_from(left).map_or(out.len(), |l| l.min(out.len()));
                    let n = self.batch.read(index, &mut out[..want])?;
                    if n == 0 || n > want {
                        return Err(std::io::Error::other("publication file ended early"));
                    }
                    let left = left - n as u64;
                    self.at = TarAt::Content { index, left };
                    if left == 0 {
                        self.pad(index);
                    }
                    return Ok(n);
                }
                TarAt::Pad { index, left: 0 } => self.start(index + 1),
                TarAt::Pad { index, left } => {
                    let n = zeros(out, left);
                    self.at = TarAt::Pad {
                        index,
                        left: left - n as u64,
                    };
                    return Ok(n);
                }
                TarAt::End { left } => {
                    let n = zeros(out, left);
                    self.at = TarAt::End {
                        left: left - n as u64,
                    };
                    return Ok(n);
                }
            }
        }
    }
}

/// The upload steps over [`HttpHubTransport::upload`].
#[derive(Debug)]
pub struct HttpPublishWire {
    transport: HttpHubTransport,
}

impl HttpPublishWire {
    pub fn new(transport: HttpHubTransport) -> HttpPublishWire {
        HttpPublishWire { transport }
    }
}

// ---------------------------------------------------------------------------------------------
// JSON spellings
// ---------------------------------------------------------------------------------------------

/// A hash as 64 lowercase hex digits.
pub(crate) mod hex {
    use rdy_model::Hash;
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub fn serialize<S: Serializer>(h: &Hash, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(h)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Hash, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(|_| de::Error::custom("bad hash"))
    }
}

/// A member every reply holds whose value may be null.
pub(crate) fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

/// A member that may be absent (with `#[serde(default)]`) but is never `null`.
fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn nullable_hash<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Hash>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|t| t.parse().map_err(|_| de::Error::custom("bad hash")))
        .transpose()
}

/// A repo id as exactly 32 lowercase hex digits.
pub(crate) fn nullable_repo_id<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<RepoId>, D::Error> {
    Option::<String>::deserialize(d)?
        .map(|t| match t.parse::<RepoId>() {
            Ok(id) if id.to_string() == t => Ok(id),
            _ => Err(de::Error::custom("bad repo id")),
        })
        .transpose()
}

/// An optional member that, when present, is an integer.
fn present_u64<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(d).map(Some)
}

/// An optional member that, when present, is an object. Its value is kept only until the
/// refusal has checked each of its strings and keys for a token, then dropped.
fn present_object<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, D::Error> {
    serde_json::Map::<String, serde_json::Value>::deserialize(d).map(Some)
}

/// A list of at most `N` elements. The elements are built one at a time; once `N` are built, a
/// further element is skipped unbuilt and the list refused, so nothing past the bound is ever
/// allocated. The JSON guard has already bounded the whole body.
pub(crate) fn at_most<'de, D, T, const N: usize>(d: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Bounded<T, const N: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const N: usize> Visitor<'de> for Bounded<T, N> {
        type Value = Vec<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "a list of at most {N} elements")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            let mut out = Vec::new();
            while out.len() < N {
                match seq.next_element()? {
                    Some(v) => out.push(v),
                    None => return Ok(out),
                }
            }
            if seq.next_element::<IgnoredAny>()?.is_some() {
                return Err(de::Error::custom("too many elements"));
            }
            Ok(out)
        }
    }

    d.deserialize_seq(Bounded::<T, N>(PhantomData))
}

fn ser_hash<S: Serializer>(h: &Hash, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(h)
}

fn ser_opt_hash<S: Serializer>(h: &Option<Hash>, s: S) -> Result<S::Ok, S::Error> {
    match h {
        Some(h) => s.collect_str(h),
        None => s.serialize_none(),
    }
}

fn ser_repo_id<S: Serializer>(id: &RepoId, s: S) -> Result<S::Ok, S::Error> {
    s.collect_str(id)
}

#[derive(Serialize)]
struct KnownBody<'a> {
    push: &'a str,
    keys: &'a [ObjectKey],
}

#[derive(Serialize)]
struct FilesKnownBody<'a> {
    push: &'a str,
    files: &'a [FileIdentity],
}

#[derive(Serialize)]
struct SelectionRow<'a> {
    id: &'a BlockId,
    #[serde(serialize_with = "ser_hash")]
    version: Hash,
    #[serde(serialize_with = "ser_opt_hash")]
    redaction: Option<Hash>,
}

/// The selection rows, in their order.
struct Rows<'a>(&'a [SelectionEntry]);

impl Serialize for Rows<'_> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(self.0.iter().map(|e| SelectionRow {
            id: &e.id,
            version: e.version,
            redaction: e.redaction,
        }))
    }
}

#[derive(Serialize)]
struct RecordBody<'a> {
    #[serde(serialize_with = "ser_repo_id")]
    repo_id: RepoId,
    tag: &'a str,
    #[serde(serialize_with = "ser_hash")]
    landing: Hash,
    profile: Option<&'a ProfileIdentity>,
    selection: Rows<'a>,
    #[serde(serialize_with = "ser_hash")]
    selection_hash: Hash,
    manifest_recipe: u32,
    #[serde(serialize_with = "ser_hash")]
    manifest_hash: Hash,
    render_inputs: &'a RenderInputs,
}

#[derive(Serialize)]
struct ManifestBody<'a> {
    files: Vec<&'a ManifestEntry>,
}

#[derive(Serialize)]
struct PublishBody<'a> {
    push: &'a str,
    site: &'a str,
    record: RecordBody<'a>,
    manifest: ManifestBody<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep_latest: Option<bool>,
}

#[derive(Deserialize)]
struct DiscoveryDto {
    sync_base: String,
    #[serde(deserialize_with = "at_most::<_, _, MAX_PROTOCOLS>")]
    protocols: Vec<u32>,
}

#[derive(Deserialize)]
struct MissingKeys {
    missing: Vec<KeyWire>,
}

/// One object key of a known reply, as the hub writes it: `ObjectKey`'s two members under the
/// same spellings and checks (a `u8` kind and full lowercase hex). The store reads
/// `ObjectKey` closed, so the reply reads this open type and an unknown member is ignored
/// (D-N8PR2).
#[derive(Deserialize)]
pub(crate) struct KeyWire {
    pub(crate) kind: u8,
    #[serde(deserialize_with = "hex::deserialize")]
    pub(crate) hash: Hash,
    /// The record's bytes, which the known step's pull form may name (D-8SQEB).
    #[serde(default)]
    pub(crate) bytes: Option<u64>,
}

/// The bytes a known reply names for a record, within the batch's byte cap `cap`: a record over
/// it fits no batch, so the reply is bad.
pub(crate) fn record_bytes_within(bytes: u64, cap: u64) -> Result<u64, RdyError> {
    if bytes > cap {
        return Err(upstream_protocol());
    }
    Ok(bytes)
}

impl From<KeyWire> for ObjectKey {
    fn from(k: KeyWire) -> ObjectKey {
        ObjectKey {
            kind: k.kind,
            hash: k.hash,
        }
    }
}

/// The values the guard admits in a known reply: four times `per_element` for each of `n`
/// elements, plus 64, for members the hub may add (D-N8PR2); never over [`MAX_JSON_VALUES`],
/// which a full reply without added members stays well under.
pub(crate) fn known_values(n: usize, per_element: usize) -> usize {
    n.saturating_mul(per_element.saturating_mul(4))
        .saturating_add(64)
        .min(MAX_JSON_VALUES)
}

/// A hash in a files/known reply.
struct HexHash(Hash);

impl<'de> Deserialize<'de> for HexHash {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<HexHash, D::Error> {
        hex::deserialize(d).map(HexHash)
    }
}

#[derive(Deserialize)]
struct MissingFiles {
    missing: Vec<HexHash>,
}

/// An optional member that, when present, is a string.
fn present_text<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    String::deserialize(d).map(Some)
}

/// One item of a tar files/put reply: `{hash, size}` for a held file, `{hash, code}` for a
/// refused entry.
#[derive(Deserialize)]
struct FilePutItem {
    hash: HexHash,
    #[serde(default, deserialize_with = "present_u64")]
    size: Option<u64>,
    #[serde(default, deserialize_with = "present_text")]
    code: Option<String>,
}

#[derive(Deserialize)]
struct FilesPut {
    files: Vec<FilePutItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum SeverityDto {
    Error,
    Warning,
}

/// The severity of an issue that gives none.
fn error_severity() -> SeverityDto {
    SeverityDto::Error
}

/// One entry of a hub error's `issues`. The hub's error contract (hub tb-68J50) gives an issue
/// only a `code`, a `message` and a `fix`. So `severity` and `block` are optional: an issue with
/// no `severity` is an error, and one with no `block` names none. A `severity` that is there must
/// be `error` or `warning`, and a `block` that is there must be a block id or null.
#[derive(Deserialize)]
struct IssueDto {
    #[serde(default = "error_severity")]
    severity: SeverityDto,
    code: String,
    #[serde(default)]
    block: Option<BlockId>,
    message: String,
    fix: String,
}

/// The hub's error object (hub tb-68J50). `corrected` must be an object when given; it is
/// bounded, scanned for tokens with the whole body and then discarded: the upload has no payload
/// to send again. `issues` stops at its 200-issue bound before a further issue is built. Unknown
/// members are ignored (D-N8PR2).
#[derive(Deserialize)]
struct ErrorDto {
    code: String,
    message: String,
    fix: String,
    request_id: String,
    #[serde(deserialize_with = "at_most::<_, _, MAX_ERROR_ISSUES>")]
    issues: Vec<IssueDto>,
    #[serde(default, deserialize_with = "present_u64")]
    retry_after: Option<u64>,
    #[serde(default, rename = "corrected", deserialize_with = "present_object")]
    _corrected: Option<serde_json::Map<String, serde_json::Value>>,
    /// The catalog's variables of the error (the hub's copy catalog). Any JSON value is kept:
    /// the body is already bounded by [`decode_bounded_json`], and the one member read from it
    /// is `get_batch_bytes` (see [`get_cap_marker`]).
    #[serde(default)]
    args: Option<serde_json::Value>,
}

/// The hub's code of a get refused over its cap.
const GET_CAP_CODE: &str = "E_HUB_VALIDATION";

/// The structured over-cap marker of a refusal: for code `E_HUB_VALIDATION`, an `args` object
/// whose `get_batch_bytes` member is a decimal string of a u64 from 1. Any other shape is no
/// marker, and no message text is read.
fn get_cap_marker(code: &str, args: Option<&serde_json::Value>) -> Option<u64> {
    if code != GET_CAP_CODE {
        return None;
    }
    let text = args?.as_object()?.get("get_batch_bytes")?.as_str()?;
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u64>().ok().filter(|n| *n >= 1)
}

// ---------------------------------------------------------------------------------------------
// Request checks
// ---------------------------------------------------------------------------------------------

fn bad_input(message: &str, fix: &str) -> RdyError {
    RdyError::new(E_BAD_INPUT, message, fix)
}

/// A push id: 26 lower-case Crockford base32 characters.
pub(crate) fn check_push(push: &str) -> Result<(), RdyError> {
    let crockford = |b: u8| {
        rdy_model::CROCKFORD
            .iter()
            .any(|c| c.to_ascii_lowercase() == b)
    };
    if push.len() == PUSH_ID_CHARS && push.bytes().all(crockford) {
        Ok(())
    } else {
        Err(bad_input(
            "the push id is not valid",
            "use 26 lower-case Crockford base32 characters",
        ))
    }
}

/// A site name: 1 to 64 ASCII letters, digits, underscores or hyphens, a letter or digit first.
fn check_site(site: &str) -> Result<(), RdyError> {
    let ok = site.len() <= MAX_SITE_BYTES
        && site
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && site
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        Err(bad_input(
            "the site name is not valid",
            "use 1 to 64 ASCII letters, digits, underscores or hyphens, starting with a letter or digit",
        ))
    }
}

/// 1 to 16 distinct positive stream formats.
pub(crate) fn formats_ok(list: &[u32]) -> bool {
    !list.is_empty()
        && list.len() <= MAX_FORMATS
        && list.iter().all(|&f| f > 0)
        && list.iter().enumerate().all(|(i, f)| !list[..i].contains(f))
}

fn check_state_request(cx: &UploadContext, r: &StateRequest) -> Result<(), RdyError> {
    if r.actor != cx.claim.actor || r.run != cx.claim.run {
        return Err(actor_unbound());
    }
    check_site(&r.site)?;
    if semver::Version::parse(&r.rdy).is_err() {
        return Err(bad_input(
            "the client version is not a version",
            "send this rdy's version",
        ));
    }
    if !formats_ok(&r.stream_read) || !formats_ok(&r.stream_write) {
        return Err(bad_input(
            "the stream formats are not valid",
            "send 1 to 16 distinct stream formats",
        ));
    }
    Ok(())
}

/// 1 to `max` entries, else `E_BAD_INPUT` or `E_LIMIT`.
fn check_entries(n: usize, max: usize, what: &str) -> Result<(), RdyError> {
    if n == 0 {
        return Err(bad_input(
            &format!("the {what} list is empty"),
            &format!("name at least one {what}"),
        ));
    }
    check_count(n, max, LimitUnit::Entries)
}

fn unordered(what: &str) -> RdyError {
    bad_input(
        &format!("the {what} are not sorted and distinct"),
        &format!("sort the {what} and name each once"),
    )
}

/// Checks the record and its manifest before the publish body is encoded: the count bounds
/// first, then the manifest (validated and hashed), then the render inputs.
fn check_record(record: &PublicationInputs, manifest: &Manifest) -> Result<(), RdyError> {
    // HA1's upload bound first, then the version grammar every stored tag meets. The live
    // site's shorter bound on new names is not a stored tag's (version.rs MAX_VERSION_BYTES).
    if record.tag.len() > MAX_UPLOAD_TAG_BYTES {
        return Err(RdyError::new(
            E_LIMIT,
            format!("upload tag exceeds {MAX_UPLOAD_TAG_BYTES} bytes"),
            "reduce the tag name to the stated limit",
        ));
    }
    crate::version::parse_version(&record.tag)?;
    check_count(
        record.selection.len(),
        MAX_SELECTION_ROWS,
        LimitUnit::Entries,
    )?;
    if record.selection.windows(2).any(|w| w[0].id >= w[1].id) {
        return Err(unordered("selection rows"));
    }
    if manifest_hash(manifest, record.manifest_recipe)? != record.manifest_hash {
        return Err(bad_input(
            "the publication record does not match its manifest",
            "compute the record's manifest hash from this manifest",
        ));
    }
    validate_inputs(&record.render_inputs)
}

/// A writer that refuses any byte past `cap`.
struct Capped {
    out: Vec<u8>,
    cap: usize,
    over: bool,
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let fits = self
            .out
            .len()
            .checked_add(buf.len())
            .is_some_and(|n| n <= self.cap);
        if !fits {
            self.over = true;
            return Err(std::io::Error::other("over the cap"));
        }
        self.out.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The compact JSON of `value`, refused with `E_LIMIT` at more than `cap` bytes.
pub(crate) fn encode<T: Serialize>(value: &T, cap: usize) -> Result<Vec<u8>, RdyError> {
    let mut w = Capped {
        out: Vec::new(),
        cap,
        over: false,
    };
    match serde_json::to_writer(&mut w, value) {
        Ok(()) => Ok(w.out),
        Err(_) if w.over => Err(hub_limit(cap, LimitUnit::Bytes)),
        Err(_) => Err(bad_input(
            "the upload request could not be encoded",
            "check the publication inputs",
        )),
    }
}

/// The publish body: `{push, site, record, manifest}` and, only when given, `keep_latest`
/// beside `record`. The push id, site, record and manifest are checked first; the manifest's
/// files are written in path order. Over 268,435,456 bytes is `E_LIMIT`.
pub fn encode_publish(
    push: &str,
    site: &str,
    record: &PublicationInputs,
    manifest: &Manifest,
    keep_latest: Option<bool>,
) -> Result<Vec<u8>, RdyError> {
    check_push(push)?;
    check_site(site)?;
    check_record(record, manifest)?;
    let mut files: Vec<&ManifestEntry> = manifest.files.iter().collect();
    files.sort_by(|a, b| a.path.as_bytes().cmp(b.path.as_bytes()));
    let body = PublishBody {
        push,
        site,
        record: RecordBody {
            repo_id: record.repo_id,
            tag: &record.tag,
            landing: record.landing,
            profile: record.profile.as_ref(),
            selection: Rows(&record.selection),
            selection_hash: record.selection_hash,
            manifest_recipe: record.manifest_recipe,
            manifest_hash: record.manifest_hash,
            render_inputs: &record.render_inputs,
        },
        manifest: ManifestBody { files },
        keep_latest,
    };
    encode(&body, PUBLISH_REQUEST_BYTES)
}

// ---------------------------------------------------------------------------------------------
// URLs
// ---------------------------------------------------------------------------------------------

/// Whether a sync-base path is one absolute path: one leading slash, no query, fragment or
/// backslash, valid percent escapes, no dot segment (percent-encoded ones included) and no empty
/// segment but a trailing one.
fn base_path_ok(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    if rest.starts_with('/') || path.contains(['?', '#', '\\']) {
        return false;
    }
    let segments: Vec<&str> = rest.split('/').collect();
    let last = segments.len() - 1;
    segments.iter().enumerate().all(|(i, s)| {
        if s.is_empty() {
            return i == last;
        }
        let b = s.as_bytes();
        let escapes_ok = b.iter().enumerate().all(|(j, &c)| {
            c != b'%'
                || (b.get(j + 1).is_some_and(u8::is_ascii_hexdigit)
                    && b.get(j + 2).is_some_and(u8::is_ascii_hexdigit))
        });
        let dots = s.to_ascii_lowercase().replace("%2e", ".");
        escapes_ok && dots != "." && dots != ".."
    })
}

/// Raw checks every sync base passes: within 4096 bytes, no white space or control character.
fn base_text_ok(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_URL_BYTES
        && !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// An absolute HTTPS sync base, parsed: no userinfo, query or fragment, and a path
/// [`base_path_ok`] accepts. The raw path is checked before the URL parser normalizes it, so a
/// dot segment the parser would remove is refused; the parser's harmless normalizations (scheme
/// and host case, the default port, an empty path as `/`) are kept in its canonical text. The
/// origin is not checked here.
fn absolute_base(text: &str) -> Option<url::Url> {
    if !base_text_ok(text) || text.contains(['?', '#', '\\']) {
        return None;
    }
    if !text
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"))
    {
        return None;
    }
    let after = &text[8..];
    let (authority, raw_path) = after.split_at(after.find('/').unwrap_or(after.len()));
    if authority.is_empty()
        || authority.contains(['@', '%'])
        || !(raw_path.is_empty() || base_path_ok(raw_path))
    {
        return None;
    }
    let url = url::Url::parse(text).ok()?;
    let ok = url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.host_str().is_some_and(|h| !h.is_empty())
        && url.as_str().len() <= MAX_URL_BYTES
        && base_path_ok(url.path());
    ok.then_some(url)
}

/// The sync base of a discovery reply as a canonical absolute URL: a path on `install`, or an
/// HTTPS URL that `fence` admits (its refusal keeps the pin-aware fix). A listed origin adds no
/// trust.
fn resolve_base(fence: &OriginFence, install: &Origin, text: &str) -> Result<String, RdyError> {
    if !base_text_ok(text) {
        return Err(upstream_protocol());
    }
    if text.starts_with('/') {
        if !base_path_ok(text) {
            return Err(upstream_protocol());
        }
        let full = format!("{install}{text}");
        return absolute_base(&full)
            .map(String::from)
            .ok_or_else(upstream_protocol);
    }
    let https = text
        .get(..8)
        .is_some_and(|s| s.eq_ignore_ascii_case("https://"));
    if !https {
        return Err(upstream_protocol());
    }
    fence.check(text)?;
    let url = absolute_base(text).ok_or_else(upstream_protocol)?;
    // The canonical text names the origin the fence admitted.
    fence.check(url.as_str())?;
    Ok(url.into())
}

/// The URL of the fixed route `segments` under the context's sync base, with `query` pairs.
pub(crate) fn route(
    cx: &UploadContext,
    segments: &[&str],
    query: &[(&str, &str)],
) -> Result<String, RdyError> {
    let text = cx.sync_base.as_deref().ok_or_else(|| {
        bad_input(
            "the upload has no sync base",
            "run discovery for the remote first",
        )
    })?;
    let mut url = absolute_base(text).ok_or_else(|| {
        bad_input(
            "the sync base is not a valid upload address",
            "use the sync base that discovery returned",
        )
    })?;
    url.path_segments_mut()
        .map_err(|_| upstream_protocol())?
        .pop_if_empty()
        .extend(segments);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    let out: String = url.into();
    check_count(out.len(), MAX_URL_BYTES, LimitUnit::Bytes)?;
    Ok(out)
}

// ---------------------------------------------------------------------------------------------
// Exchanges and refusals
// ---------------------------------------------------------------------------------------------

/// Whether a step only reads hub state or may write it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Effect {
    Read,
    Write,
}

/// A reply outside the contract after the request was sent.
pub(crate) fn invalid_reply(effect: Effect) -> RdyError {
    match effect {
        Effect::Read => upstream_protocol(),
        Effect::Write => upstream_uncertain(),
    }
}

/// A reply at `status` outside the contract after the request was sent. A write's error names
/// the status in its message and carries it in `upstream_status`, so a proxy's reply (a 502,
/// say) is told apart from the hub's; it never quotes the body.
fn invalid_reply_at(effect: Effect, status: u16) -> RdyError {
    let mut e = invalid_reply(effect);
    if effect == Effect::Write {
        e.message = format!("{}; upstream answered {status}", e.message);
        e.upstream_status = Some(status);
    }
    e
}

/// One request of a step.
struct Exchange<'a> {
    effect: Effect,
    method: UploadMethod,
    url: &'a str,
    content_type: &'a str,
    body: Option<&'a mut dyn Read>,
    body_len: u64,
    reply_limit: usize,
    success: &'a [u16],
    encoding: BodyEncoding,
}

/// The upload request of one step: a write only when the step may write hub state.
fn upload_request(x: Exchange<'_>) -> UploadHttpRequest<'_> {
    UploadHttpRequest {
        method: x.method,
        destination: x.url,
        content_type: x.content_type,
        body: x.body,
        body_len: x.body_len,
        reply_limit: x.reply_limit,
        encoding: x.encoding,
        write: x.effect == Effect::Write,
    }
}

pub(crate) fn limits(bytes: usize, values: usize) -> JsonLimits {
    JsonLimits {
        bytes,
        depth: MAX_JSON_DEPTH,
        values,
        scalar_bytes: MAX_JSON_SCALAR_BYTES,
    }
}

/// `body` read as `T` within `limits`, then scanned whole for `bearer` and the token prefixes
/// (D-N8PR2); anything else is an invalid reply.
pub(crate) fn reply<T: DeserializeOwned>(
    body: &[u8],
    limits: JsonLimits,
    effect: Effect,
    bearer: &Secret,
) -> Result<T, RdyError> {
    let value = decode_bounded_json(body, limits).map_err(|_| invalid_reply(effect))?;
    if reply_echoes(body, Some(bearer), Prefixes::Check) {
        return Err(invalid_reply(effect));
    }
    Ok(value)
}

/// 1 to 64 upper-case ASCII letters, digits and underscores.
pub(crate) fn code_ok(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= MAX_ERROR_CODE_BYTES
        && code
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// At most 4096 bytes with no control character but LF.
fn text_ok(text: &str) -> bool {
    text.len() <= MAX_ERROR_TEXT_BYTES && !text.chars().any(|c| c.is_control() && c != '\n')
}

/// 1 to 4096 bytes with no control character.
fn id_ok(text: &str) -> bool {
    !text.is_empty() && text.len() <= MAX_ID_BYTES && !text.chars().any(char::is_control)
}

/// The static spelling of a recognized hub or core code, without a status check.
fn known_code(code: &str) -> Option<&'static str> {
    match api_error_entry(code, None) {
        Ok(Some((c, _))) => Some(c),
        _ => core_error_code(code),
    }
}

/// The hub's refusal of one tar entry, `file`, by its code alone: a recognized code is kept,
/// any other is the generic refusal.
fn entry_refusal(code: &str, file: &FileIdentity) -> RdyError {
    match known_code(code) {
        Some(code) => RdyError::new(
            code,
            format!("the hub refused publication file {}", file.hash),
            "fix what the code names, then publish again",
        ),
        None => upstream_refused(),
    }
}

/// The hub's refusal with a `code` that neither the hub code table nor core knows:
/// `E_UPSTREAM_REFUSED`, whose message names the code and quotes the hub's, with the hub's fix
/// (D-VYRZC). It carries the code as [`RdyError::upstream_code`]. The caller has checked all three
/// against the reply's bounds and token scan.
fn unknown_code_refusal(code: &str, message: &str, fix: String) -> RdyError {
    let mut e = RdyError::new(
        E_UPSTREAM_REFUSED,
        format!("{UPSTREAM_REFUSED_MESSAGE} with {code}: {message}"),
        fix,
    );
    e.upstream_code = Some(code.into());
    e
}

fn issue(dto: IssueDto) -> Issue {
    let severity = match dto.severity {
        SeverityDto::Error => Severity::Error,
        SeverityDto::Warning => Severity::Warning,
    };
    match known_code(&dto.code) {
        Some(code) => Issue {
            severity,
            code,
            block: dto.block,
            message: dto.message,
            fix: dto.fix,
        },
        None => {
            let unknown = unknown_code_refusal(&dto.code, &dto.message, dto.fix);
            Issue {
                severity,
                code: unknown.code,
                block: dto.block,
                message: unknown.message,
                fix: unknown.fix,
            }
        }
    }
}

/// The start of the request-id notice that ends every hub refusal ([`refusal`]).
const REQUEST_ID_NOTICE: &str = "hub request ";

/// Whether `e` is the hub's own refusal, a reply of the hub: every one [`refusal`] makes carries
/// the request-id notice, and no local refusal does.
pub(crate) fn is_hub_refusal(e: &RdyError) -> bool {
    e.issues.iter().any(|i| {
        i.code == E_UPSTREAM_REFUSED
            && i.fix == REQUEST_ID_FIX
            && i.message.starts_with(REQUEST_ID_NOTICE)
    })
}

fn notice(message: String, fix: &str) -> Issue {
    Issue {
        severity: Severity::Error,
        code: E_UPSTREAM_REFUSED,
        block: None,
        message,
        fix: fix.to_string(),
    }
}

/// A hub error object at a refusal `status`, as the caller's error. `None` for a body outside
/// the object's grammar or bounds, a known code at another status, a retry code without its
/// wait, or a body that echoes the bearer or a token prefix anywhere (ignored members included,
/// D-N8PR2): the body is then discarded whole.
fn refusal(status: u16, body: &[u8], cap: usize, bearer: &Secret) -> Option<RdyError> {
    let dto: ErrorDto = decode_bounded_json(body, limits(cap, MAX_JSON_VALUES)).ok()?;
    // The decoder stopped `issues` at its bound; each issue's text is checked here.
    let issues_ok = dto
        .issues
        .iter()
        .all(|i| code_ok(&i.code) && text_ok(&i.message) && text_ok(&i.fix));
    let shape_ok = code_ok(&dto.code)
        && text_ok(&dto.message)
        && text_ok(&dto.fix)
        && id_ok(&dto.request_id)
        && issues_ok
        && dto
            .retry_after
            .is_none_or(|n| (1..=MAX_RETRY_AFTER_SECONDS).contains(&n));
    if !shape_ok {
        return None;
    }
    // The raw body, and every key and string of the whole body at any depth: the decoded
    // members, `corrected` and ignored members alike, as given and percent-decoded.
    if reply_echoes(body, Some(bearer), Prefixes::Check) {
        return None;
    }
    // The pair first, so a code with several statuses reaches each of its rows.
    let code = match api_error_entry(&dto.code, Some(status)) {
        Err(_) => return None,
        Ok(Some((code, _))) => Some(code),
        Ok(None) => core_error_code(&dto.code),
    };
    if code.is_some_and(|c| RETRY_CODES.contains(&c)) && dto.retry_after.is_none() {
        return None;
    }
    let mut e = match code {
        Some(code) => RdyError::new(code, dto.message, dto.fix),
        None => unknown_code_refusal(&dto.code, &dto.message, dto.fix),
    };
    e.hub_get_cap = get_cap_marker(&dto.code, dto.args.as_ref());
    e.issues = dto.issues.into_iter().map(issue).collect();
    e.issues.push(notice(
        format!("{REQUEST_ID_NOTICE}{}", dto.request_id),
        REQUEST_ID_FIX,
    ));
    if let Some(n) = dto.retry_after {
        e.upstream_retry_after = Some(n);
        e.issues
            .push(notice(format!("retry after {n} seconds"), RETRY_FIX));
    }
    Some(e)
}

/// A step's error, split by whether it is the hub's own refusal (a hub error object at a refusal
/// status) or anything else: a local refusal, a transport failure or an invalid reply.
pub(crate) enum PostError {
    Refused(RdyError),
    Other(RdyError),
}

impl PostError {
    /// The error, whichever kind it is.
    pub(crate) fn into_error(self) -> RdyError {
        match self {
            PostError::Refused(e) | PostError::Other(e) => e,
        }
    }
}

impl HttpPublishWire {
    /// Sends one request: the success body, or the step's error. Nothing is retried.
    fn exchange(&self, cx: &UploadContext, x: Exchange<'_>) -> Result<Vec<u8>, RdyError> {
        self.exchange_split(cx, x).map_err(PostError::into_error)
    }

    /// [`exchange`](Self::exchange), with the hub's refusal told apart from every other error.
    fn exchange_split(&self, cx: &UploadContext, x: Exchange<'_>) -> Result<Vec<u8>, PostError> {
        let (effect, success, reply_limit) = (x.effect, x.success, x.reply_limit);
        let sent = self.transport.upload(
            &cx.install,
            cx.ca_file.as_deref(),
            &cx.claim,
            &cx.bearer,
            upload_request(x),
        );
        let (status, body) = sent.map_err(|f| PostError::Other(failed(cx, effect, f)))?;
        if success.contains(&status) {
            return Ok(body);
        }
        Err(refused(cx, effect, status, &body, reply_limit))
    }

    /// `POST <url>` of a read step with the JSON body `json` as `content_type`, whose reply at
    /// status 200 streams to `sink`, at most `limit` bytes; a refusal is read within
    /// [`REPLY_BYTES`]. `reply` is what the request offers: with
    /// [`ReplyEncoding::ZstdOrIdentity`] the reply may be one zstd stream, and `limit` counts
    /// its decoded bytes. Returns the bytes streamed, decoded.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_streamed(
        &self,
        cx: &UploadContext,
        url: &str,
        content_type: &str,
        json: Vec<u8>,
        sink: &mut dyn Write,
        limit: u64,
        reply: ReplyEncoding,
    ) -> Result<u64, RdyError> {
        let effect = Effect::Read;
        let len = u64::try_from(json.len()).map_err(|_| hub_limit(usize::MAX, LimitUnit::Bytes))?;
        let mut body = Cursor::new(json);
        let sent = self.transport.upload_streamed(
            &cx.install,
            cx.ca_file.as_deref(),
            &cx.claim,
            &cx.bearer,
            UploadHttpRequest {
                method: UploadMethod::Post,
                destination: url,
                content_type,
                body: Some(&mut body),
                body_len: len,
                reply_limit: REPLY_BYTES,
                encoding: BodyEncoding::Identity,
                write: false,
            },
            ReplySink {
                status: 200,
                out: sink,
                limit,
                encoding: reply,
            },
        );
        let (status, body, n) = sent.map_err(|f| failed(cx, effect, f))?;
        if status == 200 {
            return Ok(n);
        }
        Err(refused(cx, effect, status, &body, REPLY_BYTES).into_error())
    }

    /// A JSON POST of a step.
    fn post_json(
        &self,
        cx: &UploadContext,
        effect: Effect,
        url: &str,
        json: Vec<u8>,
        reply_limit: usize,
        success: &[u16],
    ) -> Result<Vec<u8>, RdyError> {
        self.post_as(
            cx,
            effect,
            url,
            "application/json",
            json,
            reply_limit,
            success,
        )
    }

    /// [`post_as`](Self::post_as), with the hub's refusal told apart from every other error.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_split(
        &self,
        cx: &UploadContext,
        effect: Effect,
        url: &str,
        content_type: &str,
        json: Vec<u8>,
        reply_limit: usize,
        success: &[u16],
    ) -> Result<Vec<u8>, PostError> {
        let len = u64::try_from(json.len())
            .map_err(|_| PostError::Other(hub_limit(usize::MAX, LimitUnit::Bytes)))?;
        let mut body = Cursor::new(json);
        self.exchange_split(
            cx,
            Exchange {
                effect,
                method: UploadMethod::Post,
                url,
                content_type,
                body: Some(&mut body),
                body_len: len,
                reply_limit,
                success,
                encoding: BodyEncoding::Identity,
            },
        )
    }

    /// A POST of a step whose JSON body is sent as `content_type`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn post_as(
        &self,
        cx: &UploadContext,
        effect: Effect,
        url: &str,
        content_type: &str,
        json: Vec<u8>,
        reply_limit: usize,
        success: &[u16],
    ) -> Result<Vec<u8>, RdyError> {
        let len = u64::try_from(json.len()).map_err(|_| hub_limit(usize::MAX, LimitUnit::Bytes))?;
        let mut body = Cursor::new(json);
        self.exchange(
            cx,
            Exchange {
                effect,
                method: UploadMethod::Post,
                url,
                content_type,
                body: Some(&mut body),
                body_len: len,
                reply_limit,
                success,
                encoding: BodyEncoding::Identity,
            },
        )
    }
}

impl HttpPublishWire {
    /// `POST <url>` of a put step (objects/put or files/put): `len` bytes of `body` as
    /// `content_type`, as one zstd frame with `Content-Encoding: zstd` when `cx.zstd` and the
    /// frame is smaller than the body, else as they are. `len` and every bound count the bytes before compression; the frame is made
    /// before the request, so a body that fails to read sends nothing.
    fn put(
        &self,
        cx: &UploadContext,
        url: &str,
        content_type: &str,
        body: &mut dyn Read,
        len: u64,
        reply_limit: usize,
    ) -> Result<Vec<u8>, RdyError> {
        let mut spooled;
        let (body, body_len, encoding): (&mut dyn Read, u64, BodyEncoding) = if cx.zstd {
            let (file, n, encoding) = zstd_frame(body, len)?;
            spooled = file;
            (&mut spooled, n, encoding)
        } else {
            (body, len, BodyEncoding::Identity)
        };
        self.exchange(
            cx,
            Exchange {
                effect: Effect::Write,
                method: UploadMethod::Post,
                url,
                content_type,
                body: Some(body),
                body_len,
                reply_limit,
                success: &[200, 201],
                encoding,
            },
        )
    }
}

/// A failed exchange of a step of `effect` as the step's error.
fn failed(cx: &UploadContext, effect: Effect, f: HubFailure) -> RdyError {
    match f {
        HubFailure::Local(e) => e,
        HubFailure::Transport { may_have_sent } => {
            if effect == Effect::Write && may_have_sent {
                upstream_uncertain()
            } else {
                upstream_transport()
            }
        }
        // A redirect or a reply over its bounds: the request was sent.
        HubFailure::Protocol => invalid_reply(effect),
        f => f.into_error(&cx.install),
    }
}

/// A reply of `status` that is not the step's success, as the step's error: the hub's refusal
/// when it is a valid hub error object at a refusal status, else an invalid reply.
fn refused(
    cx: &UploadContext,
    effect: Effect,
    status: u16,
    body: &[u8],
    reply_limit: usize,
) -> PostError {
    if (200..300).contains(&status) {
        return PostError::Other(invalid_reply_at(effect, status));
    }
    match refusal(status, body, reply_limit, &cx.bearer) {
        Some(e) => PostError::Refused(e),
        None => PostError::Other(invalid_reply_at(effect, status)),
    }
}

/// The state reply's checks for a publish upload; it clamps the limits to core's caps.
fn check_state(st: &mut PublishState) -> bool {
    check_state_with(
        st,
        &|name| KNOWN_INCOMPATIBLE.contains(&name),
        Some(formats().stream),
    )
}

/// The state reply's checks; it clamps the limits to core's caps. An incompatible feature is
/// refused unless `incompatible_known` knows its name; with `stream`, the hub must read that
/// stream format.
fn check_state_with(
    st: &mut PublishState,
    incompatible_known: &dyn Fn(&str) -> bool,
    stream: Option<u32>,
) -> bool {
    let semver_ok = |v: &str| semver::Version::parse(v).is_ok();
    let versions_ok = semver_ok(&st.rdy) && st.min_rdy.as_deref().is_none_or(semver_ok);
    let streams_ok = formats_ok(&st.stream_read)
        && formats_ok(&st.stream_write)
        && stream.is_none_or(|f| st.stream_read.contains(&f));
    let names_ok = st.features.len() <= MAX_FEATURES
        && st.features.iter().all(|f| {
            !f.name.is_empty()
                && f.name.len() <= MAX_FEATURE_NAME_BYTES
                && f.name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        })
        && st.features.windows(2).all(|w| w[0].name < w[1].name);
    // Only an incompatible feature this client does not know is refused.
    let features_ok = st
        .features
        .iter()
        .all(|f| f.class != FeatureClass::Incompatible || incompatible_known(&f.name));
    let caps = [
        (&mut st.batch_bytes, CORE_BATCH_BYTES),
        (&mut st.batch_records, CORE_BATCH_RECORDS),
        (&mut st.quarantine_seconds, CORE_QUARANTINE_SECONDS),
        (&mut st.artifact_bytes, CORE_ARTIFACT_BYTES),
        (&mut st.artifact_files, CORE_ARTIFACT_FILES),
    ];
    let mut limits_ok = true;
    for (value, cap) in caps {
        limits_ok &= *value > 0;
        *value = (*value).min(cap);
    }
    // A tag name is a version, as publish reads the one it is asked for.
    let published_ok = st.published_tags.as_deref().is_none_or(|tags| {
        tags.len() <= MAX_PUBLISHED_TAGS && tags.iter().all(|t| parse_version(t).is_ok())
    });
    versions_ok && streams_ok && names_ok && features_ok && limits_ok && published_ok
}

impl HttpPublishWire {
    /// `POST <base>/state` with the encoded request `json` as `content_type`: the decoded reply,
    /// unchecked.
    pub(crate) fn state_as(
        &self,
        cx: &UploadContext,
        json: Vec<u8>,
        content_type: &str,
    ) -> Result<PublishState, RdyError> {
        let url = route(cx, &["state"], &[])?;
        let body = self.post_as(
            cx,
            Effect::Read,
            &url,
            content_type,
            json,
            REPLY_BYTES,
            &[200],
        )?;
        reply(
            &body,
            limits(REPLY_BYTES, MAX_JSON_VALUES),
            Effect::Read,
            &cx.bearer,
        )
    }

    /// `POST <base>/known` (push form) with the body sent as `content_type`: the keys of `keys`
    /// the hub lacks, a sorted, unique subset of them.
    pub(crate) fn known_as(
        &self,
        cx: &UploadContext,
        push: &str,
        keys: &[ObjectKey],
        content_type: &str,
    ) -> Result<Vec<ObjectKey>, RdyError> {
        check_push(push)?;
        check_entries(keys.len(), MAX_KNOWN_KEYS, "object key")?;
        if keys.windows(2).any(|w| w[0] >= w[1]) {
            return Err(unordered("object keys"));
        }
        let url = route(cx, &["known"], &[])?;
        let json = encode(&KnownBody { push, keys }, KNOWN_REQUEST_BYTES)?;
        let body = self.post_as(
            cx,
            Effect::Read,
            &url,
            content_type,
            json,
            KNOWN_REPLY_BYTES,
            &[200],
        )?;
        // Per key, one element and two members: 3 values, with headroom for added members.
        let values = known_values(keys.len(), 3);
        let dto: MissingKeys = reply(
            &body,
            limits(KNOWN_REPLY_BYTES, values),
            Effect::Read,
            &cx.bearer,
        )?;
        let missing: Vec<ObjectKey> = dto.missing.into_iter().map(ObjectKey::from).collect();
        let subset = missing.windows(2).all(|w| w[0] < w[1])
            && missing.iter().all(|k| keys.binary_search(k).is_ok());
        if !subset {
            return Err(upstream_protocol());
        }
        Ok(missing)
    }
}

/// The sync exchange's state reply checks (D-4XHPH, D-N8PR2): those of a publish upload, with
/// every feature of the real registry known and no stream format required; the exchange checks
/// the stream format it sends. It clamps the limits to core's caps.
pub(crate) fn check_sync_state(st: &mut PublishState) -> bool {
    let registry = rdy_store::format::registered_features();
    check_state_with(st, &|name| registry.iter().any(|f| f.name == name), None)
}

impl PublishWire for HttpPublishWire {
    fn discovery(&self, cx: &UploadContext, remote: &str) -> Result<Discovery, RdyError> {
        let remote = RemoteUrl::parse(remote)?;
        let body = self.exchange(
            cx,
            Exchange {
                effect: Effect::Read,
                method: UploadMethod::Get,
                url: remote.as_str(),
                content_type: SYNC_MEDIA_TYPE,
                body: None,
                body_len: 0,
                reply_limit: REPLY_BYTES,
                success: &[200],
                encoding: BodyEncoding::Identity,
            },
        )?;
        let dto: DiscoveryDto = reply(
            &body,
            limits(REPLY_BYTES, MAX_JSON_VALUES),
            Effect::Read,
            &cx.bearer,
        )?;
        let p = &dto.protocols;
        let protocols_ok = !p.is_empty()
            && p.len() <= MAX_PROTOCOLS
            && p.iter().all(|&v| v > 0)
            && p.iter().enumerate().all(|(i, v)| !p[..i].contains(v))
            && p.contains(&SYNC_PROTOCOL);
        if !protocols_ok {
            return Err(upstream_protocol());
        }
        let sync_base = resolve_base(self.transport.fence(), &cx.install, &dto.sync_base)?;
        Ok(Discovery {
            sync_base,
            protocols: dto.protocols,
        })
    }

    fn state(&self, cx: &UploadContext, request: &StateRequest) -> Result<PublishState, RdyError> {
        check_state_request(cx, request)?;
        let json = encode(request, STATE_REQUEST_BYTES)?;
        let mut st = self.state_as(cx, json, "application/json")?;
        if !check_state(&mut st) {
            return Err(upstream_protocol());
        }
        Ok(st)
    }

    fn known(
        &self,
        cx: &UploadContext,
        push: &str,
        keys: &[ObjectKey],
    ) -> Result<Vec<ObjectKey>, RdyError> {
        self.known_as(cx, push, keys, "application/json")
    }

    fn put_objects(
        &self,
        cx: &UploadContext,
        push: &str,
        body: &mut dyn Read,
        len: u64,
    ) -> Result<ObjectPut, RdyError> {
        check_push(push)?;
        let url = route(cx, &["objects", "put"], &[("push", push)])?;
        let reply_body = self.put(cx, &url, "application/octet-stream", body, len, REPLY_BYTES)?;
        reply(
            &reply_body,
            limits(REPLY_BYTES, MAX_JSON_VALUES),
            Effect::Write,
            &cx.bearer,
        )
    }

    /// The prepared batch as it is: its frame with `Content-Encoding: zstd` when the context
    /// takes zstd and the batch was framed, else its own bytes. Nothing is compressed here; the
    /// send's checks are [`HttpPublishWire::put_objects`]'s.
    fn put_objects_prepared(
        &self,
        cx: &UploadContext,
        push: &str,
        body: &mut PreparedObjectBody,
    ) -> Result<ObjectPut, RdyError> {
        check_push(push)?;
        let url = route(cx, &["objects", "put"], &[("push", push)])?;
        let (file, body_len, encoding) = body.wire(cx.zstd)?;
        let reply_body = self.exchange(
            cx,
            Exchange {
                effect: Effect::Write,
                method: UploadMethod::Post,
                url: &url,
                content_type: "application/octet-stream",
                body: Some(file),
                body_len,
                reply_limit: REPLY_BYTES,
                success: &[200, 201],
                encoding,
            },
        )?;
        reply(
            &reply_body,
            limits(REPLY_BYTES, MAX_JSON_VALUES),
            Effect::Write,
            &cx.bearer,
        )
    }

    fn known_files(
        &self,
        cx: &UploadContext,
        push: &str,
        files: &[FileIdentity],
    ) -> Result<Vec<Hash>, RdyError> {
        check_push(push)?;
        check_entries(files.len(), MAX_KNOWN_FILES, "file")?;
        let mut held: Vec<Hash> = files.iter().map(|f| f.hash).collect();
        held.sort_unstable();
        if held.windows(2).any(|w| w[0] == w[1]) {
            return Err(unordered("file hashes"));
        }
        let url = route(cx, &["files", "known"], &[])?;
        let json = encode(&FilesKnownBody { push, files }, FILES_KNOWN_REQUEST_BYTES)?;
        let body = self.post_json(
            cx,
            Effect::Read,
            &url,
            json,
            FILES_KNOWN_REPLY_BYTES,
            &[200],
        )?;
        // One element per hash, with headroom for added members.
        let values = known_values(files.len(), 1);
        let dto: MissingFiles = reply(
            &body,
            limits(FILES_KNOWN_REPLY_BYTES, values),
            Effect::Read,
            &cx.bearer,
        )?;
        let missing: Vec<Hash> = dto.missing.into_iter().map(|h| h.0).collect();
        let subset = missing.windows(2).all(|w| w[0] < w[1])
            && missing.iter().all(|h| held.binary_search(h).is_ok());
        if !subset {
            return Err(upstream_protocol());
        }
        Ok(missing)
    }

    fn put_file(
        &self,
        cx: &UploadContext,
        push: &str,
        file: &FileIdentity,
        media_type: &str,
        body: &mut dyn Read,
    ) -> Result<FileIdentity, RdyError> {
        check_push(push)?;
        let hash = file.hash.to_string();
        let url = route(cx, &["files", "put"], &[("push", push), ("hash", &hash)])?;
        let reply_body = self.put(cx, &url, media_type, body, file.size, REPLY_BYTES)?;
        let held: FileIdentity = reply(
            &reply_body,
            limits(REPLY_BYTES, MAX_JSON_VALUES),
            Effect::Write,
            &cx.bearer,
        )?;
        if held != *file {
            return Err(upstream_uncertain());
        }
        Ok(held)
    }

    fn put_files(
        &self,
        cx: &UploadContext,
        push: &str,
        batch: &mut dyn FileBatch,
    ) -> Result<Vec<Result<FileIdentity, RdyError>>, RdyError> {
        check_push(push)?;
        let files: Vec<FileIdentity> = batch.files().to_vec();
        check_entries(files.len(), MAX_KNOWN_FILES, "file")?;
        let mut held: Vec<Hash> = files.iter().map(|f| f.hash).collect();
        held.sort_unstable();
        if held.windows(2).any(|w| w[0] == w[1]) {
            return Err(bad_input(
                "the tar body names a file hash twice",
                "name each file once",
            ));
        }
        let len = tar_len(&files).ok_or_else(|| hub_limit(usize::MAX, LimitUnit::Bytes))?;
        let url = route(cx, &["files", "put"], &[("push", push)])?;
        let mut body = TarBody::new(batch);
        let reply_body = self.put(
            cx,
            &url,
            TAR_MEDIA_TYPE,
            &mut body,
            len,
            FILES_KNOWN_REPLY_BYTES,
        )?;
        // Three values per item, with headroom for added members.
        let dto: FilesPut = reply(
            &reply_body,
            limits(FILES_KNOWN_REPLY_BYTES, known_values(files.len(), 3)),
            Effect::Write,
            &cx.bearer,
        )?;
        if dto.files.len() != files.len() {
            return Err(upstream_uncertain());
        }
        dto.files
            .into_iter()
            .zip(&files)
            .map(|(item, file)| match (item.size, item.code) {
                _ if item.hash.0 != file.hash => Err(upstream_uncertain()),
                (Some(size), None) if size == file.size => Ok(Ok(*file)),
                (None, Some(code)) if code_ok(&code) => Ok(Err(entry_refusal(&code, file))),
                _ => Err(upstream_uncertain()),
            })
            .collect()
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
        let json = encode_publish(push, site, record, manifest, keep_latest)?;
        let url = route(cx, &["publish"], &[])?;
        let body = self.post_json(cx, Effect::Write, &url, json, REPLY_BYTES, &[200, 201])?;
        let c: Candidate = reply(
            &body,
            limits(REPLY_BYTES, MAX_JSON_VALUES),
            Effect::Write,
            &cx.bearer,
        )?;
        let ok =
            id_ok(&c.id) && c.state == "candidate" && c.url.len() <= MAX_URL_BYTES && id_ok(&c.url);
        if !ok {
            return Err(upstream_uncertain());
        }
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn fence() -> (OriginFence, Origin) {
        let install = Origin::parse("https://hub.invalid").unwrap();
        (OriginFence::new(install.clone(), []).unwrap(), install)
    }

    /// The spellings of one admitted base that a URL parser normalizes are taken canonically.
    #[test]
    fn hpb7_a_sync_base_takes_harmless_normalization() {
        let (fence, install) = fence();
        for (given, canonical) in [
            ("https://hub.invalid", "https://hub.invalid/"),
            ("HTTPS://hub.invalid/sync", "https://hub.invalid/sync"),
            ("https://HUB.invalid/sync", "https://hub.invalid/sync"),
            ("https://hub.invalid:443/sync", "https://hub.invalid/sync"),
            ("HTTPS://Hub.Invalid:443", "https://hub.invalid/"),
            ("https://hub.invalid/sync", "https://hub.invalid/sync"),
            ("/sync/v1", "https://hub.invalid/sync/v1"),
        ] {
            assert_eq!(
                resolve_base(&fence, &install, given).ok().as_deref(),
                Some(canonical),
                "{given}"
            );
        }
        // Each hostile spelling stays refused: the raw path is checked before normalization.
        for bad in [
            "https://hub.invalid/a/../sync",
            "HTTPS://HUB.invalid:443/a/./b",
            "https://hub.invalid/a/%2e%2E/sync",
            "https://hub.invalid/a/.%2e",
            "https://hub.invalid/sync/..",
            "https://hub.invalid//sync",
            "https://hub.invalid/sync?x=1",
            "https://hub.invalid/sync#f",
            "https://u@hub.invalid/sync",
            "https://hub.invalid\\sync",
            "https://hub.invalid:444/sync",
            "https://other.invalid/sync",
            "http://hub.invalid/sync",
        ] {
            assert!(resolve_base(&fence, &install, bad).is_err(), "{bad}");
        }
    }

    /// Only a step that may write hub state is sent as a write, so only it gets the longer
    /// time. The sync `write` route and every publish step go through [`upload_request`].
    #[test]
    fn r6503_publish_and_sync_write_steps_are_writes() {
        for (effect, write) in [(Effect::Write, true), (Effect::Read, false)] {
            let request = upload_request(Exchange {
                effect,
                method: UploadMethod::Post,
                url: "https://hub.invalid/sync/v1/write",
                content_type: "application/json",
                body: None,
                body_len: 0,
                reply_limit: REPLY_BYTES,
                success: &[200],
                encoding: BodyEncoding::Identity,
            });
            assert_eq!(request.write, write);
        }
    }

    /// A known reply's `bytes` member is optional: absent is none, a count within the batch's
    /// byte cap is kept, and one over it is a bad reply.
    #[test]
    fn r6609_bytes_member_is_optional() {
        let key = |member: &str| {
            let hash = "ab".repeat(32);
            serde_json::from_str::<KeyWire>(&format!(r#"{{"kind":1,"hash":"{hash}"{member}}}"#))
                .unwrap()
        };
        assert_eq!(key("").bytes, None);
        assert_eq!(key(r#","bytes":500"#).bytes, Some(500));
        assert_eq!(record_bytes_within(500, 500).unwrap(), 500);
        let over = record_bytes_within(501, 500).unwrap_err();
        assert_eq!(over.code, crate::error::E_UPSTREAM_PROTOCOL);
        // the known pull page keeps the bytes of the keys that name them
        let (a, b) = ("ab".repeat(32), "cd".repeat(32));
        let body = format!(
            r#"{{"keys":[{{"bytes":500,"hash":"{a}","kind":1}},{{"hash":"{b}","kind":1}}],"next":null}}"#
        );
        let bearer = crate::hub_types::Secret::new("<token>");
        let page = crate::hub_sync_wire::decode_known_page(body.as_bytes(), &bearer).unwrap();
        assert_eq!(
            page.bytes.into_iter().collect::<Vec<_>>(),
            [(ObjectKey::from(key("")), 500)]
        );
    }

    /// `core_features` is optional: absent is none, a list of any strings is kept as given, and
    /// `null` is refused as any other wrong type is (D-NS20R).
    #[test]
    fn r6508_core_features_is_optional() {
        let base = serde_json::json!({
            "canon": null,
            "repo_id": null,
            "rdy": "0.61.0",
            "stream_read": [2, 4],
            "stream_write": [2, 4],
            "features": [],
            "min_rdy": null,
            "batch_bytes": 1,
            "batch_records": 1,
            "quarantine_seconds": 1,
            "profile": null,
            "audience": null,
            "artifact_bytes": 1,
            "artifact_files": 1,
        });
        let parse = |v: &serde_json::Value| serde_json::from_value::<PublishState>(v.clone());
        let mut st = parse(&base).unwrap();
        assert_eq!(st.core_features, None);
        assert!(check_state_with(&mut st, &|_| true, None));

        let mut with = base.clone();
        with["core_features"] = serde_json::json!(["neighbor_plan", "Not A Name!", ""]);
        let mut st = parse(&with).unwrap();
        assert_eq!(
            st.core_features,
            Some(vec![
                "neighbor_plan".to_string(),
                "Not A Name!".to_string(),
                String::new()
            ])
        );
        // the names are not checked
        assert!(check_state_with(&mut st, &|_| true, None));
        with["core_features"] = serde_json::json!([]);
        assert_eq!(parse(&with).unwrap().core_features, Some(vec![]));

        for wrong in [
            serde_json::Value::Null,
            serde_json::json!("neighbor_plan"),
            serde_json::json!([1]),
            serde_json::json!({}),
        ] {
            let mut bad = base.clone();
            bad["core_features"] = wrong.clone();
            assert!(parse(&bad).is_err(), "{wrong}");
        }
    }

    /// `published_tags` is optional (D-775RA): at most 100,000 names, each a tag name; a longer
    /// list, a name that is no tag name and `null` break the contract.
    #[test]
    fn r66012_published_tags_bounds() {
        let base = serde_json::json!({
            "canon": null,
            "repo_id": null,
            "rdy": "0.66.0",
            "stream_read": [2, 4],
            "stream_write": [2, 4],
            "features": [],
            "min_rdy": null,
            "batch_bytes": 1,
            "batch_records": 1,
            "quarantine_seconds": 1,
            "profile": null,
            "audience": null,
            "artifact_bytes": 1,
            "artifact_files": 1,
        });
        // the state step's own reading: a reply outside the contract is a protocol error
        let read = |published: Option<serde_json::Value>| {
            let mut v = base.clone();
            if let Some(p) = published {
                v["published_tags"] = p;
            }
            let body = serde_json::to_vec(&v).unwrap();
            let mut st: PublishState = reply(
                &body,
                limits(16 * REPLY_BYTES, MAX_JSON_VALUES),
                Effect::Read,
                &Secret::new("bearer"),
            )?;
            if check_state_with(&mut st, &|_| true, None) {
                Ok(st.published_tags)
            } else {
                Err(upstream_protocol())
            }
        };
        let names = |n: usize| (0..n).map(|i| format!("v1.0.{i}")).collect::<Vec<_>>();
        assert_eq!(read(None).unwrap(), None);
        assert_eq!(read(Some(serde_json::json!([]))).unwrap(), Some(vec![]));
        let most = read(Some(serde_json::json!(names(100_000)))).unwrap();
        assert_eq!(most.map(|m| m.len()), Some(100_000));
        let good = serde_json::json!(["v1.2.0", "2.0.0-rc.1"]);
        assert!(read(Some(good)).is_ok());
        for (case, wrong) in [
            ("too many", serde_json::json!(names(100_001))),
            ("not a version", serde_json::json!(["v1.0.0", "latest"])),
            ("empty", serde_json::json!([""])),
            ("build metadata", serde_json::json!(["v1.0.0+x"])),
            ("null", serde_json::Value::Null),
            ("not a list", serde_json::json!("v1.0.0")),
            ("not a name", serde_json::json!([1])),
        ] {
            let code = read(Some(wrong)).map(|_| ()).map_err(|e| e.code);
            assert_eq!(code, Err(crate::error::E_UPSTREAM_PROTOCOL), "{case}");
        }
    }

    thread_local! {
        static BUILT: Cell<usize> = const { Cell::new(0) };
    }

    /// An element that counts how many times it is built.
    struct Probe;

    impl<'de> Deserialize<'de> for Probe {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Probe, D::Error> {
            de::IgnoredAny::deserialize(d)?;
            BUILT.with(|b| b.set(b.get() + 1));
            Ok(Probe)
        }
    }

    #[derive(Deserialize)]
    struct Three {
        #[serde(deserialize_with = "at_most::<_, _, 3>")]
        list: Vec<Probe>,
    }

    /// A bounded list builds no element past its bound: the next one is skipped, then refused.
    #[test]
    fn hpb7_a_bounded_list_builds_nothing_past_its_bound() {
        BUILT.with(|b| b.set(0));
        let ok: Three = serde_json::from_str(r#"{"list":[1,2,3]}"#).unwrap();
        assert_eq!((ok.list.len(), BUILT.with(Cell::get)), (3, 3));
        BUILT.with(|b| b.set(0));
        let long = format!(
            r#"{{"list":[{}]}}"#,
            vec!["{\"a\":\"b\"}"; 10_000].join(",")
        );
        assert!(serde_json::from_str::<Three>(&long).is_err());
        assert_eq!(BUILT.with(Cell::get), 3);
    }
}
