//! The hub's pull cursor, kept by the client (D-5Y276 (b), D-FAPGJ, rdyhub-design D-F1GAV).
//!
//! The known pull form's reply carries `cursor`: core's pull cursor of the hub's snapshot, as
//! base64url with no padding. A pull whose canon batch was taken, and whose every later step
//! (replay, held state, every requested view) succeeded, keeps that cursor for its remote in a
//! private file, `.rdy/run/hub-cursor/<remote>.json`, replaced whole. The next canon pull sends
//! it, unchanged, on each known page and get of its canon history; the hub may then select less,
//! never a narrower answer.
//!
//! The file is a cache outside the store, bound to the remote's URL and the hub repo's id:
//! absent, unreadable, of another URL or repo, or holding a cursor that is not a wire cursor, it
//! gives no cursor and the pull walks in full. The cursor is opaque here: only its syntax and
//! size are checked, never core's fields inside it.

use crate::hub_config::is_remote_name;
use crate::rfc3339_now;
use rdy_model::RepoId;
use rdy_store::{fsutil, pio};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

/// The most characters of a wire cursor (D-F1GAV): 1 KiB of base64url text.
pub const MAX_CURSOR_CHARS: usize = 1024;
/// The cursor records' directory, under a project's `.rdy`.
const CURSOR_DIR: [&str; 2] = ["run", "hub-cursor"];
/// The most bytes of a cursor record that is read: the cursor, the remote's URL and the hub
/// repo's id. A record past it is no record.
const MAX_RECORD_BYTES: u64 = 16 * 1024;
const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// Whether `s` is a wire cursor: 1 to [`MAX_CURSOR_CHARS`] characters of base64url with no
/// padding, of a length that some bytes encode to.
pub fn wire_cursor_ok(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_CURSOR_CHARS
        && s.len() % 4 != 1
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// `bytes` as base64url with no padding: a source's cursor as the wire carries it (93 bytes are
/// 124 characters).
pub fn encode_cursor(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            out.push(char::from(ALPHABET[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// The bytes of the wire cursor `s`; None when `s` is not one ([`wire_cursor_ok`]). For a
/// source, which reads its own cursor; the client never reads inside one.
pub fn decode_cursor(s: &str) -> Option<Vec<u8>> {
    if !wire_cursor_ok(s) {
        return None;
    }
    let value = |c: u8| ALPHABET.iter().position(|a| *a == c).map(|p| p as u32);
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.as_bytes().chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= value(*c)? << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        out.extend_from_slice(&bytes[1..chunk.len()]);
    }
    Some(out)
}

/// A cursor record's file.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorFile {
    /// The remote's URL at the pull.
    url: String,
    /// The hub repo's id.
    repo: String,
    /// The wire cursor, as the reply gave it.
    cursor: String,
    at: String,
}

/// The record of remote `remote` under `rdy_dir`; None for a name that is not a remote name,
/// which could name another path.
pub fn cursor_path(rdy_dir: &Path, remote: &str) -> Option<PathBuf> {
    is_remote_name(remote).then(|| {
        rdy_dir
            .join(CURSOR_DIR[0])
            .join(CURSOR_DIR[1])
            .join(format!("{remote}.json"))
    })
}

/// Keeps `cursor` as the cursor of remote `remote` at `url`, hub repo `repo`, in a private file
/// under the project's `rdy_dir`, replaced whole. A cursor that is not a wire cursor is refused.
/// Nothing is written into the store.
pub fn record(
    rdy_dir: &Path,
    remote: &str,
    url: &str,
    repo: RepoId,
    cursor: &str,
) -> io::Result<()> {
    let invalid = |what| io::Error::new(io::ErrorKind::InvalidInput, what);
    let Some(path) = cursor_path(rdy_dir, remote) else {
        return Err(invalid("not a remote name"));
    };
    if !wire_cursor_ok(cursor) {
        return Err(invalid("not a wire cursor"));
    }
    let mut dir = rdy_dir.to_path_buf();
    for name in CURSOR_DIR {
        dir.push(name);
        match pio::create_private_dir(&dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
    }
    let file = CursorFile {
        url: url.to_string(),
        repo: repo.to_string(),
        cursor: cursor.to_string(),
        at: rfc3339_now(),
    };
    let bytes = serde_json::to_vec(&file)?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(invalid("the record is too large"));
    }
    fsutil::write_private_durable(&path, &bytes)
}

/// The cursor kept for remote `remote` at `url`, hub repo `repo`, under `rdy_dir`; None when the
/// record is absent, unreadable, past its bound, of another URL or repo, or holds no wire
/// cursor.
pub fn read(rdy_dir: &Path, remote: &str, url: &str, repo: RepoId) -> Option<String> {
    let path = cursor_path(rdy_dir, remote)?;
    let file = pio::open_no_follow(OpenOptions::new().read(true), &path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return None;
    }
    let file: CursorFile = serde_json::from_slice(&bytes).ok()?;
    if file.url != url || file.repo.parse::<RepoId>().ok()? != repo {
        return None;
    }
    wire_cursor_ok(&file.cursor).then_some(file.cursor)
}

/// Removes the cursor kept for remote `remote` under `rdy_dir`: the next pull walks in full.
/// An absent record is no error.
pub fn clear(rdy_dir: &Path, remote: &str) -> io::Result<()> {
    let Some(path) = cursor_path(rdy_dir, remote) else {
        return Ok(());
    };
    match std::fs::remove_file(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        r => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn r6805_cursor_text_round_trips_and_bounds() {
        for len in 0..=96usize {
            let bytes: Vec<u8> = (0..len).map(|i| (i * 37 + 11) as u8).collect();
            let s = encode_cursor(&bytes);
            assert_eq!(s.len(), (len * 4).div_ceil(3), "{len}");
            if len > 0 {
                assert_eq!(decode_cursor(&s), Some(bytes), "{len}");
            }
        }
        assert_eq!(encode_cursor(&[0u8; 93]).len(), 124);
        assert_eq!(encode_cursor(&[0xfb, 0xff]), "-_8");
        for bad in ["", "a", "AAA=", "AA==", "AA+A", "AA/A", "AA A", "AAAAA"] {
            assert!(!wire_cursor_ok(bad), "{bad:?}");
            assert_eq!(decode_cursor(bad), None, "{bad:?}");
        }
        assert!(wire_cursor_ok(&"A".repeat(MAX_CURSOR_CHARS)));
        assert!(!wire_cursor_ok(&"A".repeat(MAX_CURSOR_CHARS + 1)));
    }
}
