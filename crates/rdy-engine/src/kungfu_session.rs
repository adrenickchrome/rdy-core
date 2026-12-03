//! Session-bound kungfu values (D-FPHWP, D-Y18E1, O4): a ruleset's value for one agent session.
//!
//! A value binds the caller's actor and optional run, one ruleset's load handle and source rows,
//! and the serving project's private secret. Nothing per session is stored: the value is derived
//! again on every call, so a current value that a caller supplies proves that it holds the text
//! for this session.
//!
//! The secret is exactly [`SECRET_BYTES`] bytes of OS randomness in `.rdy/run/kungfu-secret`,
//! outside the store, its dumps and its clones. It is made once: create-new, flush the file,
//! then flush the run directory. Creators take `.rdy/run/kungfu-secret.lock` first, so a reader
//! never takes a secret that another process is still writing; a reader that finds a complete
//! secret takes no lock. An existing secret is never replaced. A link, a file that is not
//! regular or not private, a wrong length or a read failure refuses with one fixed `E_IO`
//! ([`SECRET_MESSAGE`], [`SECRET_FIX`]) that names no secret byte and no OS error.
//!
//! A projectless server with no meta project uses one process-local secret
//! ([`SessionValues::ephemeral`]) and makes no path.
use crate::embedded_guide;
use crate::error::{E_BAD_INPUT, E_IO, E_LIMIT, RdyError};
use crate::instructions::Caller;
use rdy_store::{fileid, pio};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// The secret's file name, in `.rdy/run`.
pub const SECRET_NAME: &str = "kungfu-secret";
/// The lock file a creator holds while it makes the secret, in `.rdy/run`. It is never removed.
pub const SECRET_LOCK_NAME: &str = "kungfu-secret.lock";
/// The bytes of a secret.
pub const SECRET_BYTES: usize = 32;
/// The domain of the value digest.
pub const DOMAIN: &[u8] = b"rdy-kungfu-session-1\0";
/// The message of every secret refusal.
pub const SECRET_MESSAGE: &str = "cannot read the private kungfu secret";
/// Its fix.
pub const SECRET_FIX: &str = "repair .rdy/run/kungfu-secret, then load the ruleset again";
const RUN_DIR: &str = "run";

/// One ruleset's source text: its qualified load handle and its rows (instruction id and source
/// text) in delivery order. A delivered value line is never part of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RulesetText {
    pub handle: String,
    pub rows: Vec<(String, String)>,
}

impl RulesetText {
    /// The built-in ruleset `name` (no `rdy:` prefix), from the compiled guide's source rows.
    pub fn builtin(name: &str) -> Option<RulesetText> {
        embedded_guide::RULESETS
            .iter()
            .find(|s| s.name == name)
            .map(|s| RulesetText {
                handle: format!("rdy:{}", s.name),
                rows: s
                    .rows
                    .iter()
                    .map(|r| (r.id.to_string(), r.text.to_string()))
                    .collect(),
            })
    }
}

/// The deriver of one project's session values. It holds the secret; its debug form shows none.
#[derive(Clone)]
pub struct SessionValues {
    secret: [u8; SECRET_BYTES],
}

impl fmt::Debug for SessionValues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionValues { .. }")
    }
}

/// The one process-local secret of a projectless server.
static EPHEMERAL: Mutex<Option<[u8; SECRET_BYTES]>> = Mutex::new(None);

impl SessionValues {
    /// The values of the project whose `.rdy` directory is `rdy_dir`: its secret, made on first
    /// use from the OS random source.
    pub fn open(rdy_dir: &Path) -> Result<SessionValues, RdyError> {
        SessionValues::open_with(rdy_dir, &os_random)
    }

    /// [`SessionValues::open`] with the random source given. The source is asked only when no
    /// complete secret is there, before the creator's lock is taken.
    #[doc(hidden)]
    pub fn open_with(
        rdy_dir: &Path,
        random: &(dyn Fn(&mut [u8]) -> io::Result<()> + Sync),
    ) -> Result<SessionValues, RdyError> {
        let secret = project_secret(rdy_dir, random).map_err(|Refused| refusal())?;
        Ok(SessionValues { secret })
    }

    /// The values of a projectless server with no meta project: one random secret per process,
    /// made on first use. No path is made.
    pub fn ephemeral() -> Result<SessionValues, RdyError> {
        let mut held = EPHEMERAL.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(secret) = *held {
            return Ok(SessionValues { secret });
        }
        let v = SessionValues::ephemeral_with(&os_random)?;
        *held = Some(v.secret);
        Ok(v)
    }

    /// A process-local secret from the random source given, outside the process's one secret.
    #[doc(hidden)]
    pub fn ephemeral_with(
        random: &(dyn Fn(&mut [u8]) -> io::Result<()> + Sync),
    ) -> Result<SessionValues, RdyError> {
        let mut secret = [0u8; SECRET_BYTES];
        random(&mut secret).map_err(|_| refusal())?;
        Ok(SessionValues { secret })
    }

    /// The value of `ruleset` for `caller`: `kf-` and the first four bytes, as eight lower-case
    /// hex digits, of the SHA-256 of [`DOMAIN`], the secret, then the actor, the run, the handle,
    /// the row count and each row's id and text. Every string is its UTF-8 bytes after their
    /// length; every length and the count are unsigned 64-bit little-endian. An absent run is
    /// byte 0; a run is byte 1, then its bytes as above.
    pub fn value(&self, caller: &Caller, ruleset: &RulesetText) -> String {
        let mut h = Sha256::new();
        h.update(DOMAIN);
        h.update(self.secret);
        prefixed(&mut h, &caller.actor);
        match &caller.run {
            None => h.update([0u8]),
            Some(run) => {
                h.update([1u8]);
                prefixed(&mut h, run);
            }
        }
        prefixed(&mut h, &ruleset.handle);
        h.update((ruleset.rows.len() as u64).to_le_bytes());
        for (id, text) in &ruleset.rows {
            prefixed(&mut h, id);
            prefixed(&mut h, text);
        }
        let sum = h.finalize();
        let mut out = String::with_capacity(crate::kungfu::VALUE_BYTES);
        out.push_str("kf-");
        for b in &sum[..4] {
            out.push(hex_digit(b >> 4));
            out.push(hex_digit(b & 0xf));
        }
        out
    }
}

fn prefixed(h: &mut Sha256, s: &str) {
    h.update((s.len() as u64).to_le_bytes());
    h.update(s.as_bytes());
}

fn hex_digit(n: u8) -> char {
    char::from(b"0123456789abcdef"[usize::from(n & 0xf)])
}

fn os_random(buf: &mut [u8]) -> io::Result<()> {
    getrandom::fill(buf).map_err(|_| io::Error::other("the OS random source failed"))
}

fn refusal() -> RdyError {
    RdyError::new(E_IO, SECRET_MESSAGE, SECRET_FIX)
}

/// Any secret failure. Its cause is dropped: an OS error could quote what it read.
struct Refused;

impl From<io::Error> for Refused {
    fn from(_: io::Error) -> Refused {
        Refused
    }
}

/// What the run directory holds at the secret's name.
enum Found {
    Secret([u8; SECRET_BYTES]),
    Missing,
    /// A private regular file shorter than a secret: another creator may still be writing it.
    Short,
}

fn project_secret(
    rdy_dir: &Path,
    random: &(dyn Fn(&mut [u8]) -> io::Result<()> + Sync),
) -> Result<[u8; SECRET_BYTES], Refused> {
    let dir = pio::open_dir(rdy_dir)?;
    let run = open_run(&dir)?;
    if let Found::Secret(s) = read_secret(&run)? {
        return Ok(s);
    }
    let mut fresh = [0u8; SECRET_BYTES];
    random(&mut fresh)?;
    let lock = open_lock(&run)?;
    lock.lock()?;
    let _held = Held(lock);
    match read_secret(&run)? {
        Found::Secret(s) => Ok(s),
        // under the lock nobody writes: a short file is damaged
        Found::Short => Err(Refused),
        Found::Missing => create(&run, &rdy_dir.join(RUN_DIR), &fresh),
    }
}

/// Opens `.rdy/run` through the project handle, making it when missing. A link or a directory
/// that is not private is refused.
fn open_run(dir: &File) -> Result<File, Refused> {
    let name = OsStr::new(RUN_DIR);
    let run = match pio::open_dir_at(dir, name) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            match pio::create_private_dir_at(dir, name) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
            pio::open_dir_at(dir, name)?
        }
        other => other?,
    };
    if !is_private(&run)? {
        return Err(Refused);
    }
    Ok(run)
}

/// Whether this account owns the open file or directory `f` and it is private.
fn is_private(f: &File) -> io::Result<bool> {
    let p = pio::privacy(f)?;
    Ok(p.mine && p.private)
}

/// Reads the secret through the run directory's handle, never through a link.
fn read_secret(run: &File) -> Result<Found, Refused> {
    let mut f = match pio::open_read_at(run, OsStr::new(SECRET_NAME)) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Found::Missing),
        Err(e) => return Err(e.into()),
    };
    if !f.metadata()?.is_file() || !is_private(&f)? {
        return Err(Refused);
    }
    if fileid::links_of(&f, Path::new(SECRET_NAME))? != 1 {
        return Err(Refused);
    }
    let mut buf = Vec::with_capacity(SECRET_BYTES + 1);
    (&mut f)
        .take(SECRET_BYTES as u64 + 1)
        .read_to_end(&mut buf)?;
    match <[u8; SECRET_BYTES]>::try_from(buf.as_slice()) {
        Ok(s) => Ok(Found::Secret(s)),
        Err(_) if buf.len() < SECRET_BYTES => Ok(Found::Short),
        Err(_) => Err(Refused),
    }
}

/// Makes the secret `fresh` under the creator's lock: create-new, write, flush the file, then
/// flush the run directory. A file that another writer made first is read, never replaced. A
/// failed write removes the new file, so a later call can make it again.
fn create(
    run: &File,
    run_path: &Path,
    fresh: &[u8; SECRET_BYTES],
) -> Result<[u8; SECRET_BYTES], Refused> {
    let name = OsStr::new(SECRET_NAME);
    let mut f = match pio::create_private_at(run, name) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            return match read_secret(run)? {
                Found::Secret(s) => Ok(s),
                _ => Err(Refused),
            };
        }
        Err(e) => return Err(e.into()),
    };
    let written = pio::make_private_file(&f)
        .and_then(|()| f.write_all(fresh))
        .and_then(|()| f.sync_all());
    if written.is_err() {
        drop(f);
        let _ = pio::remove_file_at(run, name);
        return Err(Refused);
    }
    drop(f);
    pio::sync_open_dir(run, run_path)?;
    Ok(*fresh)
}

/// Opens the creator's lock file in the private run directory, making it when absent. A link, a
/// file that is not private or a file with other links is refused.
fn open_lock(run: &File) -> Result<File, Refused> {
    let name = OsStr::new(SECRET_LOCK_NAME);
    let file = match pio::open_read_at(run, name) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::NotFound => match pio::create_private_at(run, name) {
            Ok(f) => {
                pio::make_private_file(&f)?;
                f
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => pio::open_read_at(run, name)?,
            Err(e) => return Err(e.into()),
        },
        Err(e) => return Err(e.into()),
    };
    let links = fileid::links_of(&file, Path::new(SECRET_LOCK_NAME))?;
    if !file.metadata()?.is_file() || !is_private(&file)? || links != 1 {
        return Err(Refused);
    }
    Ok(file)
}

/// A held lock file. Dropping it unlocks explicitly: the lock belongs to the open file
/// description, which a child process shares until it execs.
struct Held(File);

impl Drop for Held {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

// ---------------------------------------------------------------------------------------------
// The delivery marks of agent sessions (O4, O10)
// ---------------------------------------------------------------------------------------------

/// How long a session's marks live after the last call that used them; at this age they are
/// gone. It is the claim registry's idle time.
pub const SESSION_IDLE: Duration = Duration::from_secs(3600);
/// The most sessions (actor and run) one registry holds.
pub const MAX_SESSIONS: usize = 1024;
/// The most ruleset handles one session holds.
pub const MAX_SESSION_HANDLES: usize = 10_000;
/// The most handle entries one registry holds over every session: one project's.
pub const MAX_HANDLES: usize = 100_000;
/// The most bytes in one handle a registry keeps: the longest load id.
pub const MAX_HANDLE_BYTES: usize = 256;
/// The most harness sessions one registry pairs (D-CDC9J): one per session it can hold.
pub const MAX_PAIRINGS: usize = MAX_SESSIONS;
/// The most bytes of one harness session id.
pub const MAX_HARNESS_SESSION_BYTES: usize = 256;

/// Checks a harness session id as an agent states it (`harness_session` on `rdy_session`,
/// `rdy/harness_session` in `_meta`) or a hook sends it: not empty, no control character, at
/// most [`MAX_HARNESS_SESSION_BYTES`] bytes.
pub fn check_harness_session(id: &str) -> Result<(), RdyError> {
    if id.is_empty() {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "harness_session is empty",
            "pass the harness session id that the rules hook printed",
        ));
    }
    if id.len() > MAX_HARNESS_SESSION_BYTES {
        return Err(RdyError::new(
            E_LIMIT,
            format!("harness_session exceeds {MAX_HARNESS_SESSION_BYTES} bytes"),
            "pass the harness session id that the rules hook printed",
        ));
    }
    if id.chars().any(char::is_control) {
        return Err(RdyError::new(
            E_BAD_INPUT,
            "harness_session holds a control character",
            "pass the harness session id that the rules hook printed",
        ));
    }
    Ok(())
}

/// A monotonic clock: the registry reads the time through it, so a test can set the time.
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// A session's key: its actor and its run.
type Key = (String, Option<String>);

fn key_of(caller: &Caller) -> Key {
    (caller.actor.clone(), caller.run.clone())
}

/// What one session knows of one ruleset.
#[derive(Clone, Debug, Default)]
struct Mark {
    /// A complete delivery of the ruleset went out to the session.
    delivered: bool,
    /// The value that delivery carried.
    last: Option<String>,
    /// A `W_KUNGFU` of the ruleset went out since the last delivery or correct value.
    warned: bool,
}

struct Marks {
    touched: Instant,
    handles: BTreeMap<String, Mark>,
}

/// One harness session's pairing (D-CDC9J): the session it names, and the last claim of it.
struct Pairing {
    key: Key,
    touched: Instant,
}

#[derive(Default)]
struct Entries {
    sessions: BTreeMap<Key, Marks>,
    /// The handle entries over every session.
    handles: usize,
    /// Harness session id to the session that last claimed it.
    pairings: BTreeMap<String, Pairing>,
}

impl Entries {
    /// Drops the session `key`, with its handles.
    fn drop_session(&mut self, key: &Key) {
        if let Some(m) = self.sessions.remove(key) {
            self.handles -= m.handles.len();
        }
    }

    /// Drops the least recently touched session other than `keep`, ties by actor and run bytes.
    /// Whether one went.
    fn evict(&mut self, keep: &Key) -> bool {
        let oldest = self
            .sessions
            .iter()
            .filter(|(k, _)| *k != keep)
            .min_by(|(ka, a), (kb, b)| a.touched.cmp(&b.touched).then_with(|| ka.cmp(kb)))
            .map(|(k, _)| k.clone());
        match oldest {
            Some(k) => {
                self.drop_session(&k);
                true
            }
            None => false,
        }
    }

    /// The mark of `handle` in session `key`, made when absent, the session touched at `now`. A
    /// full registry gives way by its least recently touched other session; a session full of
    /// handles, a handle past [`MAX_HANDLE_BYTES`] or no room left makes no mark: `None`.
    fn mark(&mut self, key: &Key, handle: &str, now: Instant) -> Option<&mut Mark> {
        if handle.len() > MAX_HANDLE_BYTES {
            return None;
        }
        if !self.sessions.contains_key(key) {
            while self.sessions.len() >= MAX_SESSIONS {
                if !self.evict(key) {
                    return None;
                }
            }
            self.sessions.insert(
                key.clone(),
                Marks {
                    touched: now,
                    handles: BTreeMap::new(),
                },
            );
        }
        let held = self
            .sessions
            .get(key)
            .is_some_and(|m| m.handles.contains_key(handle));
        if !held {
            if self.sessions.get(key).map_or(0, |m| m.handles.len()) >= MAX_SESSION_HANDLES {
                return None;
            }
            while self.handles >= MAX_HANDLES {
                if !self.evict(key) {
                    return None;
                }
            }
        }
        let marks = self.sessions.get_mut(key)?;
        marks.touched = now;
        if !held {
            marks.handles.insert(handle.to_string(), Mark::default());
            self.handles += 1;
        }
        marks.handles.get_mut(handle)
    }
}

/// The delivery marks of one project's agent sessions, by actor and run (O4): which rulesets a
/// complete reply delivered, with the value it carried, and which warnings went out. It also
/// pairs harness session ids with sessions (D-CDC9J): a pairing lives while it was claimed or
/// its session used within [`SESSION_IDLE`], and at most [`MAX_PAIRINGS`] live, the least
/// recently claimed giving way. In memory only: a restart loses them. They hold no role, no view and no HTTP state, so they never take
/// the room of a functional session setting. At most [`MAX_SESSIONS`] sessions,
/// [`MAX_SESSION_HANDLES`] handles in one session and [`MAX_HANDLES`] in all; a session idle for
/// [`SESSION_IDLE`] is purged first, and under pressure the least recently touched other session
/// gives way. A mark that finds no room is skipped: no call is refused for it.
pub struct SessionRegistry {
    clock: Clock,
    entries: Mutex<Entries>,
}

impl fmt::Debug for SessionRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SessionRegistry { .. }")
    }
}

impl Default for SessionRegistry {
    fn default() -> SessionRegistry {
        SessionRegistry::with_clock(Arc::new(Instant::now))
    }
}

impl SessionRegistry {
    pub fn new() -> SessionRegistry {
        SessionRegistry::default()
    }

    /// A registry that reads the time from `clock`.
    pub fn with_clock(clock: Clock) -> SessionRegistry {
        SessionRegistry {
            clock,
            entries: Mutex::new(Entries::default()),
        }
    }

    /// The entries with every idle session purged, and the time now.
    fn live(&self) -> (MutexGuard<'_, Entries>, Instant) {
        let now = (self.clock)();
        let mut e = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let idle: Vec<Key> = e
            .sessions
            .iter()
            .filter(|(_, m)| now.saturating_duration_since(m.touched) >= SESSION_IDLE)
            .map(|(k, _)| k.clone())
            .collect();
        for k in idle {
            e.drop_session(&k);
        }
        let Entries {
            sessions, pairings, ..
        } = &mut *e;
        pairings.retain(|_, p| {
            now.saturating_duration_since(p.touched) < SESSION_IDLE || sessions.contains_key(&p.key)
        });
        (e, now)
    }

    /// Pairs the harness session `id` with `caller` (D-CDC9J "Pairing"): a later claim of the
    /// same id moves the pairing. An id that [`check_harness_session`] refuses pairs nothing; a
    /// full registry gives way by its least recently claimed other pairing.
    pub fn pair(&self, id: &str, caller: &Caller) {
        if check_harness_session(id).is_err() {
            return;
        }
        let (mut e, now) = self.live();
        if !e.pairings.contains_key(id) {
            while e.pairings.len() >= MAX_PAIRINGS {
                let oldest = e
                    .pairings
                    .iter()
                    .min_by(|(ia, a), (ib, b)| a.touched.cmp(&b.touched).then_with(|| ia.cmp(ib)))
                    .map(|(i, _)| i.clone());
                match oldest {
                    Some(i) => {
                        e.pairings.remove(&i);
                    }
                    None => break,
                }
            }
        }
        e.pairings.insert(
            id.to_string(),
            Pairing {
                key: key_of(caller),
                touched: now,
            },
        );
    }

    /// The caller the harness session `id` is paired with, while the pairing lives. It touches
    /// nothing.
    pub fn paired(&self, id: &str) -> Option<Caller> {
        let (e, _) = self.live();
        e.pairings.get(id).map(|p| Caller {
            actor: p.key.0.clone(),
            run: p.key.1.clone(),
        })
    }

    /// Retires the kungfu values of the session paired with the harness session `id` (D-CDC9J
    /// "Compaction (stage 2)", D-FPHWP): its delivered and warned marks go, so its next
    /// `rdy_instructions` delivers in full and a warning is due again. The pairing stays. An
    /// unknown id does nothing. Whether a paired session was found.
    pub fn retire(&self, id: &str) -> bool {
        let (mut e, now) = self.live();
        let Some(p) = e.pairings.get_mut(id) else {
            return false;
        };
        p.touched = now;
        let key = p.key.clone();
        e.drop_session(&key);
        true
    }

    /// The mark of `handle` for `caller`, if any, with the session touched.
    fn read<T>(&self, caller: &Caller, handle: &str, f: impl FnOnce(&Mark) -> T) -> Option<T> {
        let (mut e, now) = self.live();
        let m = e.sessions.get_mut(&key_of(caller))?;
        m.touched = now;
        m.handles.get(handle).map(f)
    }

    /// Records that a complete reply delivered `handle` to `caller` with `value`: the ruleset is
    /// held, `value` is its last value, and its warning rearms.
    pub fn mark_delivered(&self, caller: &Caller, handle: &str, value: &str) {
        let (mut e, now) = self.live();
        if let Some(m) = e.mark(&key_of(caller), handle, now) {
            m.delivered = true;
            m.last = Some(value.to_string());
            m.warned = false;
        }
    }

    /// Whether a complete reply delivered `handle` to `caller` while its marks live.
    pub fn was_held(&self, caller: &Caller, handle: &str) -> bool {
        self.read(caller, handle, |m| m.delivered).unwrap_or(false)
    }

    /// The value the last complete delivery of `handle` to `caller` carried.
    pub fn last_value(&self, caller: &Caller, handle: &str) -> Option<String> {
        self.read(caller, handle, |m| m.last.clone()).flatten()
    }

    /// Whether `value` is the last delivered value of a live mark for `caller` whose handle is
    /// absent from `delivered`.
    pub fn holds_value(&self, caller: &Caller, value: &str, delivered: &BTreeSet<&str>) -> bool {
        let (mut e, now) = self.live();
        let Some(m) = e.sessions.get_mut(&key_of(caller)) else {
            return false;
        };
        m.touched = now;
        m.handles.iter().any(|(h, mark)| {
            !delivered.contains(h.as_str()) && mark.delivered && mark.last.as_deref() == Some(value)
        })
    }

    /// Marks `handle`'s warning as sent for `caller`: true only for the first warning since the
    /// last delivery or correct value. With no room for the mark the warning goes out again: a
    /// later reply may repeat it, and no call is refused.
    pub fn mark_warned(&self, caller: &Caller, handle: &str) -> bool {
        let (mut e, now) = self.live();
        match e.mark(&key_of(caller), handle, now) {
            Some(m) => !std::mem::replace(&mut m.warned, true),
            None => true,
        }
    }

    /// Whether `handle`'s warning for `caller` is due: none went out since the last delivery or
    /// correct value. It makes no mark.
    pub fn warning_due(&self, caller: &Caller, handle: &str) -> bool {
        self.read(caller, handle, |m| !m.warned).unwrap_or(true)
    }

    /// Rearms `handle`'s warning for `caller`: a correct value came. It makes no mark.
    pub fn clear_warned(&self, caller: &Caller, handle: &str) {
        let (mut e, now) = self.live();
        if let Some(m) = e.sessions.get_mut(&key_of(caller)) {
            m.touched = now;
            if let Some(mark) = m.handles.get_mut(handle) {
                mark.warned = false;
            }
        }
    }

    /// The live sessions.
    pub fn sessions(&self) -> usize {
        self.live().0.sessions.len()
    }

    /// The live handle entries over every session.
    pub fn handles(&self) -> usize {
        self.live().0.handles
    }
}

/// The source text of each built-in ruleset, made once per process: what a value of a built-in
/// ruleset binds.
pub fn builtin_text(name: &str) -> Option<&'static RulesetText> {
    static TEXTS: OnceLock<Vec<RulesetText>> = OnceLock::new();
    TEXTS
        .get_or_init(|| {
            embedded_guide::RULESETS
                .iter()
                .filter_map(|s| RulesetText::builtin(s.name))
                .collect()
        })
        .iter()
        .find(|t| t.handle.strip_prefix("rdy:") == Some(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(actor: &str, run: &str) -> Caller {
        Caller {
            actor: actor.into(),
            run: Some(run.into()),
        }
    }

    #[test]
    fn r6411_holds_value_reads_only_this_caller() {
        let reg = SessionRegistry::new();
        let me = who("agent:a", "r1");
        let other = who("agent:a", "r2");
        reg.mark_delivered(&me, "rdy:write", "kf-aaaaaaaa");
        reg.mark_delivered(&me, "rdy:write", "kf-bbbbbbbb");
        reg.mark_delivered(&other, "rdy:write", "kf-cccccccc");
        let none = BTreeSet::new();
        assert!(reg.holds_value(&me, "kf-bbbbbbbb", &none));
        // another run's value, an older value and an unknown value
        assert!(!reg.holds_value(&me, "kf-cccccccc", &none));
        assert!(!reg.holds_value(&me, "kf-aaaaaaaa", &none));
        assert!(!reg.holds_value(&me, "kf-dddddddd", &none));
        // a caller with no session holds nothing
        assert!(!reg.holds_value(&who("agent:z", "r9"), "kf-bbbbbbbb", &none));
        // a handle in `delivered` is not searched
        let skip: BTreeSet<&str> = ["rdy:write"].into();
        assert!(!reg.holds_value(&me, "kf-bbbbbbbb", &skip));
    }
}
