//! ok14: the Release 1 contract inventory (D-TXFHR: the contract surfaces; D-E30RA: Release 1
//! ships after M3a; D-XTWM9; D-69AY3). One machine-readable fixture holds thirteen rows, one for
//! each surface the decision lists. The released baseline, `fixtures/contracts/release-1.json`,
//! is frozen at the Release 1 tag; the current fixture, `fixtures/contracts/rdy-0750-v1.json`,
//! is that baseline with the additions since, and every live comparison and capture uses it. Every row is generated from the code that owns the surface (its registry, parser, schema
//! or an existing fixture), and the tests compare the live generation with the fixture. The members
//! that [`DESCRIPTIVE`] lists are the exception: they describe a layout or a rule in words for the
//! reader, are typed here, and cannot fail on their own; the digests, sizes and probes of their
//! rows are what pin those surfaces. A public contract change after Release 1 must update a versioned fixture and satisfy
//! the upgrade or deprecation rule of D-TXFHR; this file is the baseline of the release candidate.
//!
//! - The `cli` row has two members. `cli.tree` is the real clap command tree: the test-only module
//!   `contract` in rdy-cli walks it and compares it (`ok14_cli_contract_from_clap_is_complete`).
//!   `cli.runtime` is what the release binary does: exit values and JSON field sets, generated
//!   here by running it.
//! - Objects have sorted keys. Where the declared order is the contract (an encoding, a header, a
//!   command's arguments) the value is an array in that order. A set-valued array is sorted.
//! - Absolute temporary paths, random ports and elapsed times are replaced by `<path>`, `<port>`
//!   and `<elapsed>`. No producer commit is in the output.
//! - A listed surface with no source fails the capture; a row cannot be marked covered without an
//!   assertion in its generator.
//!
//! To write a candidate baseline, run the test with `RDY_CONTRACT_CAPTURE=1`: it replaces every
//! row but `cli.tree` (rdy-cli writes that member the same way) and then compares as usual.
use rdy_engine::RdyError;
use rdy_engine::instructions::{Caller, Contribution, LoadRequest, PersonHost, deliver_valued};
use rdy_engine::instructions_config::{PersonPath, PersonSource};
use rdy_engine::tensions::{Involved, SideRef, tension_id, tension_label, tension_vkey};
use rdy_engine::{Scope, config_levels};
use rdy_model::semantic::{PairItem, pair_key};
use rdy_model::{
    ActorRun, Answer, AnswerAct, Assurance, BlockId, Hash, Provenance, RepoId, ReviewSubject, Role,
    Verdict,
    signature::{StatementKind, StatementSource, statement},
};
use rdy_qa::fixtures::{output_within, project};
use rdy_qa::instructions::unvalued;
use rdy_qa::skip::{self, Why};
use rdy_schema::{PackSet, TensionKind, TensionSeverity};
use rdy_store::format::{
    FeatureClass, MANIFEST_VERSION, MAX_FEATURES, MAX_MANIFEST_BYTES, REF_STORE_FEATURES,
    REF_UPGRADE, REGISTERED_FEATURES, baseline_features, registered_features, required_features,
};
use rdy_store::{codec, dump, kinds, sync_stream};
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The thirteen rows of the inventory, sorted: the surfaces of D-TXFHR. The tests pin this list.
const ROWS: [&str; 13] = [
    "cli",
    "config",
    "derived_identities",
    "dump_load",
    "errors_warnings",
    "markdown_exports",
    "mcp",
    "schema_packs",
    "signatures",
    "site_urls",
    "store",
    "sync",
    "working_copy",
];

/// The row members typed by hand: words that describe a surface for the reader. Each is pinned
/// by another member of its row (a fixture digest, a size, a probe), never by itself.
const DESCRIPTIVE: [&str; 12] = [
    "cli.runtime.exit_values",
    "derived_identities.domains",
    "site_urls.block_route",
    "store.encoding_versions.frame_header_bytes",
    "store.feature_rules",
    "store.manifest.name_grammar",
    "store.manifest.required_rdy_grammar",
    "sync.header_fields",
    "sync.logical_keys",
    "sync.order",
    "sync.prerequisite_order",
    "sync.trailer_fields",
];

/// The grammar of the inventory file itself.
const INVENTORY_VERSION: u64 = 1;

fn qa_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn workspace_root() -> PathBuf {
    qa_root()
        .join("../..")
        .canonicalize()
        .expect("the workspace root exists")
}

/// The current contract fixture: the earlier fixtures (`release-1.json`, `repo-links-v1.json`,
/// `mcp-http-v1.json`, `m4a-v1.json`, `m4bc-v1.json`, `readme-from-rdy-v1.json`,
/// `disclosure-review-v1.json`, `sd1-v1.json`, `sync-client-v1.json`, `sync-client-b-v1.json`,
/// `m5b-v1.json`, `hub-forks-v1.json`, `hub-ports-v1.json` and `m5a-v1.json`, all frozen) with
/// the additions since. A capture writes this file, never a baseline. It starts as a byte copy of its
/// predecessor `hub-ports-v1.json`, whose bytes `release_hub_ports_contract.rs` and
/// `release_0590_contract.rs`, `release_0610_contract.rs` and `release_0630_contract.rs` pin; `release_0640_contract.rs` pins `rdy-0640-v1.json`, `release_0650_contract.rs` pins `rdy-0650-v1.json`, `release_0660_contract.rs` pins `rdy-0660-v1.json`, `release_0670_contract.rs` pins `rdy-0670-v1.json` and `release_0680_contract.rs` pins `rdy-0680-v1.json`; `m5a-v1.json`, frozen beside it, is pinned by
/// `release_m5a_contract.rs`. A later contract change is a successor fixture.
///
/// `ae3-v1.json` is the successor of the frozen `m5c-v1.json`: the MCP cost cut's additions and
/// no other change (`release_ae3_contract.rs`). `rdy-0720-v1.json` is the successor of the frozen
/// `ae3-v1.json`: the `markdown` op and the write reply's `markdown` field
/// (`release_0720_contract.rs`). `rdy-0740-v1.json` is the successor of the frozen
/// `rdy-0720-v1.json`: the words of the `E_UPSTREAM_REFUSED` row, agent profiles, the reply field
/// `ruleset_required` and `kungfu` in the tool schemas (`release_0740_contract.rs`).
/// `rdy-0750-v1.json` is the successor of the frozen `rdy-0740-v1.json`: the digest of sync wire
/// fixture v2 (`release_0750_contract.rs`).
fn fixture_path() -> PathBuf {
    qa_root().join("fixtures/contracts/rdy-0750-v1.json")
}

fn capture_mode() -> bool {
    std::env::var_os("RDY_CONTRACT_CAPTURE").is_some()
}

fn blake3_of(bytes: &[u8]) -> String {
    Hash::of(bytes).to_string()
}

/// The length and blake3 of each file under `dir` (sub-directories walked), by relative path.
fn digests(dir: &Path, keep: impl Fn(&str) -> bool) -> Value {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).expect("read the fixture directory") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                walk(&p, base, out);
            } else {
                out.push(
                    p.strip_prefix(base)
                        .expect("under the base")
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    let mut names = vec![];
    walk(dir, dir, &mut names);
    names.sort();
    let mut m = Map::new();
    for n in names.into_iter().filter(|n| keep(n)) {
        let bytes = std::fs::read(dir.join(&n)).expect("read a fixture file");
        m.insert(n, json!(format!("{} {}", bytes.len(), blake3_of(&bytes))));
    }
    assert!(!m.is_empty(), "no fixture file under {}", dir.display());
    Value::Object(m)
}

/// The first byte of the postcard encoding of `v`: its variant index for an enum.
fn ordinal<T: Serialize>(v: &T) -> u64 {
    u64::from(postcard::to_allocvec(v).expect("postcard encodes")[0])
}

/// The shape of a JSON value: objects as their sorted members, an array as the merge of the
/// shapes of all its elements (a member that only some elements hold ends in `?`), scalars as
/// their type. No id, time or text of the run is in it.
pub(super) fn shape(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            // a member named by an id or a hash is one entry, whatever its id
            let id = Regex::new(r"^([A-Za-z]{1,3}-[0-9A-Za-z]{5,16}|[0-9a-f]{64})$").unwrap();
            let mut out = Map::new();
            for (k, v) in m {
                let key = if id.is_match(k) {
                    "<id>".to_string()
                } else {
                    k.clone()
                };
                let one = shape(v);
                let merged = match out.get(&key) {
                    Some(old) => merge_shape(old, &one),
                    None => one,
                };
                out.insert(key, merged);
            }
            Value::Object(out)
        }
        Value::Array(a) => match a.iter().map(shape).reduce(|x, y| merge_shape(&x, &y)) {
            Some(all) => json!([all]),
            None => json!([]),
        },
        Value::String(_) => json!("string"),
        Value::Number(_) => json!("number"),
        Value::Bool(_) => json!("bool"),
        Value::Null => json!("null"),
    }
}

/// The union of two shapes. An empty array adds nothing. An object member that one side lacks,
/// or marks with `?`, ends in `?`. Two scalar types join with `|` in sorted order. A null with a
/// value becomes `{"|null": value}` and two kinds that differ become `{"|any": [..]}`.
fn merge_shape(a: &Value, b: &Value) -> Value {
    if a == b {
        return a.clone();
    }
    match (a, b) {
        (Value::Array(x), Value::Array(y)) => match (x.first(), y.first()) {
            (Some(x), Some(y)) => json!([merge_shape(x, y)]),
            (Some(x), None) => json!([x]),
            (None, Some(y)) => json!([y]),
            (None, None) => json!([]),
        },
        (Value::Object(x), Value::Object(y))
            if !x.contains_key("|null")
                && !y.contains_key("|null")
                && !x.contains_key("|any")
                && !y.contains_key("|any") =>
        {
            let key = |k: &str| k.trim_end_matches('?').to_string();
            let mut names: Vec<String> = x.keys().chain(y.keys()).map(|k| key(k)).collect();
            names.sort();
            names.dedup();
            let find = |m: &Map<String, Value>, name: &str| {
                m.iter()
                    .find(|(k, _)| key(k) == name)
                    .map(|(k, v)| (k.ends_with('?'), v.clone()))
            };
            let mut out = Map::new();
            for name in names {
                let (fx, fy) = (find(x, &name), find(y, &name));
                let optional = fx.as_ref().is_none_or(|f| f.0) || fy.as_ref().is_none_or(|f| f.0);
                let value = match (fx, fy) {
                    (Some((_, a)), Some((_, b))) => merge_shape(&a, &b),
                    (Some((_, a)), None) => a,
                    (None, Some((_, b))) => b,
                    (None, None) => unreachable!("the name comes from one of the objects"),
                };
                out.insert(if optional { format!("{name}?") } else { name }, value);
            }
            Value::Object(out)
        }
        (Value::String(x), Value::String(y)) => {
            let mut kinds: Vec<&str> = x.split('|').chain(y.split('|')).collect();
            kinds.sort();
            kinds.dedup();
            json!(kinds.join("|"))
        }
        (Value::Object(x), other) | (other, Value::Object(x)) if x.contains_key("|null") => {
            let inner = &x["|null"];
            if other == &json!("null") {
                Value::Object(x.clone())
            } else {
                json!({"|null": merge_shape(inner, other)})
            }
        }
        (Value::String(s), other) | (other, Value::String(s)) if s == "null" => {
            json!({"|null": other})
        }
        (x, y) => {
            let mut both = vec![x.clone(), y.clone()];
            both.sort_by_key(Value::to_string);
            json!({"|any": both})
        }
    }
}

/// Replaces what varies between runs: absolute temporary paths and random ports. Ids, hashes
/// and dates are fixed by the seed helpers, so they stay in the text and are pinned with it.
pub(super) fn normalize(text: &str, paths: &[&Path]) -> String {
    let mut out = text.to_string();
    // a path as it stands in JSON text too: on Windows its backslashes are doubled there
    let mut replace = |s: &str| {
        out = out.replace(s, "<path>");
        out = out.replace(&s.replace('\\', "\\\\"), "<path>");
    };
    for p in paths {
        // the canonical form first: on Windows it holds the plain one (`\\?\C:\...`)
        if let Ok(c) = p.canonicalize() {
            replace(c.to_string_lossy().as_ref());
        }
        replace(p.to_string_lossy().as_ref());
    }
    // a file below the path keeps one separator, as the fixture has it
    out = out
        .replace("<path>\\\\", "<path>/")
        .replace("<path>\\", "<path>/");
    let out = slash_tails(&out);
    let port = Regex::new(r"127\.0\.0\.1:[0-9]+").unwrap();
    port.replace_all(&out, "127.0.0.1:<port>").into_owned()
}

/// A file deeper below a normalized path keeps its native separators on Windows
/// (`<path>/rdy\config.yaml`, or `<path>/rdy\\config.yaml` in JSON text). The fixture spells
/// every separator `/`, as on Unix. In JSON text only a doubled backslash is a separator, so a
/// string escape such as `\n` after a path stays as it is.
fn slash_tails(text: &str) -> String {
    let (re, sep) = if serde_json::from_str::<Value>(text).is_ok() {
        (r"<path>/[A-Za-z0-9._-]+(?:\\\\[A-Za-z0-9._-]+)+", "\\\\")
    } else {
        (r"<path>/[A-Za-z0-9._-]+(?:\\[A-Za-z0-9._-]+)+", "\\")
    };
    Regex::new(re)
        .unwrap()
        .replace_all(text, |c: &regex::Captures| c[0].replace(sep, "/"))
        .into_owned()
}

#[test]
fn ok14_normalize_spells_windows_file_tails_with_slashes() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = dir.path().to_string_lossy().to_string();
    // plain text, as `rdy config --show-origin` prints it on Windows
    let text = format!("actor = human:qa  # {root}\\rdy\\config.yaml  # set at: local, user\n");
    assert_eq!(
        normalize(&text, &[dir.path()]),
        "actor = human:qa  # <path>/rdy/config.yaml  # set at: local, user\n"
    );
    // JSON text: the separators are doubled, and an escape after the path is kept
    let json_root = root.replace('\\', "\\\\");
    let text = format!(
        "{{\"file\": \"{json_root}\\\\.rdy\\\\local.yaml\", \"m\": \"in {json_root}\\\\a.yaml\\nnext\"}}"
    );
    assert_eq!(
        normalize(&text, &[dir.path()]),
        "{\"file\": \"<path>/.rdy/local.yaml\", \"m\": \"in <path>/a.yaml\\nnext\"}"
    );
    // a Unix tail is unchanged
    let text = format!("# {root}/.rdy/local.yaml\n");
    assert_eq!(
        normalize(&text, &[dir.path()]),
        "# <path>/.rdy/local.yaml\n"
    );
}

// ---- source scanning ----

/// The end of a comment, string or character literal that starts at `i`, or `None` when `i` is
/// code. Raw strings, byte strings and lifetimes are told apart from character literals.
fn skip_literal(b: &[u8], i: usize) -> Option<usize> {
    let ident = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let prev = |k: usize| if i >= k { Some(b[i - k]) } else { None };
    if b[i..].starts_with(b"//") {
        return Some(
            b[i..]
                .iter()
                .position(|c| *c == b'\n')
                .map_or(b.len(), |p| i + p),
        );
    }
    if b[i..].starts_with(b"/*") {
        let (mut depth, mut k) = (0usize, i);
        while k < b.len() {
            if b[k..].starts_with(b"/*") {
                depth += 1;
                k += 2;
            } else if b[k..].starts_with(b"*/") {
                depth -= 1;
                k += 2;
                if depth == 0 {
                    return Some(k);
                }
            } else {
                k += 1;
            }
        }
        return Some(b.len());
    }
    let raw_start = b[i] == b'r'
        && match prev(1) {
            None => true,
            Some(c) if !ident(c) => true,
            Some(b'b') => !prev(2).is_some_and(ident),
            Some(_) => false,
        };
    if raw_start {
        let mut k = i + 1;
        while k < b.len() && b[k] == b'#' {
            k += 1;
        }
        if k < b.len() && b[k] == b'"' {
            let hashes = k - i - 1;
            let mut close = vec![b'"'];
            close.extend(std::iter::repeat_n(b'#', hashes));
            let from = k + 1;
            let end = b[from..]
                .windows(close.len())
                .position(|w| w == close.as_slice())
                .map_or(b.len(), |p| from + p + close.len());
            return Some(end);
        }
        return None;
    }
    if b[i] == b'"' {
        let mut k = i + 1;
        while k < b.len() {
            match b[k] {
                b'\\' => k += 2,
                b'"' => return Some(k + 1),
                _ => k += 1,
            }
        }
        return Some(b.len());
    }
    if b[i] == b'\'' {
        if i + 1 < b.len() && b[i + 1] == b'\\' {
            // an escape: the closing quote is the first one after the escaped character
            let end = b[(i + 3).min(b.len())..]
                .iter()
                .position(|c| *c == b'\'')
                .map_or(b.len(), |p| i + 3 + p + 1);
            return Some(end);
        }
        // one character, then the closing quote; anything else is a lifetime
        let width = match b.get(i + 1) {
            Some(c) if *c >= 0xF0 => 4,
            Some(c) if *c >= 0xE0 => 3,
            Some(c) if *c >= 0xC0 => 2,
            _ => 1,
        };
        if b.get(i + 1 + width) == Some(&b'\'') {
            return Some(i + 2 + width);
        }
        return Some(i + 1);
    }
    None
}

/// The first byte after the whitespace, comments and attributes that start at `i`.
fn skip_trivia_and_attrs(b: &[u8], mut i: usize) -> usize {
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= b.len() {
            return i;
        }
        if b[i..].starts_with(b"//") || b[i..].starts_with(b"/*") {
            i = skip_literal(b, i).unwrap_or(i + 1);
        } else if b[i..].starts_with(b"#[") || b[i..].starts_with(b"#![") {
            let (mut depth, mut k) = (0usize, i);
            while k < b.len() {
                if let Some(n) = skip_literal(b, k) {
                    k = n;
                    continue;
                }
                match b[k] {
                    b'[' => depth += 1,
                    b']' => {
                        depth -= 1;
                        if depth == 0 {
                            k += 1;
                            break;
                        }
                    }
                    _ => {}
                }
                k += 1;
            }
            i = k;
        } else {
            return i;
        }
    }
}

/// The end of the item (or field, or statement, or match arm) that starts at `i`: just past its
/// closing `;`, `,` or `}`, or at the closer of the enclosing block when the item ends without one.
fn item_end(b: &[u8], i: usize) -> usize {
    #[derive(PartialEq)]
    enum Mode {
        Item,
        Let,
        /// `if`, `match`, `while`, `for`, `loop`: ends at its closing brace, past any `else` chain.
        Control,
        Other,
    }
    let start = skip_trivia_and_attrs(b, i);
    // the first words decide how the item ends
    let words: Vec<String> = {
        let mut ws = vec![];
        let mut k = start;
        while ws.len() < 4 && k < b.len() {
            while k < b.len() && !(b[k].is_ascii_alphanumeric() || b[k] == b'_') {
                if matches!(b[k], b'{' | b'}' | b';' | b',' | b':' | b'=') {
                    k = b.len();
                    break;
                }
                k += 1;
            }
            let from = k;
            while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_') {
                k += 1;
            }
            if from < k {
                ws.push(String::from_utf8_lossy(&b[from..k]).into_owned());
            }
        }
        ws
    };
    let item_words = [
        "fn",
        "struct",
        "enum",
        "impl",
        "mod",
        "trait",
        "use",
        "static",
        "const",
        "type",
        "extern",
        "unsafe",
        "async",
        "macro_rules",
        "union",
    ];
    let first = words
        .iter()
        .find(|w| {
            w.as_str() != "pub"
                && w.as_str() != "crate"
                && w.as_str() != "super"
                && w.as_str() != "in"
        })
        .map(String::as_str)
        .unwrap_or("");
    // `name! { .. }`: a macro invoked with braces ends at its closing brace, like an item
    let braced_macro = {
        let mut k = start;
        while k < b.len() && (b[k].is_ascii_alphanumeric() || b[k] == b'_' || b[k] == b':') {
            k += 1;
        }
        let bang = k > start && b.get(k) == Some(&b'!');
        let mut m = k + 1;
        while bang && m < b.len() && b[m].is_ascii_whitespace() {
            m += 1;
        }
        bang && b.get(m) == Some(&b'{')
    };
    let mode = if first == "let" {
        Mode::Let
    } else if item_words.contains(&first) || braced_macro {
        Mode::Item
    } else if ["if", "match", "while", "for", "loop"].contains(&first) {
        Mode::Control
    } else {
        Mode::Other
    };
    let starts_with_block = b.get(start) == Some(&b'{');
    let (mut paren, mut brace, mut angle) = (0i64, 0i64, 0i64);
    let (mut opened, mut arrow) = (false, false);
    let mut k = start;
    while k < b.len() {
        if let Some(n) = skip_literal(b, k) {
            k = n;
            continue;
        }
        let c = b[k];
        match c {
            b'(' | b'[' => paren += 1,
            b')' | b']' => {
                paren -= 1;
                if paren < 0 {
                    return k;
                }
            }
            b'{' => {
                brace += 1;
                if brace == 1 && paren == 0 {
                    opened = true;
                }
            }
            b'}' => {
                brace -= 1;
                if brace < 0 {
                    return k;
                }
                if brace == 0 && paren == 0 && opened {
                    let block_ends = match mode {
                        Mode::Item => true,
                        Mode::Let => false,
                        Mode::Other => starts_with_block || arrow,
                        Mode::Control => {
                            // the statement goes on after `else` and in a method call or `?`
                            let mut m = k + 1;
                            while m < b.len() && b[m].is_ascii_whitespace() {
                                m += 1;
                            }
                            let else_follows = b[m..].starts_with(b"else")
                                && !b
                                    .get(m + 4)
                                    .is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_');
                            !(else_follows || matches!(b.get(m), Some(b'.') | Some(b'?')))
                        }
                    };
                    if block_ends {
                        return k + 1;
                    }
                }
            }
            b'=' if b.get(k + 1) == Some(&b'>') => {
                arrow = true;
                k += 1;
            }
            b'-' if b.get(k + 1) == Some(&b'>') => k += 1,
            b'<' if paren == 0 && brace == 0 => angle += 1,
            b'>' if paren == 0 && brace == 0 => angle -= 1,
            b';' if paren == 0 && brace == 0 => return k + 1,
            b',' if paren == 0 && brace == 0 && angle <= 0 && mode == Mode::Other => return k + 1,
            _ => {}
        }
        k += 1;
    }
    b.len()
}

/// The source text without its test-only items: each `#[cfg(test)]` and the one item it marks
/// (a module to its closing brace, a function, field, `use` or statement to its end) are blanked,
/// newlines kept so a line number still points into the original. Everything else stays, and the
/// scan never stops at the first attribute.
fn product_text(src: &str) -> String {
    let mut out = src.as_bytes().to_vec();
    for (from, to) in test_regions(src) {
        for byte in &mut out[from..to] {
            if *byte != b'\n' {
                *byte = b' ';
            }
        }
    }
    String::from_utf8(out).expect("blanking keeps the text valid")
}

/// The byte ranges `product_text` blanks: each `#[cfg(test)]` with the one item it marks (a
/// whole file for `#![cfg(test)]`).
fn test_regions(src: &str) -> Vec<(usize, usize)> {
    let b = src.as_bytes();
    if b.starts_with(b"#![cfg(test)]") {
        return vec![(0, b.len())];
    }
    let mut regions = vec![];
    let mut i = 0;
    while i < b.len() {
        if let Some(n) = skip_literal(b, i) {
            i = n;
            continue;
        }
        if b[i..].starts_with(b"#[cfg(test)]") {
            let end = item_end(b, i + "#[cfg(test)]".len()).max(i + "#[cfg(test)]".len());
            regions.push((i, end));
            i = end;
            continue;
        }
        i += 1;
    }
    regions
}

/// The line, without a trailing `//` comment that sits outside a string.
fn code_of(line: &str) -> &str {
    let mut quotes = 0;
    for (n, c) in line.char_indices() {
        if c == '"' {
            quotes += 1;
        } else if c == '/' && quotes % 2 == 0 && line[n..].starts_with("//") {
            return &line[..n];
        }
    }
    line
}

/// The byte ranges of the top-level, comma-separated parts of `line` (commas inside brackets do
/// not split): a match arm is one part, so two arms on one line are two parts.
fn parts_of(line: &str) -> Vec<(usize, usize)> {
    let b = line.as_bytes();
    let (mut parts, mut depth, mut from, mut k) = (vec![], 0i64, 0usize, 0usize);
    while k < b.len() {
        if let Some(n) = skip_literal(b, k) {
            k = n;
            continue;
        }
        match b[k] {
            b'(' | b'[' => depth += 1,
            b')' | b']' => depth -= 1,
            b',' if depth == 0 => {
                parts.push((from, k));
                from = k + 1;
            }
            _ => {}
        }
        k += 1;
    }
    parts.push((from, b.len()));
    parts
}

/// Whether the text that ends at a needle (`before`) leaves it inside the parentheses of a
/// `matches!(`: the last one opened and not yet closed. A `matches!(..)` that closed before the
/// needle (`if matches!(a, B) { Verdict::Pass }`) does not read it.
fn inside_matches(before: &str) -> bool {
    let Some(open) = before.rfind("matches!(") else {
        return false;
    };
    let mut depth = 0i32;
    for c in before[open + "matches!".len()..].chars() {
        match c {
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return false;
        }
    }
    depth > 0
}

/// The places in `product` (already free of test items) that construct a carried value. A
/// comparison, a `matches!` and the pattern side of a match arm read it. A carried value to the
/// right of `=>`, or anywhere else, writes it.
fn carried_writes(rel: &str, product: &str, needles: &[&str]) -> Vec<String> {
    let mut hits = vec![];
    for (n, raw) in product.lines().enumerate() {
        let line = code_of(raw);
        if line.trim_start().starts_with("//") {
            continue;
        }
        for needle in needles {
            for (pos, _) in line.match_indices(needle) {
                let (from, to) = parts_of(line)
                    .into_iter()
                    .find(|(f, t)| *f <= pos && pos < *t)
                    .unwrap_or((0, line.len()));
                let part = &line[from..to];
                let (before, after) = (&part[..pos - from], &part[pos - from + needle.len()..]);
                let in_pattern = part
                    .find("=>")
                    .is_some_and(|a| a >= pos - from + needle.len());
                let compared = before.trim_end().ends_with("==")
                    || before.trim_end().ends_with("!=")
                    || after.trim_start().starts_with("==")
                    || after.trim_start().starts_with("!=")
                    || inside_matches(before);
                if !in_pattern && !compared {
                    hits.push(format!("{rel}:{}: {}", n + 1, raw.trim()));
                }
            }
        }
    }
    hits
}

// ---- store ----

fn store_row() -> Value {
    // the activation rule: what a first write of each kind and encoding turns on
    let mut activation = Map::new();
    for kind in dump::current_frame_kinds() {
        for version in [0u16, 1] {
            let (raw, payload) = if version == 0 {
                (*kind, vec![])
            } else {
                (*kind | codec::VERSIONED, 1u16.to_le_bytes().to_vec())
            };
            let names: Vec<String> = required_features(raw, &payload)
                .into_iter()
                .map(|f| f.name)
                .collect();
            if !names.is_empty() {
                activation.insert(format!("kind {kind} encoding {version}"), json!(names));
            }
        }
    }
    assert!(
        activation.len() >= 5,
        "the activation rules of the carried kinds have a source"
    );
    // the port encodings (hub ports): a frame of one turns on `ported_change`, and the foreign
    // copy too when it holds a foreign part
    for (kind, version) in codec::PORT_ENCODINGS {
        let names: Vec<String> =
            required_features(*kind | codec::VERSIONED, &version.to_le_bytes())
                .into_iter()
                .map(|f| f.name)
                .collect();
        assert!(!names.is_empty(), "a port encoding turns features on");
        activation.insert(format!("kind {kind} encoding {version}"), json!(names));
    }
    let kind_ids: BTreeMap<String, u8> = [
        ("BLOCK", kinds::BLOCK),
        ("CHANGE", kinds::CHANGE),
        ("PROPOSAL", kinds::PROPOSAL),
        ("LANDING", kinds::LANDING),
        ("SNAPSHOT", kinds::SNAPSHOT),
        ("BLOB_CHUNK", kinds::BLOB_CHUNK),
        ("BLOB_MANIFEST", kinds::BLOB_MANIFEST),
        ("REF_UPDATE", kinds::REF_UPDATE),
        ("TAG", kinds::TAG),
        ("ANSWER", kinds::ANSWER),
        ("SIGNATURE", kinds::SIGNATURE),
        ("VIEW_OP", kinds::VIEW_OP),
        ("BATCH_COMMIT", kinds::BATCH_COMMIT),
        ("INTENT", kinds::INTENT),
        ("ALT_SET", kinds::ALT_SET),
        ("REVIEW", kinds::REVIEW),
        ("TENSION", kinds::TENSION),
        ("TRANSITION", kinds::TRANSITION),
        ("REDACTION", kinds::REDACTION),
        ("REDACTION_RESIDUE", kinds::REDACTION_RESIDUE),
        ("REDACTION_APPLY", kinds::REDACTION_APPLY),
        ("REDACTION_CARRIED", kinds::REDACTION_CARRIED),
        ("PLAN", kinds::PLAN),
        ("ASSESSMENT", kinds::ASSESSMENT),
        ("DISPUTE", kinds::DISPUTE),
        ("DISPUTE_RESOLUTION", kinds::DISPUTE_RESOLUTION),
        ("CHECK_REQUEST", kinds::CHECK_REQUEST),
        ("FOREIGN", kinds::FOREIGN),
        ("SNAPSHOT_DELTA", kinds::SNAPSHOT_DELTA),
    ]
    .into_iter()
    .map(|(n, k)| (n.to_string(), k))
    .collect();
    assert_eq!(
        kind_ids.values().max(),
        Some(&kinds::SNAPSHOT_DELTA),
        "the kind ids end at SNAPSHOT_DELTA"
    );
    let latest: BTreeMap<String, u16> = kind_ids
        .iter()
        .map(|(n, k)| (n.clone(), codec::latest(*k)))
        .collect();
    let first: BTreeMap<String, u16> = kind_ids
        .iter()
        .map(|(n, k)| (n.clone(), codec::first(*k)))
        .collect();
    let request = Hash([0; 32]);
    let subject = |s: ReviewSubject| ordinal(&s);
    let review_subjects = json!({
        "Tension": subject(ReviewSubject::Tension {
            id: request,
            vkey: request,
            kind: String::new(),
            severity: String::new(),
            sides: vec![],
            blocks: vec![],
        }),
        "Mention": subject(ReviewSubject::Mention {
            block: BlockId::parse("c-AAAAA").unwrap(),
            entity: BlockId::parse("c-AAAAA").unwrap(),
        }),
        "Pair": subject(ReviewSubject::Pair { key: request, items: vec![] }),
        "Check": subject(ReviewSubject::Check { request }),
    });
    assert_eq!(review_subjects["Check"], 3);
    let verdicts = json!({
        "Dismiss": ordinal(&Verdict::Dismiss),
        "Restore": ordinal(&Verdict::Restore),
        "Tension": ordinal(&Verdict::Tension),
        "NoTension": ordinal(&Verdict::NoTension),
        "Pass": ordinal(&Verdict::Pass),
        "Concern": ordinal(&Verdict::Concern),
        "Fail": ordinal(&Verdict::Fail),
    });
    assert_eq!(
        (
            verdicts["Pass"].clone(),
            verdicts["Concern"].clone(),
            verdicts["Fail"].clone()
        ),
        (json!(4), json!(5), json!(6))
    );
    let acts: Vec<(&str, AnswerAct)> = vec![
        ("RejectProposal", AnswerAct::RejectProposal),
        ("Later", AnswerAct::Later),
        ("Confirm", AnswerAct::Confirm),
        ("RejectDecision", AnswerAct::RejectDecision),
        ("AnswerQuestion", AnswerAct::AnswerQuestion),
        ("Dismiss", AnswerAct::Dismiss),
        ("Tag", AnswerAct::Tag),
        ("ViewOwn", AnswerAct::ViewOwn),
        ("CloseStale", AnswerAct::CloseStale),
        ("Propose", AnswerAct::Propose),
        ("KeepSuspect", AnswerAct::KeepSuspect),
        ("AcceptDeferrals", AnswerAct::AcceptDeferrals),
        ("RefuseDeferrals", AnswerAct::RefuseDeferrals),
        ("RejectReaffirm", AnswerAct::RejectReaffirm),
        ("Dispute", AnswerAct::Dispute),
        ("ResolveDispute", AnswerAct::ResolveDispute),
        ("AcceptVerdict", AnswerAct::AcceptVerdict),
        ("Adopt", AnswerAct::Adopt),
        ("KeepPin", AnswerAct::KeepPin),
    ];
    let answer_acts: Map<String, Value> = acts
        .iter()
        .map(|(n, a)| ((*n).to_string(), json!(ordinal(a))))
        .collect();
    assert_eq!(
        (
            answer_acts["Dispute"].clone(),
            answer_acts["ResolveDispute"].clone(),
            answer_acts["AcceptVerdict"].clone()
        ),
        (json!(14), json!(15), json!(16))
    );
    for (i, (name, _)) in acts.iter().enumerate() {
        assert_eq!(
            answer_acts[*name],
            json!(i as u64),
            "ordinals are declaration order: {name}"
        );
    }
    use rdy_model::plan::{PlanAct, PlanKind, PlanOutcome};
    let other_ordinals = json!({
        "Assurance": {
            "Policy": ordinal(&Assurance::Policy),
            "Relayed": ordinal(&Assurance::Relayed),
            "Local": ordinal(&Assurance::Local),
        },
        "PlanAct": {
            "Confirm": ordinal(&PlanAct::Confirm), "Defer": ordinal(&PlanAct::Defer),
            "Done": ordinal(&PlanAct::Done), "Dismiss": ordinal(&PlanAct::Dismiss),
        },
        "PlanKind": {
            "Update": ordinal(&PlanKind::Update), "Rejustify": ordinal(&PlanKind::Rejustify),
            "Reaffirm": ordinal(&PlanKind::Reaffirm), "Confirm": ordinal(&PlanKind::Confirm),
            "UpdateImplementation": ordinal(&PlanKind::UpdateImplementation),
            "Tension": ordinal(&PlanKind::Tension),
        },
        // the removal report's row kind appended for snapshot deltas (index 15)
        "ImpactKind": {
            "SnapshotDelta": ordinal(&rdy_model::redaction::ImpactKind::SnapshotDelta),
        },
        "PlanOutcome": {
            "Updated": ordinal(&PlanOutcome::Updated), "Relinked": ordinal(&PlanOutcome::Relinked),
            "Repinned": ordinal(&PlanOutcome::Repinned), "Reaffirmed": ordinal(&PlanOutcome::Reaffirmed),
            "Retired": ordinal(&PlanOutcome::Retired), "Committed": ordinal(&PlanOutcome::Committed),
            "Confirmed": ordinal(&PlanOutcome::Confirmed), "Done": ordinal(&PlanOutcome::Done),
            "Deferred": ordinal(&PlanOutcome::Deferred), "Open": ordinal(&PlanOutcome::Open),
            "Dismissed": ordinal(&PlanOutcome::Dismissed),
        },
    });
    // the stable object ids: the identity keys (kind and hash of every stored frame) that the
    // released fixtures pin, and the content domain every block hash derives from
    let fixtures = qa_root().join("fixtures");
    let mut object_ids = Map::new();
    for set in [
        "v3-s18.expect.json",
        "v4-f1-e0.expect.json",
        "v4-f1-e1.expect.json",
    ] {
        let text = std::fs::read_to_string(fixtures.join("dump").join(set)).expect("expect file");
        let v: Value = serde_json::from_str(&text).expect("expect JSON");
        let keys = &v["whole"]["store"]["identity"]["keys"];
        let list: Vec<&str> = keys
            .as_array()
            .unwrap_or_else(|| panic!("{set} holds no identity keys: {keys}"))
            .iter()
            .map(|k| k.as_str().expect("key text"))
            .collect();
        let mut by_kind: BTreeMap<String, u64> = BTreeMap::new();
        for k in &list {
            *by_kind
                .entry(k.split(':').next().unwrap().to_string())
                .or_default() += 1;
        }
        object_ids.insert(
            set.trim_end_matches(".expect.json").to_string(),
            json!({
                "objects": list.len(),
                "by_kind": by_kind,
                "keys_blake3": blake3_of(list.join("\n").as_bytes()),
            }),
        );
    }
    json!({
        "sources": [
            "rdy_store::format", "rdy_store::codec", "rdy_store::kinds", "rdy_model enums",
            "fixtures/store/feature-1", "fixtures/store/hub-canon-1", "fixtures/dump/*.expect.json",
            "rdy_store::sync_state",
        ],
        "manifest": {
            "version": MANIFEST_VERSION,
            "max_bytes": MAX_MANIFEST_BYTES,
            "max_features": MAX_FEATURES,
            "format_file": rdy_store::format::FORMAT_FILE,
            "format_text": rdy_store::format::format_file_text(),
            "features_file": rdy_store::format::FEATURES_FILE,
            "features_first_line": baseline_features()
                .to_text()
                .lines()
                .next()
                .expect("FEATURES has a first line"),
            "authority_ref": REF_STORE_FEATURES,
            "upgrade_receipt_ref": REF_UPGRADE,
            "name_grammar": "[a-z][a-z0-9_]{0,63}",
            "required_rdy_grammar": "three decimal u32 components joined by dots",
        },
        "classes": [
            FeatureClass::Compatible.as_str(),
            FeatureClass::ReadOnlyCompatible.as_str(),
            FeatureClass::Incompatible.as_str(),
        ],
        "features": registered_features(),
        "registered_names": REGISTERED_FEATURES,
        "creation_baseline": baseline_features(),
        "creation_baseline_text": baseline_features().to_text(),
        "activation": activation,
        "feature_rules": {
            "assessment": "an ASSESSMENT, or a LANDING whose assessment is set",
            "check_request": "a CHECK_REQUEST, a REVIEW with subject Check or verdict Pass, Concern or Fail, or an ANSWER with act AcceptVerdict",
            "content_hash_v2": "baseline: every store this rdy writes",
            "dedup_spans": "baseline: every store this rdy creates; an older store at its upgrade, load or take",
            "dispute": "a DISPUTE, a DISPUTE_RESOLUTION, or an ANSWER with act Dispute or ResolveDispute",
            "figure_dark": "a figure BLOCK whose dark_blob is set, alone or in a CHANGE's create or update",
            "foreign_copy": "a FOREIGN, any frame in its kind's optional encoding, or a repo_link block, alone or in a change",
            "hub_canon": "a holder's first move: a batch that writes canon, a view/, a held/ or a replaced/ ref",
            "object_encoding": "any frame of encoding 1 or more",
            "plan_delta": "any PLAN of encoding 1, a whole version or a delta",
            "plan_tension": "a PLAN with a sealed Tension item or Dismissed outcome, or an answer with act Dismiss",
            "ported_change": "the first stored CHANGE of encoding 3 or 4, or REDACTION_RESIDUE of encoding 2",
            "snapshot_delta": "baseline: every store this rdy creates; an older store at its upgrade, load or take; a SNAPSHOT_DELTA",
            "sync_state": "a project's first meta/sync/ ref: a batch that writes one",
            "view_replay": "a CHANGE whose links.replayed_from is set",
        },
        "encoding_versions": {
            "frame_header_bytes": 37,
            "versioned_flag": codec::VERSIONED,
            "registered": codec::REGISTERED.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
            "optional": codec::OPTIONAL.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
            "latest": latest,
            "first": first,
            // hub ports: the encodings a value chooses, never a kind's latest
            "ported": ported_encodings(&kind_ids),
        },
        "kind_ids": kind_ids,
        "current_frame_kinds": dump::current_frame_kinds(),
        "ref_families": rdy_qa::every_kind::FAMILIES,
        "ordinals": {
            "AnswerAct": answer_acts,
            "ReviewSubject": review_subjects,
            "Verdict": verdicts,
            "others": other_ordinals,
        },
        "content_domain": String::from_utf8_lossy(rdy_model::block::CONTENT_DOMAIN).trim_end_matches('\0'),
        "object_ids": object_ids,
        "native_fixture": digests(&fixtures.join("store/feature-1"), |_| true),
        // the first-use native holder of hub_canon (Sync client A Task 1b)
        "holder_fixture": digests(&fixtures.join("store/hub-canon-1"), |_| true),
        // a project's sync state refs and their bounds (D-3RSCW, Sync client A Task 2)
        "sync_state": sync_state_facts(),
        // hub ports (D-RHYNQ, D-PKC71, D-1QT23, D-08M5W, D-3DG3R, D-3JN9N)
        "port_residue": super::release_hub_ports_contract::store_facts().residue.clone(),
        "port_bundle": super::release_hub_ports_contract::hub_probe().bundle.clone(),
        "port_provenance": port_provenance(),
        "port_bases": super::release_hub_ports_contract::hub_probe().bases.clone(),
        "port_removals": super::release_hub_ports_contract::hub_probe().removals.clone(),
    })
}

/// The encodings of [`codec::PORT_ENCODINGS`] by the name of their kind, ascending.
fn ported_encodings(kind_ids: &BTreeMap<String, u8>) -> Value {
    let mut out: BTreeMap<String, Vec<u16>> = BTreeMap::new();
    for (kind, version) in codec::PORT_ENCODINGS {
        let name = kind_ids
            .iter()
            .find(|(_, k)| *k == kind)
            .map(|(n, _)| n.clone())
            .expect("a named kind");
        out.entry(name).or_default().push(*version);
    }
    json!(out)
}

/// `store.port_provenance`: the stored vectors of a port, and what a hub carry and a replay of a
/// port record besides its source.
fn port_provenance() -> Value {
    let mut m = super::release_hub_ports_contract::store_facts()
        .provenance
        .as_object()
        .expect("vectors")
        .clone();
    for (k, v) in super::release_hub_ports_contract::hub_probe()
        .provenance
        .as_object()
        .expect("runtime facts")
    {
        m.insert(k.clone(), v.clone());
    }
    m.insert(
        "replay_copies_origin".into(),
        json!(super::release_hub_ports_contract::local_probe().replay_copies_origin),
    );
    Value::Object(m)
}

/// The sync state refs of one remote `<remote>` and view `<name>` (D-3RSCW), their value and
/// name bounds and the write kinds, each from `rdy_store::sync_state`.
fn sync_state_facts() -> Value {
    use rdy_store::sync_state as st;
    json!({
        "refs": [
            st::canon_ref("<remote>"),
            st::view_ref("<remote>", "<name>"),
            st::upload_ref("<remote>"),
            st::pending_ref("<remote>"),
        ],
        "prefix": st::SYNC_REF,
        "max_value_bytes": st::MAX_VALUE_BYTES,
        "max_url_bytes": st::MAX_URL_BYTES,
        "max_push_bytes": st::MAX_PUSH_BYTES,
        "max_remote_bytes": st::MAX_REMOTE_BYTES,
        "max_view_chars": st::MAX_VIEW_CHARS,
        "write_kinds": [[st::KIND_CANON, "canon"], [st::KIND_VIEW, "view"]],
        "feature": rdy_store::format::FEATURE_SYNC_STATE,
    })
}

// ---- dump and load ----

/// An MCP client on `dir` whose home and config are the empty home of this test binary: a probe
/// reads no operator file on any platform, and its replies cannot depend on one. Its owned calls
/// carry their current values derived from `dir`'s secret and load nothing, so each reply is the
/// one a fresh agent gets (it still owes the reminder), as the released shapes were taken.
fn isolated_mcp(dir: &Path) -> rdy_qa::mcp::McpClient {
    rdy_qa::mcp::McpClient::start_isolated(dir, rdy_qa::fixtures::empty_home()).derived(dir)
}

/// Runs the release binary in `dir` without a daemon; returns its exit value, stdout and stderr.
fn rdy_in(dir: &Path, env: &[(String, String)], args: &[&str]) -> (i32, String, String) {
    let mut cmd = rdy_qa::fixtures::rdy_command();
    cmd.args(["--no-daemon", "--project"])
        .arg(dir)
        .args(args)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env_remove("RDY_ACTOR")
        .env_remove("RDY_RUN")
        .current_dir(dir);
    let o = output_within(&mut cmd, Duration::from_secs(120)).expect("run rdy");
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn dump_load_row() -> Value {
    let dump_dir = qa_root().join("fixtures/dump");
    let pairs: Vec<Value> = dump::READS
        .iter()
        .map(|(d, s)| {
            json!({
                "dump_format": d,
                "store_format": s,
                "frame_kinds": dump::frame_kinds(*d, *s).expect("a released pair has kinds"),
            })
        })
        .collect();
    assert_eq!(pairs.len(), 9, "nine released pairs");
    let probes: Vec<Value> = [
        ".rdy.yaml",
        ".rdyignore",
        ".rdy/packs/team.yaml",
        ".rdy/packs/.hidden.yaml",
        ".rdy/packs/x.txt",
        "docs/a.yaml",
    ]
    .iter()
    .map(|p| json!([p, dump::is_project_file(p)]))
    .collect();
    // empty-target behaviour: a load into an empty directory, then into the loaded one
    let mut empty_target = Map::new();
    let (cfg, env) = rdy_qa::fixtures::human_env("human:qa");
    let target = tempfile::tempdir().expect("tempdir");
    let source = dump_dir.join("v4-f1-e0.rdydump");
    let (code, out, _) = rdy_in(
        target.path(),
        &env,
        &["--json", "load", source.to_str().unwrap(), "."],
    );
    let loaded: Value = serde_json::from_str(out.trim()).unwrap_or(json!(null));
    empty_target.insert(
        "into_empty_directory".into(),
        json!({"exit": code, "reply": shape(&loaded)}),
    );
    let (code, _, err) = rdy_in(
        target.path(),
        &env,
        &["--json", "load", source.to_str().unwrap(), "."],
    );
    let refused: Value = serde_json::from_str(err.trim()).unwrap_or(json!(null));
    empty_target.insert(
        "into_a_directory_with_a_store".into(),
        json!({
            "exit": code,
            "code": refused["code"],
            "reply": shape(&refused),
        }),
    );
    drop(cfg);
    assert_eq!(
        empty_target["into_empty_directory"]["exit"], 0,
        "the load of a released fixture into an empty directory succeeds: {empty_target:?}"
    );
    json!({
        "sources": ["rdy_store::dump", "fixtures/dump", "fixtures/sync", "rdy load"],
        "magic": String::from_utf8_lossy(dump::MAGIC),
        "dump_format": dump::DUMP_FORMAT,
        "reads_features": dump::READS_FEATURES,
        "released_pairs": pairs,
        "current_frame_kinds": dump::current_frame_kinds(),
        // the kinds a feature adds to a dump-4 batch, each with its feature (SD1 Task 6:
        // SNAPSHOT_DELTA with snapshot_delta)
        "feature_frame_kinds": dump::feature_frame_kinds()
            .iter()
            .map(|(f, k)| json!([f, k]))
            .collect::<Vec<_>>(),
        "container_record_kinds": {
            "HEADER": dump::rec::HEADER, "FILE": dump::rec::FILE, "BATCH": dump::rec::BATCH,
            "DROPPED": dump::rec::DROPPED, "TRAILER": dump::rec::TRAILER,
        },
        "sizes": {
            "header_fixed": dump::HEADER_FIXED, "trailer": dump::TRAILER_LEN,
            "dropped": dump::DROPPED_LEN, "encoded_dropped": dump::ENCODED_DROPPED_LEN,
            "max_files": dump::MAX_FILES, "max_file_bytes": dump::MAX_FILE_BYTES,
        },
        "project_file_probes": probes,
        "fixture_digests": digests(&dump_dir, |_| true),
        "empty_target": empty_target,
        // hfp5 (D-99CWC, D-HX6BX): a project forked at a tag, through a reindex and a load
        "fork_at": super::release_hub_forks_contract::fork_probe().facts.clone(),
        // hub ports: a carried view through a reindex, a dump and its load, and a sync; the
        // landing facts of a landed port, from a project and from its dump
        "hub_ports": super::release_hub_ports_contract::hub_probe().facts.clone(),
        "port_landing_facts": super::release_hub_ports_contract::local_probe().landing_facts.clone(),
    })
}

// ---- sync ----

fn sync_row() -> Value {
    let sync_dir = qa_root().join("fixtures/sync");
    let carrier = sync_dir.join("v2-f1-e1.rdysync");
    let report = rdy_engine::stream_check::check_batch(
        std::fs::File::open(&carrier).expect("the carrier fixture opens"),
        None,
    )
    .expect("the carrier fixture is a valid batch");
    let mut kinds_seen: BTreeMap<u8, u64> = BTreeMap::new();
    for k in &report.keys {
        *kinds_seen.entry(k.kind).or_default() += 1;
    }
    let header = serde_json::to_value(&report.header).expect("header JSON");
    json!({
        "sources": ["rdy_store::sync_stream", "fixtures/sync", "rdy_engine::stream_check"],
        "magic": String::from_utf8_lossy(sync_stream::MAGIC),
        "stream_format": sync_stream::STREAM_FORMAT,
        "record_kinds": {
            "HEADER": sync_stream::rec::HEADER,
            "DROPPED": sync_stream::rec::DROPPED,
            "TRAILER": sync_stream::rec::TRAILER,
        },
        "order": ["HEADER", "object frames and DROPPED records", "TRAILER"],
        "header_fields": [
            "features_len: u32", "features: canonical JSON", "repo_id: [u8; 16]",
            "purpose: u8", "tag: [u8; 32]", "prerequisites: u32", "keys: kind u8 + hash [u8; 32]",
        ],
        "purposes": purposes(),
        // the canon and view histories of stream format 4 and the upload minimum (D-KE83X,
        // D-4XHPH; Sync client A Task 2)
        "history": history_facts(),
        // the views that travel with a sync (D-4E32E, D-47HVF; Sync client A Task 4)
        "views": synced_view_facts(),
        "logical_keys": "kind: u8 || hash: [u8; 32]",
        "prerequisite_order": "strictly ascending logical keys",
        "trailer_fields": ["records: u64", "bytes: u64", "digest: [u8; 32]"],
        "sizes": {
            "header_fixed": sync_stream::HEADER_FIXED, "key": sync_stream::KEY_LEN,
            "trailer": sync_stream::TRAILER_LEN, "max_header": sync_stream::MAX_HEADER_BYTES,
            "max_prerequisites": sync_stream::MAX_PREREQUISITES,
            "max_stream_bytes": sync_stream::MAX_STREAM_BYTES,
            "max_records": sync_stream::MAX_RECORDS, "max_edges": sync_stream::MAX_EDGES,
            "max_history_depth": sync_stream::MAX_HISTORY_DEPTH,
            "max_batch_files": sync_stream::MAX_BATCH_FILES,
        },
        "sync_kinds": sync_stream::SYNC_KINDS,
        "carrier_fixture": {
            "name": "v2-f1-e1.rdysync",
            "header": header,
            "records": report.records,
            "bytes": report.bytes,
            "digest": report.digest.to_string(),
            "kinds": kinds_seen,
        },
        "fixture_digests": digests(&sync_dir, |_| true),
    })
}

// ---- working copy ----

/// The checked-out project of the working-copy row: a doc in a folder with a claim.
fn wc_project() -> (rdy_qa::daemon::Served, Vec<String>) {
    rdy_model::seed_ids_for_tests(14);
    let _clock = rdy_qa::golden::fixture_clock();
    let s = rdy_qa::daemon::Served::new();
    let mut r = rdy_engine::Rdy::open(s.dir.path()).expect("open the served project");
    let w = rdy_qa::fixtures::write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "folder", "id": "$f", "fields": {"name": "guides", "title": "Guides"}},
            {"op": "create", "type": "doc", "id": "$d", "parent": "$f", "fields": {"name": "intro", "title": "Intro", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Start"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$s", "body": "Hello."},
            {"op": "create", "type": "claim", "id": "$c", "parent": "$s", "after": "$p", "body": "Claims hold.", "links": {"describes": [{"target": "$p"}]}}
        ]),
    )
    .expect("seed the tree");
    rdy_qa::fixtures::land(&mut r, "work").expect("land the seed");
    r.close().expect("close");
    rdy_model::unseed_ids_for_tests();
    let ids = ["$f", "$d", "$s", "$p", "$c"]
        .iter()
        .map(|k| w.created[*k].clone())
        .collect();
    (s, ids)
}

fn wc_row() -> Value {
    let (s, ids) = wc_project();
    let run = |args: &[&str]| -> (bool, Value, String) {
        let mut a = vec!["--no-daemon", "--json"];
        a.extend_from_slice(args);
        let o = s.rdy(&a);
        let text = String::from_utf8_lossy(&o.stdout).into_owned();
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        let v = serde_json::from_str(text.trim())
            .or_else(|_| serde_json::from_str(err.trim()))
            .unwrap_or(json!(null));
        (o.status.success(), v, err)
    };
    let (ok, checkout, _) = run(&["checkout"]);
    assert!(ok, "the checkout succeeds: {checkout}");
    // the sidecar state under .rdy/wc, by file, with the shape of each YAML file
    let wc_dir = s.dir.path().join(".rdy/wc");
    let mut state = Map::new();
    let mut files: Vec<String> = vec![];
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).expect("read dir") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                walk(&p, base, out);
            } else {
                out.push(
                    p.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    walk(&wc_dir, &wc_dir, &mut files);
    files.sort();
    let mut state_names: Vec<String> = files
        .iter()
        .map(|f| {
            // a base copy or a stage file is named by the path it holds
            if f.starts_with("base/") || f.starts_with("stage/") {
                format!("{}<path>", &f[..f.find('/').unwrap() + 1])
            } else {
                f.clone()
            }
        })
        .collect();
    state_names.dedup();
    for f in files
        .iter()
        .filter(|f| f.ends_with(".yaml") && !f.starts_with("base/"))
    {
        let text = std::fs::read_to_string(wc_dir.join(f)).expect("state file");
        let v: Value = serde_yaml_ng::from_str(&text).unwrap_or(json!(null));
        state.insert(f.clone(), shape(&v));
    }
    // the member files, as the person edits them
    let mut members = Map::new();
    for rel in ["guides/_folder.yaml", "guides/intro.yaml"] {
        let text = std::fs::read_to_string(s.dir.path().join(rel)).expect("member file");
        let v: Value = serde_yaml_ng::from_str(&text).expect("member YAML");
        members.insert(rel.to_string(), shape(&v));
    }
    // the edit input grammar: an unknown key is refused, with the nearest known key named
    let intro = s.dir.path().join("guides/intro.yaml");
    let original = std::fs::read_to_string(&intro).expect("read the doc file");
    let edited = original.replacen("  body: Claims hold.", "  bodyy: Claims hold.", 1);
    let bad = if edited == original {
        original.replacen("body: Claims hold.", "bodyy: Claims hold.", 1)
    } else {
        edited
    };
    assert_ne!(
        bad, original,
        "the claim's body line is in the file:\n{original}"
    );
    std::fs::write(&intro, &bad).expect("write the edited file");
    let (_ok, refusal, err) = run(&["check"]);
    let refusal = if refusal.is_null() {
        json!({"stderr": normalize(&err, &[s.dir.path()])})
    } else {
        refusal
    };
    let refusal = serde_json::from_str::<Value>(&normalize(&refusal.to_string(), &[s.dir.path()]))
        .unwrap_or(refusal);
    std::fs::write(&intro, &original).expect("restore the doc file");
    let commits = wc_commit_replies(&s, &ids[2]);
    let mut ids_seen = ids;
    ids_seen.sort();
    json!({
        "sources": ["rdy checkout", ".rdy/wc", "rdy check", "rdy commit", "rdy_engine::wc"],
        "state_directory": ".rdy/wc",
        "state_files": state_names,
        "state_shapes": state,
        "member_shapes": members,
        "checkout_reply": shape(&checkout),
        "commit_replies": commits,
        "unknown_key_refusal": refusal,
        "state_constants": {
            "wc_dir": rdy_engine::wc::state::WC_DIR,
            "worktrees_dir": rdy_engine::wc::state::WORKTREES_DIR,
            "pointer_file": rdy_engine::wc::state::POINTER_FILE,
            "checkout_file": rdy_engine::wc::state::CHECKOUT_FILE,
            "update_file": rdy_engine::wc::state::UPDATE_FILE,
            "max_briefs": rdy_engine::wc::state::MAX_BRIEFS,
            "blobs_dir": rdy_engine::wc::layout::BLOBS_DIR,
            "theirs_suffix": rdy_engine::wc::layout::THEIRS_SUFFIX,
            "folder_theirs": rdy_engine::wc::layout::FOLDER_THEIRS,
            "max_member_bytes": rdy_engine::wc::layout::MAX_MEMBER_BYTES,
        },
        "seeded_blocks": ids_seen.len(),
    })
}

/// nb9 (O9, FW-E4): the replies of a commit that creates a prose block under `section`, by the
/// person (no daemon) and by an agent (through the daemon, which an agent commit needs). The
/// person's reply holds the write's receipt as `briefing` and the briefing the CLI made for the
/// commit as `cited_briefing`; the agent's holds the receipt and no cited briefing.
fn wc_commit_replies(s: &rdy_qa::daemon::Served, section: &str) -> Value {
    let intro = s.dir.path().join("guides/intro.yaml");
    let add_prose = |body: &str| {
        let orig = std::fs::read_to_string(&intro).expect("read the doc file");
        std::fs::write(
            &intro,
            format!("{orig}- type: prose\n  parent: {section}\n  body: {body}\n"),
        )
        .expect("write the doc file");
    };
    let human = |args: &[&str]| {
        let mut a = vec!["--no-daemon", "--json"];
        a.extend_from_slice(args);
        s.json(&a)
    };
    add_prose("Made by a person.");
    let (ok, v) = human(&["add", "guides/intro.yaml"]);
    assert!(ok, "the person stages the doc: {v}");
    let (ok, person) = human(&["commit", "-m", "create"]);
    assert!(ok, "the person's commit succeeds: {person}");
    assert_eq!(person["briefing"]["covers"], 1, "{person}");
    assert!(person["briefing"]["token"].is_string(), "{person}");
    assert!(
        person["cited_briefing"]["base"]["token"].is_string(),
        "{person}"
    );
    let agent = |args: &[&str]| {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        s.json_as("agent:qa", Some("r1"), &a)
    };
    let (ok, v) = agent(&["checkout"]);
    assert!(ok, "the agent checks out its view: {v}");
    add_prose("Made by an agent.");
    let (ok, v) = agent(&["add", "guides/intro.yaml"]);
    assert!(ok, "the agent stages the doc: {v}");
    let (ok, by_agent) = agent(&["commit", "-m", "create"]);
    assert!(ok, "the agent's commit succeeds: {by_agent}");
    assert_eq!(by_agent["briefing"]["covers"], 1, "{by_agent}");
    assert!(by_agent["briefing"]["token"].is_string(), "{by_agent}");
    assert!(by_agent.get("cited_briefing").is_none(), "{by_agent}");
    s.stop();
    json!({"human": shape(&person), "agent": shape(&by_agent)})
}

// ---- signatures ----

fn signatures_row() -> Value {
    use rdy_engine::signature_check::check_signature;
    let mut vectors = Map::new();
    for (name, sk) in [("plain_ed25519", false), ("security_key", true)] {
        let v = rdy_qa::signing::vector(sk);
        let c = check_signature(&v.record, &v.context, Some(&v.trust));
        assert_eq!(c.code, None, "the existing vector verifies: {c:?}");
        vectors.insert(
            name.into(),
            json!({
                "statement": String::from_utf8_lossy(&v.record.statement),
                "namespace": v.record.namespace,
                "subject": v.record.subject.to_string(),
                "signature_id": v.record.id().to_string(),
                "sshsig_len": v.record.sig.len(),
                "sshsig_blake3": blake3_of(&v.record.sig),
                "signed_by": {"actor": v.record.signed_by.actor, "role": format!("{:?}", v.record.signed_by.role)},
                "key": c.key,
                "check_code": c.code,
            }),
        );
    }
    // the statement grammar, built from fixed inputs for every source and version
    let by = |actor: &str, run: Option<&str>| Provenance {
        actor: actor.into(),
        run: run.map(str::to_string),
        role: Role::Approver,
        at_ms: 1,
    };
    let mut landing = match rdy_qa::signing::vector(false).context.subject {
        rdy_engine::signature_check::SignatureSubject::Landing { record, .. } => record,
        other => panic!("the vector signs a landing: {other:?}"),
    };
    let repo = RepoId([0x14; 16]);
    let key = "SHA256:8nEdi2dFYm+E9JRNIKxJNA5RGKdcAaVkhr4NVgAnE/4";
    let text = |b: Vec<u8>| String::from_utf8(b).expect("a statement is UTF-8");
    let mut statements = Map::new();
    statements.insert(
        "approval_local".into(),
        json!(text(
            statement(StatementSource::Approval(&landing), Some(repo), key).unwrap()
        )),
    );
    landing.assurance = Assurance::Relayed;
    landing.relayed_by = Some(ActorRun {
        actor: "agent:qa".into(),
        run: Some("r1".into()),
    });
    landing.relay_evidence = Some(rdy_model::RelayEvidence {
        quoted: "ship it".into(),
        session_ref: "session-1".into(),
        question: None,
    });
    landing.evidence = Some(rdy_model::ApprovalEvidence {
        kind: rdy_model::EvidenceKind::Text,
        options: vec![],
        choice: None,
        card_hash: None,
    });
    statements.insert(
        "approval_relayed".into(),
        json!(text(
            statement(StatementSource::Approval(&landing), Some(repo), key).unwrap()
        )),
    );
    for v in [1u8, 2] {
        let b = rdy_model::signature::statement_for_version(
            StatementSource::RelayApproval(&landing),
            Some(repo),
            key,
            v,
        )
        .unwrap();
        statements.insert(format!("relay_approve_v{v}"), json!(text(b)));
    }
    statements.insert(
        "relay_evidence_hash".into(),
        json!(
            rdy_model::signature::relay_evidence_hash(&landing)
                .unwrap()
                .to_string()
        ),
    );
    let tag = rdy_model::Tag {
        name: "v1.0.0".into(),
        landing: Hash([4; 32]),
        message: None,
        tagged_by: by("human:qa", None),
    };
    statements.insert(
        "tag".into(),
        json!(text(
            statement(
                StatementSource::Tag {
                    hash: tag.id(),
                    tag: &tag
                },
                Some(repo),
                key
            )
            .unwrap()
        )),
    );
    let relay_answer = Answer {
        item: "tag:v1.0.0".into(),
        act: AnswerAct::Tag,
        option: None,
        label: None,
        options: vec![],
        card_hash: None,
        targets: vec![],
        person: by("human:qa", None),
        relayed_by: Some(ActorRun {
            actor: "agent:qa".into(),
            run: Some("r1".into()),
        }),
        relay_evidence: None,
        evidence_kind: None,
        note: None,
    };
    for v in [1u8, 2] {
        let b = rdy_model::signature::statement_for_version(
            StatementSource::RelayTag {
                hash: tag.id(),
                tag: &tag,
                answer_hash: Hash([5; 32]),
                answer: &relay_answer,
            },
            Some(repo),
            key,
            v,
        )
        .unwrap();
        statements.insert(format!("relay_tag_v{v}"), json!(text(b)));
    }
    statements.insert(
        "keybind".into(),
        json!(text(
            statement(
                StatementSource::Keybind {
                    account: "acct-1",
                    challenge: "challenge-1"
                },
                None,
                key
            )
            .unwrap()
        )),
    );
    let namespaces: Map<String, Value> = [
        StatementKind::Approval,
        StatementKind::Relay,
        StatementKind::Tag,
        StatementKind::Keybind,
    ]
    .into_iter()
    .map(|k| (k.as_str().to_string(), json!(k.namespace())))
    .collect();
    json!({
        "sources": ["rdy_model::signature", "rdy_qa::signing vectors", "rdy_engine::signature_check"],
        "algorithm": "ssh-ed25519 and sk-ssh-ed25519@openssh.com in an SSHSIG envelope with sha512",
        "envelope": "SSHSIG blob over the statement bytes, in the namespace of the statement kind",
        "key_representation": "SHA256:<43 base64 characters> fingerprint of the OpenSSH public key",
        "statement_header": "rdy-statement: <1 | 2>",
        "namespaces": namespaces,
        "limits": {
            "statement": rdy_model::signature::MAX_STATEMENT,
            "value": rdy_model::signature::MAX_VALUE,
            "namespace": rdy_model::signature::MAX_NAMESPACE,
            "sig": rdy_model::signature::MAX_SIG,
            "signature": rdy_model::signature::MAX_SIGNATURE,
            "signer_text": rdy_model::signature::MAX_SIGNER_TEXT,
        },
        "statements": statements,
        "vectors": vectors,
        "carried": carried_signature(),
        // hfp5 (D-HX6BX, D-CDQF7): the lineage of a hub fork, for baselines and signatures
        "hub_fork_lineage": super::release_hub_forks_contract::lineage_probe().clone(),
    })
}

/// scc3 (D-8ZEHP, D-9YAQS, D-6Z9BR): a signature that a pull replay carried to L′ with its
/// statement and signature bytes unchanged. The check rebuilds the statement with L′'s base set
/// to the base of a landing on L′'s replay chain (its `rebased_from`, then each source's own, in
/// turn), and names that landing in `carried_from`. The vector is the plain one, carried by two
/// pulls: to a replay of its landing, then to a replay of that replay, each on another base.
fn carried_signature() -> Value {
    use rdy_engine::signature_check::{CheckContext, SignatureSubject, check_signature_carried};
    let v = rdy_qa::signing::vector(false);
    let SignatureSubject::Landing { hash, record } = &v.context.subject else {
        unreachable!("the vector signs a landing")
    };
    // the first pull's replay, on another base
    let first = Hash([0x5e; 32]);
    let first_record = rdy_model::LandingRecord {
        prev: Some(Hash([0x5b; 32])),
        rebased_from: vec![*hash],
        ..record.clone()
    };
    // the second pull's replay of `first`: the subject
    let replay = Hash([0x5d; 32]);
    let carried = rdy_model::LandingRecord {
        prev: Some(Hash([0x5c; 32])),
        rebased_from: vec![first],
        ..record.clone()
    };
    let context = CheckContext {
        subject: SignatureSubject::Landing {
            hash: replay,
            record: carried,
        },
        ..v.context.clone()
    };
    let record = rdy_model::signature::Signature {
        subject: replay,
        ..v.record.clone()
    };
    let sources = [(first, first_record), (*hash, record_of(&v))];
    let check = check_signature_carried(&record, &context, Some(&v.trust), &sources);
    assert_eq!(check.carried_from, Some(hash.to_string()), "{check:?}");
    let json = serde_json::to_value(&check).unwrap();
    json!({
        "result_member": "carried_from",
        "result_value": "the full hash of the landing on the subject's replay chain whose base the statement names; absent for any other signature",
        "statement_rule": "the statement rebuilt from the subject with its base set to that landing's base; every other signed field is the subject's",
        "chain": "the subject's rebased_from, then each held source's own rebased_from in turn, breadth first, each landing once; the first landing whose base the statement names",
        "record": "a new SIGNATURE whose subject is the replayed landing, with the source's namespace, statement, signature bytes and signer",
        "cli": rdy_engine::signing_read::signature_line(&json),
        "check": json,
    })
}

/// The landing record the vector `v` signs.
fn record_of(v: &rdy_qa::signing::Vector) -> rdy_model::LandingRecord {
    match &v.context.subject {
        rdy_engine::signature_check::SignatureSubject::Landing { record, .. } => record.clone(),
        _ => unreachable!("the vector signs a landing"),
    }
}

// ---- the seeded project and the probes ----

/// The project of the probes: a landed spec with a tag, a suspect, an open tension, a pending
/// batch (its approval card, four exceptions and an advice card) and a view with a review
/// request, so no result array of the probes is empty for lack of data.
struct Rich {
    dir: tempfile::TempDir,
    batch: rdy_qa::intake::Batch,
    /// nb4: a prose block with a located unlinked mention, so a briefing of it lists the text.
    mention: String,
    /// A claim that names the same term unlinked: since D-KVQ7F a prose mention is no issue, so
    /// only a normative block still raises the located unlinked-mention issue (`text?` member).
    claim_mention: String,
    /// nb8 (TASK-978 X2, D-YXBXH): the doc `crowd-0` that holds `mention`, so a block created in
    /// it has `mention` as its one baseline section neighbor; and claims `k1` and `k2` of doc
    /// `crowd-1`, so an edit of `k1` has `k2` as its one section neighbor.
    crowd: String,
    k1: String,
}

/// The pack of the probes: one area, so the coverage areas hold an entry.
/// One advisory rule that only a note can fail, so one probe write carries a failure row in
/// `on_change.checks` and no other probe meets it (ck8, D-JQD5X). Two module rules of a note
/// (wck6, D-ZRXY0): one whose module fails it with its own text, and one whose module traps, so
/// the probe write gives a module failure row and a cannot-judge row too.
const RICH_PACK: &str = "name: rdy-release\nversion: \"1\"\nextends: rdy-standard\nareas:\n  spec:\n    description: the spec doc\n    paths: [spec, spec/**]\nrules:\n  - name: notes-are-claims\n    select: type = note\n    require: type = claim\n    severity: advisory\n    message: a note is not a claim\n    fix: write it as a claim\n";

/// [`RICH_PACK`] with its two module rules.
fn rich_pack() -> String {
    format!(
        "{RICH_PACK}  - name: notes-module\n    select: type = note\n    module: {}\n    severity: advisory\n    message: the module fails a note\n    fix: write it as a claim\n  - name: notes-module-traps\n    select: type = note\n    module: {}\n    severity: advisory\n    message: the module traps\n    fix: write it as a claim\n",
        WASM_FAIL_TEXT.trim(),
        WASM_TRAP.trim()
    )
}

fn rich_project() -> Rich {
    use rdy_qa::tensions::{put, upd};
    rdy_model::seed_ids_for_tests(14);
    let _clock = rdy_qa::golden::fixture_clock();
    let (dir, mut r, batch) = rdy_qa::intake::batch_project();
    r.tag(
        &rdy_qa::fixtures::approver(),
        "v1.0.0",
        None,
        Some("Release 1".into()),
    )
    .expect("tag the spec");
    // a landed edit of claim A: claim B, pinned to A, is a suspect
    rdy_qa::fixtures::write(
        &mut r,
        "s",
        json!([{"op": "update", "id": batch.spec.a.to_string(), "body": "A holds, now at length."}]),
    )
    .expect("edit A");
    rdy_qa::fixtures::land(&mut r, "s").expect("land the edit");
    // nb4 (D-YXBXH): nine more docs at the top level (a crowded level), and in one of them a
    // prose block that is one question and names a term it is not linked to (a located
    // unlinked mention)
    let mut ops: Vec<Value> = vec![];
    for n in 0..9 {
        ops.push(json!({"op": "create", "type": "doc", "id": format!("$c{n}"),
            "fields": {"name": format!("crowd-{n}"), "title": format!("Crowd {n}"), "doc_type": "page"}}));
    }
    ops.push(
        json!({"op": "create", "type": "term", "parent": "$c0", "fields": {"name": "Ledger"},
        "body": "Holds balances."}),
    );
    ops.push(
        json!({"op": "create", "type": "prose", "id": "$ask", "parent": "$c0",
        "body": "Who keeps the Ledger?"}),
    );
    ops.push(
        json!({"op": "create", "type": "claim", "id": "$cm", "parent": "$c2",
        "body": "The Ledger keeps the balances."}),
    );
    for k in ["$k1", "$k2"] {
        ops.push(
            json!({"op": "create", "type": "claim", "id": k, "parent": "$c1",
            "body": format!("Crowd claim {}.", &k[2..])}),
        );
    }
    let crowded =
        rdy_qa::fixtures::write(&mut r, "crowd", Value::Array(ops)).expect("write the crowd");
    let (mention, claim_mention, crowd, k1) = (
        crowded.created["$ask"].clone(),
        crowded.created["$cm"].clone(),
        crowded.created["$c0"].clone(),
        crowded.created["$k1"].clone(),
    );
    rdy_qa::fixtures::land(&mut r, "crowd").expect("land the crowd");
    // a view that gives the reviewers a request
    put(&mut r, "a", upd(&batch.spec.c, "C contradicts B."));
    r.close().expect("close");
    rdy_qa::packs::use_pack(dir.path(), "rdy-release", &rich_pack(), "");
    std::fs::write(dir.path().join(".rdy/local.yaml"), "actor: human:qa\n").expect("the person");
    rdy_model::unseed_ids_for_tests();
    Rich {
        dir,
        batch,
        mention,
        claim_mention,
        crowd,
        k1,
    }
}

/// What the probes saw, by label: for each, the merged shape of every success and of every
/// refusal, and the refusal codes (MCP) or the exit values (CLI).
#[derive(Default)]
struct Seen(BTreeMap<String, Value>);

impl Seen {
    fn note(&mut self, label: &str, slot: &str, shape: Value) {
        let e = self.0.entry(label.to_string()).or_insert_with(|| json!({}));
        let merged = match e.get(slot) {
            Some(old) => merge_shape(old, &shape),
            None => shape,
        };
        e[slot] = merged;
    }

    fn add_to_set(&mut self, label: &str, slot: &str, item: Value) {
        let e = self.0.entry(label.to_string()).or_insert_with(|| json!({}));
        let mut items: Vec<Value> = e
            .get(slot)
            .and_then(|v| v.as_array().cloned())
            .unwrap_or_default();
        if !items.contains(&item) {
            items.push(item);
            items.sort_by_key(Value::to_string);
        }
        e[slot] = Value::Array(items);
    }

    fn into_value(self) -> Value {
        Value::Object(self.0.into_iter().collect())
    }
}

/// One MCP call, noted under `label`.
fn mcp_probe(
    seen: &mut Seen,
    c: &mut rdy_qa::mcp::McpClient,
    tool: &str,
    label: &str,
    args: Value,
) -> rdy_qa::mcp::Reply {
    use rdy_qa::mcp::Reply;
    let reply = c.call(tool, args);
    match &reply {
        Reply::Ok(v) => seen.note(label, "ok", shape(v)),
        Reply::ToolError(v) => {
            seen.note(label, "refused", shape(v));
            seen.add_to_set(label, "refusal_codes", v["code"].clone());
        }
        Reply::RpcError(v) => seen.note(label, "protocol_error", shape(v)),
    }
    reply
}

/// The value of a success, else null.
fn ok_of(reply: &rdy_qa::mcp::Reply) -> Value {
    match reply {
        rdy_qa::mcp::Reply::Ok(v) => v.clone(),
        _ => Value::Null,
    }
}

/// A write tool called with no briefing; when it asks for one (E_BRIEF_REQUIRED, E_BRIEF_STALE)
/// the briefing of `ids` in `view` is fetched and the call repeats with its token. `at` is the
/// path of the parameter that holds the token (`brief`, or `decision.brief`).
fn mcp_briefed(
    seen: &mut Seen,
    c: &mut rdy_qa::mcp::McpClient,
    tool: &str,
    label: &str,
    mut args: Value,
    ids: &[String],
    view: &str,
) -> rdy_qa::mcp::Reply {
    let first = mcp_probe(seen, c, tool, label, args.clone());
    if matches!(first.code(), Some("E_BRIEF_REQUIRED" | "E_BRIEF_STALE")) {
        let b = ok_of(&mcp_probe(
            seen,
            c,
            "rdy_brief",
            "rdy_brief",
            json!({"ids": ids, "scope": view}),
        ));
        let token = b["base"]["token"].clone();
        assert!(token.is_string(), "the briefing holds a token: {b}");
        if tool == "rdy_supersede" {
            args["decision"]["brief"] = token;
        } else {
            args["brief"] = token;
        }
        return mcp_probe(seen, c, tool, label, args);
    }
    first
}

/// One CLI call in the person's environment with `--json`, noted under `label`; the parsed
/// body of stdout (else of stderr), or null.
fn cli_probe(
    seen: &mut Seen,
    dir: &Path,
    env: &[(String, String)],
    label: &str,
    args: &[&str],
) -> Value {
    let mut a = vec!["--json"];
    a.extend_from_slice(args);
    let (code, out, err) = rdy_in(dir, env, &a);
    note_cli(seen, label, code, &out, &err)
}

/// One finished CLI call, noted under `label`: its exit value, and the shape of the JSON body of
/// stdout (else of stderr); the parsed body, or null.
fn note_cli(seen: &mut Seen, label: &str, code: i32, out: &str, err: &str) -> Value {
    seen.add_to_set(label, "exits", json!(code));
    let (slot, body) = if out.trim().is_empty() {
        ("stderr", err.trim())
    } else {
        ("stdout", out.trim())
    };
    match serde_json::from_str::<Value>(body) {
        Ok(v) => {
            seen.note(label, slot, shape(&v));
            v
        }
        Err(_) => {
            seen.note(label, &format!("{slot}_text"), json!("string"));
            Value::Null
        }
    }
}

/// `cli_probe` for agent `actor` (run `run`): the command line of an agent session.
fn agent_cli_probe(
    seen: &mut Seen,
    dir: &Path,
    env: &[(String, String)],
    (actor, run): (&str, &str),
    label: &str,
    args: &[&str],
) -> Value {
    let mut a = vec!["--json"];
    a.extend_from_slice(args);
    let mut cmd = rdy_qa::fixtures::rdy_command();
    cmd.args(["--no-daemon", "--project"])
        .arg(dir)
        .args(&a)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .env("RDY_ACTOR", actor)
        .env("RDY_RUN", run)
        .current_dir(dir);
    let o = output_within(&mut cmd, Duration::from_secs(120)).expect("run rdy");
    let code = o.status.code().unwrap_or(-1);
    seen.add_to_set(label, "exits", json!(code));
    let (out, err) = (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    );
    let (slot, body) = if out.trim().is_empty() {
        ("stderr", err.trim())
    } else {
        ("stdout", out.trim())
    };
    match serde_json::from_str::<Value>(body) {
        Ok(v) => {
            seen.note(label, slot, shape(&v));
            v
        }
        Err(_) => {
            seen.note(label, &format!("{slot}_text"), json!("string"));
            Value::Null
        }
    }
}

/// ck9 (D-JQD5X): the approval loop of a check, through the command line. An agent's typo edit
/// of claim A is proposed; the agent runs a check and asks for an independent one; a reviewer
/// answers the request with a concern and the author answers its own run with a pass; the list
/// shows both verdicts, the person's card carries them with the acceptance option, and the
/// person accepts the concern as blocking. The card and the queue merge into the `pending` shape
/// (the verdict rows, the acceptance option and the held version are additions); the other replies
/// have labels of their own. One process holds the project at a time: each MCP session ends before the
/// next command.
fn check_loop(seen: &mut Seen, dir: &Path, env: &[(String, String)], a: &BlockId) {
    use rdy_qa::tensions::{ag, j_typo, put_j, upd};
    let author = ("agent:chk9", "chk9");
    let (pref, version) = {
        let mut r = rdy_engine::Rdy::open(dir).expect("open the probe project");
        put_j(&mut r, "chk9", upd(a, "A holds, now at length!"), j_typo());
        let p = r
            .propose(&ag("chk9"), "chk9", "Typo in A", Some("Fixes a typo in A."))
            .expect("propose the typo edit");
        assert!(p.ready, "the typo edit is ready: {:#?}", p.issues);
        r.close().expect("close");
        (p.r#ref, p.id)
    };
    let cli = |seen: &mut Seen, who, label: &str, args: &[&str]| {
        agent_cli_probe(seen, dir, env, who, label, args)
    };
    cli(seen, author, "review checks", &["review", "checks"]);
    let run = cli(
        seen,
        author,
        "review run",
        &["review", "run", "meaning_preservation", &pref],
    );
    assert!(run["request"].is_string(), "the author's run: {run}");
    let asked = cli(
        seen,
        author,
        "review request",
        &[
            "review",
            "request",
            "meaning_preservation",
            &pref,
            "--reason",
            "Does the edit keep the meaning?",
        ],
    );
    assert!(
        asked["request"].is_string(),
        "the independent request: {asked}"
    );
    // the reviewer claims the independent request and answers it with a concern
    let session =
        |actor: &str, run: &str, role: &str| json!({"actor": actor, "run": run, "role": role});
    let mut rv = isolated_mcp(dir);
    rv.call("rdy_session", session("agent:rev9", "rev9", "reviewer"))
        .ok();
    let next = rv
        .call("rdy_review_next", json!({"kind": "meaning_preservation"}))
        .ok();
    assert_eq!(next["request"], asked["request"], "{next}");
    rv.call(
        "rdy_review_submit",
        json!({"request": next["request"], "case_hash": next["case_hash"], "verdict": "concern",
               "citations": [{"block": a.to_string(), "note": "the text moved"}],
               "reason": "The edit changes more than a typo."}),
    )
    .ok();
    drop(rv);
    // the author answers its own run with a pass
    let mut w = isolated_mcp(dir);
    w.call("rdy_session", session("agent:chk9", "chk9", "writer"))
        .ok();
    w.call(
        "rdy_review_submit",
        json!({"request": run["request"], "case_hash": run["case_hash"], "verdict": "pass"}),
    )
    .ok();
    drop(w);
    cli(seen, author, "review list", &["review", "list"]);
    // the person's card carries both verdicts and an acceptance option
    let queue = cli_probe(seen, dir, env, "pending", &["pending"]);
    let card = queue["items"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|i| i["ref"] == pref.as_str() && i["kind"] == "approve")
        })
        .cloned()
        .expect("the version's approve card");
    let accept = card["check_verdicts"]
        .as_array()
        .and_then(|rows| rows.iter().find(|r| r["verdict"] == "concern"))
        .map(|r| format!("accept_verdict:{}:{version}", r["review"].as_str().unwrap()))
        .expect("the concern is on the card");
    assert!(
        card["options"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["id"] == accept.as_str()),
        "{card}"
    );
    // the person accepts it as blocking; every lander then refuses the version
    let accepted = cli_probe(
        seen,
        dir,
        env,
        "answer accept_verdict",
        &[
            "answer",
            &pref,
            &accept,
            "--card",
            card["card_hash"].as_str().unwrap(),
        ],
    );
    assert_eq!(accepted["act"], "accept_verdict", "{accepted}");
    let refused = cli_probe(seen, dir, env, "approve held", &["approve", &pref]);
    assert_eq!(refused["code"], "E_PROPOSAL_NOT_READY", "{refused}");
    let held = cli_probe(seen, dir, env, "pending", &["pending"]);
    assert!(
        held["not_ready"]
            .as_array()
            .is_some_and(|n| n.iter().any(|n| n["ref"] == pref.as_str())),
        "{held}"
    );
}

// ---- cli ----

/// The commands the runtime probes do not run, by path (a top-level name stands for the command
/// and everything under it), each with the reason. Every other command of the `cli.tree` is
/// probed (`ok14_probes_account_for_every_command`).
const CLI_NOT_CAPTURED: &[(&str, &str)] = &[
    (
        "add",
        "working copy: the working_copy row records its replies",
    ),
    (
        "adopt-upstream",
        "needs a delivered cited decision and its local copy; cli_repo_links pins its replies",
    ),
    (
        "alt",
        "needs two open views and a question; its MCP twin is listed too",
    ),
    ("auth", "signs in to a hosted service"),
    ("check", "checks a file; the config row records its refusal"),
    (
        "checkout",
        "working copy: the working_copy row records its replies",
    ),
    (
        "commit",
        "working copy: the working_copy row records its replies",
    ),
    (
        "dispute",
        "a person's act on a landing; cli_dispute pins its replies and lines",
    ),
    ("dump", "writes a file; the dump_load row covers the bytes"),
    (
        "edit",
        "working copy: the working_copy row records its replies",
    ),
    (
        "import",
        "reads a directory of YAML; the working copy and sync rows cover the formats",
    ),
    ("init", "makes a project; every probe starts from one"),
    ("intent renew", "the same reply as post"),
    ("key bind", "changes the signing key"),
    ("key retire", "changes the signing key"),
    ("key revoke", "changes the signing key"),
    ("keys", "assigns keys to people"),
    (
        "land",
        "needs an authority policy that accepts the version; gate_policy_land pins its replies",
    ),
    (
        "load",
        "replaces a project from a dump; the dump_load row covers it",
    ),
    ("mcp", "starts the MCP server; the mcp row covers it"),
    ("plan confirm", "needs an open plan item"),
    ("new finding", "needs a finding pack"),
    (
        "new repo-link",
        "writes a repo_link block; cli_repo_links pins its replies",
    ),
    (
        "new instruction",
        "writes an instruction; cli_instructions pins its replies",
    ),
    ("new profile", "needs a publication profile"),
    ("new source", "needs a source file"),
    ("plan defer", "needs an open plan item"),
    ("plan dismiss", "needs an open plan item"),
    ("plan done", "needs an open plan item"),
    (
        "policy",
        "writes a decision and a policy block and proposes them; mcp_policy_init pins its replies",
    ),
    (
        "publication baseline",
        "makes a baseline of a tagged publication; cli_sync_baseline pins its replies",
    ),
    ("publish", "uploads a site to a host"),
    ("pull", "pulls from a hub; cli_sync pins its replies"),
    ("push", "pushes to a hub; cli_sync pins its replies"),
    (
        "reaffirm",
        "needs a suspect decision; the write op of the same name is an MCP write",
    ),
    ("redact", "destroys content; no dry run is probed"),
    (
        "reindex",
        "rebuilds derived state; the derived_identities row covers it",
    ),
    ("remote add", "edits the remotes of the project"),
    ("remote rm", "edits the remotes of the project"),
    ("remote set-mode", "edits the remotes of the project"),
    (
        "render",
        "writes a site to a directory; the site_urls row covers its routes",
    ),
    ("render-stream", "renders a stream file"),
    ("repin", "needs a pinned reference to move"),
    ("serve", "starts a daemon"),
    ("sign", "needs a signing key"),
    ("site", "starts or reads the live site"),
    ("stream", "checks a stream file; the sync row covers it"),
    (
        "update",
        "working copy: the working_copy row records its replies",
    ),
    ("view compare", "the same reply as the MCP compare"),
    ("view exclude", "needs an included change"),
    ("view fork", "the same reply as new"),
    ("view include", "needs another view's change"),
    ("view own", "changes who owns a view"),
    ("view replay", "needs excluded changes"),
    ("view resolve", "needs a view with a conflict"),
    (
        "worktree",
        "working copy: the working_copy row records its replies",
    ),
];

/// relc4: a project for the publication check probes. The public profile `plan` selects four
/// docs: `guide` (shown prose and one planned note), the planned doc `ghost` with one prose, the
/// empty planned doc `nothing`, and `late`. The public profile `quiet` selects `calm`, which
/// hides nothing. `v1.0.0` is tagged; a later landing plans one more note in `guide` and marks
/// `late` planned, so `plan` hides more than at the tag. Closed again.
fn publication_project() -> tempfile::TempDir {
    use rdy_qa::fixtures::{approver, land, write};
    let (dir, mut r) = project();
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$admin", "fields": {"name": "admin", "title": "Admin", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$guide", "fields": {"name": "guide", "title": "Guide", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$ghost", "fields": {"name": "ghost", "title": "Ghost", "doc_type": "page", "planned": true}},
            {"op": "create", "type": "doc", "id": "$nothing", "fields": {"name": "nothing", "title": "Nothing", "doc_type": "page", "planned": true}},
            {"op": "create", "type": "doc", "id": "$late", "fields": {"name": "late", "title": "Late", "doc_type": "page"}},
            {"op": "create", "type": "doc", "id": "$calm", "fields": {"name": "calm", "title": "Calm", "doc_type": "page"}}
        ]),
    )
    .expect("the documents");
    let id = |k: &str| w.created[k].clone();
    let (admin, guide, ghost, nothing, late, calm) = (
        id("$admin"),
        id("$guide"),
        id("$ghost"),
        id("$nothing"),
        id("$late"),
        id("$calm"),
    );
    // rfr2 (D-TBDA1): figures whose images the comparison sees added, changed and removed, light
    // and dark: a dark image's row names its variant, a light image's row has none
    let blob = |r: &mut rdy_engine::Rdy, tail: &[u8]| {
        let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
        b.extend_from_slice(tail);
        r.store_mut().put_blob(&b).expect("the image").to_string()
    };
    let (light_a, light_a2, dark_a) = (
        blob(&mut r, b"a"),
        blob(&mut r, b"a2"),
        blob(&mut r, b"a dark"),
    );
    let (light_c, dark_c) = (blob(&mut r, b"c"), blob(&mut r, b"c dark"));
    let (light_d, dark_d, dark_d2) = (
        blob(&mut r, b"d"),
        blob(&mut r, b"d dark"),
        blob(&mut r, b"d dark 2"),
    );
    let (light_e, light_f) = (blob(&mut r, b"e"), blob(&mut r, b"f"));
    let figures = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "figure", "id": "$fa", "parent": guide, "fields": {
                "blob": light_a, "media_type": "image/png", "alt": "Figure A"}},
            {"op": "create", "type": "figure", "id": "$fc", "parent": guide, "fields": {
                "blob": light_c, "media_type": "image/png",
                "dark_blob": dark_c, "dark_media_type": "image/png", "alt": "Figure C"}},
            {"op": "create", "type": "figure", "id": "$fd", "parent": guide, "fields": {
                "blob": light_d, "media_type": "image/png",
                "dark_blob": dark_d, "dark_media_type": "image/png", "alt": "Figure D"}},
            {"op": "create", "type": "figure", "id": "$ff", "parent": guide, "fields": {
                "blob": light_f, "media_type": "image/png", "alt": "Figure F"}}
        ]),
    )
    .expect("the figures");
    let (fig_a, fig_c, fig_d, fig_f) = (
        figures.created["$fa"].clone(),
        figures.created["$fc"].clone(),
        figures.created["$fd"].clone(),
        figures.created["$ff"].clone(),
    );
    write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "prose", "parent": guide, "body": "Shown words."},
            {"op": "create", "type": "note", "parent": guide, "body": "Planned note.", "fields": {"planned": true}},
            {"op": "create", "type": "prose", "parent": ghost, "body": "Ghost words."},
            {"op": "create", "type": "prose", "parent": late, "body": "Late words."},
            {"op": "create", "type": "prose", "parent": calm, "body": "Calm words."},
            {"op": "create", "type": "publication_profile", "parent": admin,
             "fields": {"key": "plan", "title": "Plan", "audience": "public", "select": [guide, ghost, nothing, late]}},
            {"op": "create", "type": "publication_profile", "parent": admin,
             "fields": {"key": "quiet", "title": "Quiet", "audience": "public", "select": [calm]}}
        ]),
    )
    .expect("the profiles");
    land(&mut r, "work").expect("the first landing");
    r.tag(&approver(), "v1.0.0", None, None).expect("the tag");
    write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "note", "parent": guide, "body": "Second planned note.", "fields": {"planned": true}},
            {"op": "update", "id": late, "fields": {"planned": true}},
            {"op": "update", "id": fig_a, "fields": {"blob": light_a2, "dark_blob": dark_a, "dark_media_type": "image/png"}},
            {"op": "update", "id": fig_c, "unset": ["dark_blob", "dark_media_type"]},
            {"op": "update", "id": fig_d, "fields": {"dark_blob": dark_d2}},
            {"op": "create", "type": "figure", "parent": guide, "fields": {
                "blob": light_e, "media_type": "image/png", "alt": "Figure E"}},
            {"op": "delete", "id": fig_f}
        ]),
    )
    .expect("the second change");
    land(&mut r, "work").expect("the second landing");
    r.close().expect("close");
    dir
}

/// The publication check over the command line: a first publication and a comparison, each for
/// a profile that hides planned blocks and for one that hides none, so a hidden list is seen
/// both empty and with rows.
fn cli_publication_probes(seen: &mut Seen, env: &[(String, String)]) {
    let dir = publication_project();
    for profile in ["plan", "quiet"] {
        cli_probe(
            seen,
            dir.path(),
            env,
            "publication check first",
            &["publication", "check", "--profile", profile],
        );
        cli_probe(
            seen,
            dir.path(),
            env,
            "publication check against",
            &[
                "publication",
                "check",
                "--profile",
                profile,
                "--against",
                "tag:v1.0.0",
            ],
        );
    }
}

/// drv6 (D-RDH1C, D-MCH70): the publication check over the command line on a project whose
/// review fills every list (`rdy_qa::disclosure_review`): a first check and a comparison under
/// one label, so the label's shape holds `included` and `disclosure` both populated. The old
/// probes keep their inputs.
fn cli_review_probes(seen: &mut Seen, env: &[(String, String)]) {
    let dir = rdy_qa::disclosure_review::review_project();
    let profile = rdy_qa::disclosure_review::PROFILE;
    cli_probe(
        seen,
        dir.path(),
        env,
        "publication check review rows",
        &["publication", "check", "--profile", profile],
    );
    cli_probe(
        seen,
        dir.path(),
        env,
        "publication check review rows",
        &[
            "publication",
            "check",
            "--profile",
            profile,
            "--against",
            rdy_qa::disclosure_review::V1,
        ],
    );
}

/// rpl34: a citing project that holds every state `rdy links` reports: the live link `core` with
/// two deliveries (its adopted cited claim, its pins, a changed cited claim), the revoked link
/// `old`, and, after both links leave canon, the delivered repo that no live link names. It is
/// the world of the foreign-copy fixtures, built through the engine and then changed through
/// the writer lane: the first copy of the project keeps `core`, the second drops both links.
/// The reads need no daemon.
fn links_project(keep_links: bool) -> (rdy_qa::foreign_fixture::ForeignWorld, PathBuf) {
    let world = rdy_qa::foreign_fixture::build();
    let root = world.citing_root.clone();
    if !keep_links {
        let mut r = rdy_engine::Rdy::open(&root).expect("open the citing project");
        rdy_qa::fixtures::write(
            &mut r,
            "unlink",
            json!([
                {"op": "delete", "id": world.live.to_string()},
                {"op": "delete", "id": world.revoked.to_string()}
            ]),
        )
        .expect("drop both links");
        rdy_qa::fixtures::land(&mut r, "unlink").expect("land it");
        r.close().expect("close");
    }
    (world, root)
}

/// The repo-link commands over the command line: the list with and without delivered links, one
/// link's delivery, and the pins to cited content.
fn cli_links_probes(seen: &mut Seen, env: &[(String, String)]) {
    for keep in [true, false] {
        let (_world, dir) = links_project(keep);
        cli_probe(seen, &dir, env, "links", &["links"]);
        if keep {
            cli_probe(seen, &dir, env, "links show", &["links", "show", "core"]);
        }
        cli_probe(seen, &dir, env, "links refs", &["links", "refs"]);
    }
}

/// m4a3: the world of the `rdy hook` probes (C29): a project with a landed decision and the
/// linked code repo `app`, whose local checkout anchors `src/anchored.rs` to the decision and
/// leaves `src/plain.rs` unanchored. Every run is direct, so no daemon holds the store, and
/// reads no Git configuration of the machine. Every process gets the long hook deadline of the
/// end-to-end hook tests: a host run is a worker and several Git processes, and on a loaded
/// machine (a hosted Windows runner) the product's 2 s ran out, so a probe that warns about a
/// path gave the `deadline` warning instead and the shapes changed. No probe here is about the
/// deadline.
struct HookWorld {
    w: rdy_qa::instructions::World,
    project: rdy_qa::instructions::Dir,
    /// The canonical root of the project.
    root: PathBuf,
    app: rdy_qa::git_repo::GitRepo,
    /// The empty global Git configuration.
    global: PathBuf,
    decision: String,
    tmp: tempfile::TempDir,
}

impl HookWorld {
    fn new() -> HookWorld {
        let w = rdy_qa::instructions::World::new().with_long_hook_deadline();
        let project = w.project();
        let root = std::fs::canonicalize(project.path()).expect("the project root");
        let decision = hook_decision(&root);
        let tmp = rdy_qa::daemon::short_tempdir();
        let base = std::fs::canonicalize(tmp.path()).expect("the temporary root");
        // Not under the canonical `base`: on Windows that is a `\\?\` path, which Git cannot open.
        let global = tmp.path().join("no-global");
        std::fs::write(&global, "").expect("the empty global configuration");
        let app = rdy_qa::git_repo::GitRepo::at(&base.join("app"));
        app.write("src/plain.rs", "fn plain() {}\n");
        app.commit("feat: plain");
        app.write("src/anchored.rs", "fn anchored() {}\n");
        app.commit(&format!("feat: anchored\n\nImplements: {decision}"));
        let checkout = app.path().to_string_lossy().into_owned();
        rdy_qa::git_repo::link_repos(&root, &[("app", &checkout)]);
        HookWorld {
            w,
            project,
            root,
            app,
            global,
            decision,
            tmp,
        }
    }

    /// `rdy --project <project> --json <args>` in `cwd` with `stdin`: its exit value, stdout and
    /// stderr.
    fn run(&self, cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> (i32, String, String) {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let mut cmd = self.w.command(self.project.path(), &all);
        cmd.current_dir(cwd)
            .env("RDY_NO_DAEMON", "1")
            .env_remove("RDY_ACTOR")
            .env_remove("RDY_RUN")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_COMMON_DIR")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", &self.global);
        let o = rdy_qa::fixtures::output_within_stdin(&mut cmd, stdin, Duration::from_secs(120))
            .expect("run rdy");
        (
            o.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&o.stdout).into_owned(),
            String::from_utf8_lossy(&o.stderr).into_owned(),
        )
    }

    /// [`HookWorld::run`], noted under `label`.
    fn probe(
        &self,
        seen: &mut Seen,
        cwd: &Path,
        label: &str,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Value {
        let (code, out, err) = self.run(cwd, args, stdin);
        note_cli(seen, label, code, &out, &err)
    }

    /// A file named `name` in the temporary root holding `text`; its path.
    fn file(&self, name: &str, text: &str) -> PathBuf {
        let p = std::fs::canonicalize(self.tmp.path())
            .expect("the temporary root")
            .join(name);
        std::fs::write(&p, text).expect("write the file");
        p
    }
}

/// Lands a doc `spec` with one section holding one decision in the project at `dir`; returns
/// the decision's id.
fn hook_decision(dir: &Path) -> String {
    use rdy_qa::fixtures::{land, write, writer};
    let mut r = rdy_engine::Rdy::open(dir).expect("open the project");
    let w = write(
        &mut r,
        "work",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}}
        ]),
    )
    .expect("seed the doc");
    let d = r
        .decide(
            &writer(),
            "work",
            rdy_engine::DecisionInput {
                parent: w.created["$s"].clone(),
                statement: "Anchored code cites its decision".into(),
                ..Default::default()
            },
        )
        .expect("decide");
    let decision = d.created["$decision"].clone();
    land(&mut r, "work").expect("land the seed");
    r.close().expect("close");
    decision
}

/// m4a3: `rdy hook` and setup's hook options over the command line, each with populated
/// warnings and skipped files: checks that warn, pass and cannot finish, a refused form, installs
/// and removes that write, keep, remove and skip a file, the two host entry points, and setup
/// with both options and with a repo that is not linked.
/// A Markdown source for the import probes: two docs that link, a raw HTML line (an `unmapped`
/// row with a line) and a picture (a reported file, line 0).
fn write_markdown_source(root: &Path) {
    for (rel, text) in [
        ("a.md", "# Alpha\n\nSee [beta](sub/b.md).\n\n<b>html</b>\n"),
        ("sub/b.md", "# Beta\n\nText.\n"),
        ("pics/one.png", "png"),
    ] {
        let path = root.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent")).expect("a directory");
        std::fs::write(path, text).expect("a source file");
    }
}

/// m4bc5: `rdy import --md`, a preview, the import it describes and the refusal of a flag
/// without `--md`, in a project of their own so no other probe meets the view they make.
fn cli_markdown_probes(seen: &mut Seen, env: &[(String, String)]) {
    let (dir, project) = project();
    drop(project);
    let md = tempfile::tempdir().expect("a Markdown source");
    write_markdown_source(md.path());
    let md_dir = md.path().to_string_lossy().into_owned();
    let preview = cli_probe(
        seen,
        dir.path(),
        env,
        "import md preview",
        &["import", &md_dir, "--view", "mdv", "--md", "--dry-run"],
    );
    let digest = preview["source_digest"]
        .as_str()
        .expect("the preview has a digest")
        .to_string();
    cli_probe(
        seen,
        dir.path(),
        env,
        "import md",
        &[
            "import",
            &md_dir,
            "--view",
            "mdv",
            "--md",
            "--expected-source",
            &digest,
        ],
    );
    cli_probe(
        seen,
        dir.path(),
        env,
        "import md without flag",
        &["import", &md_dir, "--view", "mdv", "--dry-run"],
    );
}

/// rfr3 (D-ESHXM, D-6PR3Y): a project whose one-doc profile `onep` exports as one Markdown file
/// with an image and warnings: doc `Guide` holds a figure and refs into its collapsed section,
/// and doc `Other` makes the full source hold two docs.
fn write_export_project(dir: &Path) {
    use rdy_qa::fixtures::{land, write};
    let mut r = rdy_engine::Rdy::open(dir).expect("open the export project");
    let blob = r
        .store_mut()
        .put_blob(b"\x89PNG\r\n\x1a\nexport probe image")
        .expect("a blob");
    let w = write(
        &mut r,
        "w1",
        json!([
            {"op": "create", "type": "doc", "id": "$g", "fields": {"name": "guide", "title": "Guide", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$fold", "parent": "$g", "fields": {"title": "Folded", "collapsed": true}},
            {"op": "create", "type": "prose", "id": "$hid", "parent": "$fold", "body": "Folded words."},
            {"op": "create", "type": "section", "id": "$s", "parent": "$g", "fields": {"title": "Use"}},
            {"op": "create", "type": "prose", "parent": "$s", "body": "See {{$hid|the fold}} and {{$s}}.\n\n1. Step\n\n   ```sh\n   rdy init\n   ```"},
            {"op": "create", "type": "figure", "parent": "$s", "fields": {"blob": blob.to_string(), "media_type": "image/png", "alt": "A picture"}},
            {"op": "create", "type": "doc", "id": "$o", "fields": {"name": "other", "title": "Other", "doc_type": "page"}},
            {"op": "create", "type": "prose", "parent": "$o", "body": "Other words."}
        ]),
    )
    .expect("write the export project");
    land(&mut r, "w1").expect("land the export project");
    write(
        &mut r,
        "w2",
        json!([{"op": "create", "type": "publication_profile", "parent": w.created["$o"],
            "fields": {"key": "onep", "title": "One", "audience": "org", "select": [w.created["$g"]]}}]),
    )
    .expect("write the profile");
    land(&mut r, "w2").expect("land the profile");
    r.close().expect("close the export project");
}

/// rfr3: `rdy export --layout single`: its result (an image and warnings) and a refusal (the full
/// source holds two docs), noted under one label; and a tree export's result.
fn cli_export_probes(seen: &mut Seen, env: &[(String, String)]) {
    let (dir, project) = project();
    drop(project);
    write_export_project(dir.path());
    let out = tempfile::tempdir().expect("an output folder");
    let at = |n: &str| out.path().join(n).to_string_lossy().into_owned();
    let (one, two, tree) = (at("one.md"), at("two.md"), at("tree"));
    let v = cli_probe(
        seen,
        dir.path(),
        env,
        "export single",
        &[
            "export",
            "--out",
            &one,
            "--format",
            "md",
            "--layout",
            "single",
            "--profile",
            "onep",
            "--assets",
            "img",
        ],
    );
    assert!(
        v["assets"] == json!(1) && v["warnings"].as_array().is_some_and(|w| !w.is_empty()),
        "the single file's result is populated: {v}"
    );
    let v = cli_probe(
        seen,
        dir.path(),
        env,
        "export single",
        &[
            "export", "--out", &two, "--format", "md", "--layout", "single",
        ],
    );
    assert_eq!(v["code"], "E_BAD_INPUT", "{v}");
    let v = cli_probe(
        seen,
        dir.path(),
        env,
        "export",
        &["export", "--out", &tree, "--format", "md"],
    );
    assert!(v["docs"].as_u64().is_some_and(|n| n > 1), "{v}");
}

/// hfp5 (D-99CWC, D-HX6BX): `rdy clone --fork --at TAG` of a project with two tagged landings,
/// once with no daemon and once through its daemon, noted under one label. Each reply is the
/// load's summary of the fork: the new repo id and `forked_from` with the tag and its landing.
/// The fork holds the first version only, so its `chain` and `stopped_at` stay as a load with
/// no dump file leaves them.
fn cli_clone_probes(seen: &mut Seen, env: &[(String, String)]) {
    use super::release_hub_forks_contract::populate_tagged;
    let check = |v: &Value, v1: &rdy_model::Hash| {
        assert_eq!(v["fork"], true, "{v}");
        assert_eq!(v["forked_from"]["tag"], "v1.0.0", "{v}");
        assert_eq!(v["forked_from"]["landing"], v1.to_string(), "{v}");
        assert_ne!(v["repo_id"], v["forked_from"]["repo_id"], "{v}");
        assert_eq!((&v["tags"], &v["landings"]), (&json!(1), &json!(1)), "{v}");
        assert!(
            v.get("origin").is_none() && v.get("warnings").is_none(),
            "{v}"
        );
    };
    // no daemon
    let (dir, mut project) = project();
    let (v1, _) = populate_tagged(&mut project);
    project.close().expect("close the source");
    let out = tempfile::tempdir().expect("an output folder");
    let to = out.path().join("direct").to_string_lossy().into_owned();
    let from = dir.path().to_string_lossy().into_owned();
    let v = cli_probe(
        seen,
        dir.path(),
        env,
        "clone at",
        &["clone", &from, &to, "--fork", "--at", "v1.0.0"],
    );
    check(&v, &v1);
    // through the daemon of a served project
    let s = rdy_qa::daemon::Served::new();
    let mut project = rdy_engine::Rdy::open(s.dir.path()).expect("open the served project");
    let (v1, _) = populate_tagged(&mut project);
    project.close().expect("close the served project");
    let scratch = rdy_qa::daemon::short_tempdir();
    let to = scratch
        .path()
        .join("through")
        .to_string_lossy()
        .into_owned();
    let from = s.dir.path().to_string_lossy().into_owned();
    let served_env = s.env_pairs();
    let mut cmd = rdy_qa::daemon::human_command(
        scratch.path(),
        &served_env,
        &["--json", "clone", &from, &to, "--fork", "--at", "v1.0.0"],
    );
    let o = output_within(&mut cmd, Duration::from_secs(120)).expect("run rdy");
    let v = note_cli(
        seen,
        "clone at",
        o.status.code().unwrap_or(-1),
        &String::from_utf8_lossy(&o.stdout),
        &String::from_utf8_lossy(&o.stderr),
    );
    check(&v, &v1);
    assert!(s.daemon_pid().is_some(), "the fork went through the daemon");
    s.stop();
}

/// hpt5 (D-G4PZX): `rdy view replay --from PROJECT` of a landing of a source project, as the
/// person, with no daemon and no `--brief`: the session briefs the target itself. The reply is
/// a replay's, with the one new change that stands for the source change; `view show` then
/// names the source of the new change.
fn cli_port_probes(seen: &mut Seen, env: &[(String, String)]) {
    let w = super::release_hub_ports_contract::port_world();
    let (code, _, err) = rdy_in(&w.target, env, &["--json", "view", "new", "mine"]);
    assert_eq!(code, 0, "{err}");
    let from = w.project.to_string_lossy().into_owned();
    let landing = w.landing.to_string();
    let v = cli_probe(
        seen,
        &w.target,
        env,
        "view replay port",
        &["view", "replay", "mine", "--from", &from, &landing],
    );
    assert_eq!(v["changes"], 1, "{v}");
    assert_eq!(v["replayed"][0]["source"], w.change.to_string(), "{v}");
    let shown = cli_probe(
        seen,
        &w.target,
        env,
        "view show port",
        &["view", "show", "mine"],
    );
    assert_eq!(
        shown["changes"][0]["ported_from"]["change"],
        w.change.to_string(),
        "{shown}"
    );
}

fn cli_hook_probes(seen: &mut Seen) {
    let h = HookWorld::new();
    let root = h.root.clone();
    let app = h.app.path().to_path_buf();
    let checkout = app.to_string_lossy().into_owned();
    let head = h.app.run(&["rev-parse", "HEAD"]);
    let (code, _, err) = h.run(&root, &["checkout"], None);
    assert_eq!(code, 0, "rdy checkout: {err}");
    let doc = root.join("spec.yaml");
    assert!(doc.is_file(), "the checkout wrote the doc");
    let doc_text = doc.to_string_lossy().into_owned();

    // checks: a warned code check, a cited one, one at a HEAD the checkout no longer has, a
    // warned edit check, and a refused form
    let message = "feat: change\n";
    let cited = format!("feat: change\n\nImplements: {}\n", h.decision);
    let inputs = [
        (
            "code",
            json!({"repo": "app", "checkout": checkout, "head": head,
                   "paths": ["src/anchored.rs", "src/plain.rs"], "message": message}),
        ),
        (
            "code",
            json!({"repo": "app", "checkout": checkout, "head": head,
                   "paths": ["src/anchored.rs"], "message": cited}),
        ),
        (
            "code",
            json!({"repo": "app", "checkout": checkout, "head": "0".repeat(40),
                   "paths": ["src/anchored.rs"], "message": message}),
        ),
        ("edit", json!({"paths": [doc_text]})),
        ("edit", json!({"pathz": [doc_text]})),
    ];
    for (i, (kind, input)) in inputs.iter().enumerate() {
        let file = h.file(&format!("check {i}.json"), &input.to_string());
        let file = file.to_string_lossy().into_owned();
        h.probe(
            seen,
            &root,
            "hook check",
            &["hook", "check", "--kind", kind, "--input", &file],
            None,
        );
    }

    // installs and removes: written, kept and removed, then skipped beside a person's own hook
    // and a settings file that is not JSON
    let code_hook = ["--kind", "code", "--repo", "app"];
    let edit_hook = ["--kind", "edit", "--harness", "claude-code"];
    for target in [&code_hook, &edit_hook] {
        for op in ["install", "install", "remove"] {
            let mut args = vec!["hook", op];
            args.extend_from_slice(target);
            h.probe(seen, &root, &format!("hook {op}"), &args, None);
        }
    }
    let own = app.join(".git").join("hooks").join("commit-msg");
    std::fs::create_dir_all(own.parent().unwrap()).expect("the hooks folder");
    std::fs::write(&own, "#!/bin/sh\nexit 0\n").expect("the person's own hook");
    let settings = root.join(".claude").join("settings.local.json");
    std::fs::create_dir_all(settings.parent().unwrap()).expect("the settings folder");
    std::fs::write(&settings, "not json").expect("a settings file that is not JSON");
    for target in [&code_hook, &edit_hook] {
        for op in ["install", "remove"] {
            let mut args = vec!["hook", op];
            args.extend_from_slice(target);
            let v = h.probe(seen, &root, &format!("hook {op}"), &args, None);
            assert_eq!(v["warnings"][0]["code"], "W_HOOK_CONFLICT", "{v}");
        }
    }
    std::fs::remove_file(&own).expect("drop the person's hook");
    std::fs::remove_file(&settings).expect("drop the settings file");

    // the code host: a staged anchored change without and with a citation, and a message file
    // it cannot read
    h.app.write("src/anchored.rs", "fn anchored() { 1; }\n");
    h.app.run(&["add", "src/anchored.rs"]);
    for (name, text) in [
        ("plain message", message),
        ("cited message", cited.as_str()),
    ] {
        let file = h.file(name, text);
        let file = file.to_string_lossy().into_owned();
        h.probe(
            seen,
            &app,
            "hook run-code",
            &["hook", "run-code", "--repo", "app", "--message-file", &file],
            None,
        );
    }
    let missing = h.tmp.path().join("no such message");
    let missing = missing.to_string_lossy().into_owned();
    h.probe(
        seen,
        &app,
        "hook run-code",
        &[
            "hook",
            "run-code",
            "--repo",
            "app",
            "--message-file",
            &missing,
        ],
        None,
    );
    h.app.run(&["reset", "-q", "--hard"]);

    // the edit host: an edit of the checked-out doc, and an event that is no edit result
    let events = [
        json!({"hook_event_name": "PostToolUse", "tool_name": "Edit",
               "tool_input": {"file_path": doc_text, "old_string": "a", "new_string": "b"},
               "tool_response": {"filePath": doc_text, "success": true}}),
        json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
               "tool_input": {"command": "true"}}),
    ];
    for event in &events {
        let v = h.probe(
            seen,
            &root,
            "hook run-edit",
            &["hook", "run-edit", "--harness", "claude-code"],
            Some(event.to_string().as_bytes()),
        );
        assert!(
            v["hookSpecificOutput"]["additionalContext"].is_string(),
            "{v}"
        );
    }

    // the rules host: the start of a harness session, answered with no daemon
    let start = json!({"hook_event_name": "SessionStart", "source": "startup",
                       "session_id": "contract-probe"});
    let v = h.probe(
        seen,
        &root,
        "hook run-rules",
        &["hook", "run-rules", "--harness", "claude-code"],
        Some(start.to_string().as_bytes()),
    );
    assert!(
        v["hookSpecificOutput"]["additionalContext"].is_string(),
        "{v}"
    );

    // setup: both hooks installed after the stub, then a code hook for a repo that is not linked
    let v = h.probe(
        seen,
        &root,
        "setup hooks",
        &["setup", "--code-hook", "app", "--edit-hook", "claude-code"],
        None,
    );
    assert_eq!(v["hooks"][1]["files"][0]["result"], "written", "{v}");
    let v = h.probe(
        seen,
        &root,
        "setup hooks",
        &["setup", "--code-hook", "nope"],
        None,
    );
    assert_eq!(
        v["hooks"][0]["warnings"][0]["code"], "W_HOOK_UNAVAILABLE",
        "{v}"
    );
}

/// D-NS20R, D-EJ93S: `rdy status` in a project whose share remote has a recorded floor: the
/// shape of its `hub_floors` rows, both words of their `known` and their text lines. The first
/// floor is an empty list from the hub, the second its rdy alone; each leaves the project's
/// features above it. The record is written as the state step of an exchange lays it out, so the
/// probe reaches no hub.
fn cli_hub_floor_probes(seen: &mut Seen, env: &[(String, String)]) {
    const LABEL: &str = "status hub floors";
    let (dir, r) = project();
    drop(r);
    let url = "https://hub.invalid/acme/docs";
    let (code, _, err) = rdy_in(
        dir.path(),
        env,
        &["remote", "add", "shared", url, "--mode", "share"],
    );
    assert_eq!(code, 0, "{err}");
    let floors = dir.path().join(".rdy/run/hub-floor");
    std::fs::create_dir_all(&floors).expect("the floor directory");
    for (rdy, core_features) in [("0.64.0", json!([])), ("0.1.0", Value::Null)] {
        let record = json!({
            "rdy": rdy, "core_features": core_features, "at": "2026-12-02T10:00:00Z", "url": url
        });
        std::fs::write(floors.join("shared.json"), record.to_string()).expect("the floor record");
        let (code, out, err) = rdy_in(dir.path(), env, &["--json", "status"]);
        assert_eq!(code, 0, "{err}");
        let status: Value = serde_json::from_str(out.trim()).expect("status JSON");
        let rows = &status["hub_floors"];
        assert!(
            rows[0]["above"][0].is_string(),
            "a feature is above: {status}"
        );
        seen.add_to_set(LABEL, "exits", json!(code));
        seen.note(LABEL, "hub_floors", shape(rows));
        seen.add_to_set(LABEL, "known", rows[0]["known"].clone());
        let (code, text, err) = rdy_in(dir.path(), env, &["status"]);
        assert_eq!(code, 0, "{err}");
        for line in text.lines().filter(|l| l.starts_with("hub ")) {
            seen.add_to_set(LABEL, "lines", json!(line));
        }
    }
}

/// The facts of the release binary: exit values and the merged JSON field sets of read, write,
/// answer and review commands run against the seeded project.
fn cli_runtime() -> Value {
    let rich = rich_project();
    let b = &rich.batch;
    let dir = rich.dir.path();
    let (cfg, env) = rdy_qa::fixtures::human_env("human:qa");
    let mut seen = Seen::default();
    let (a, c, doc, proposal) = (
        b.spec.a.to_string(),
        b.spec.c.to_string(),
        b.spec.doc.to_string(),
        b.r#ref.clone(),
    );
    let mut p = |label: &str, args: &[&str]| cli_probe(&mut seen, dir, &env, label, args);
    // reads
    for (label, args) in [
        ("status", vec!["status"]),
        ("tags", vec!["tags"]),
        ("ls", vec!["ls"]),
        ("log", vec!["log", "--limit", "3"]),
        ("tensions", vec!["tensions"]),
        ("suspects", vec!["suspects"]),
        ("pending", vec!["pending"]),
        ("coverage", vec!["coverage"]),
        ("fsck", vec!["fsck"]),
        ("compact", vec!["compact", "--dry-run"]),
        ("upgrade", vec!["upgrade"]),
        ("show", vec!["show", &a]),
        ("show", vec!["show", &doc]),
        ("impact", vec!["impact", &a]),
        ("trace", vec!["trace", &a]),
        ("search", vec!["search", "holds"]),
        ("diff", vec!["diff", "batch"]),
        ("q", vec!["q", "type = claim"]),
        ("show landing", vec!["show", "tag:v1.0.0"]),
        ("brief", vec!["brief", &a]),
        ("brief", vec!["brief", &rich.mention]),
        ("brief", vec!["brief", &rich.claim_mention]),
        ("plan", vec!["plan", "--proposal", &proposal]),
        ("config", vec!["config"]),
        ("view ls", vec!["view", "ls"]),
        ("view show", vec!["view", "show", "batch"]),
        ("key show", vec!["key", "show"]),
        ("remote list", vec!["remote", "list"]),
        ("pack check", vec!["pack", "check"]),
        ("show", vec!["show", "c-ZZZZZ"]),
        ("no-such-command", vec!["no-such-command"]),
    ] {
        p(label, &args);
    }
    // Staged query probes are additive; the released no-stage `q` probe stays untouched.
    p(
        "q staged rows",
        &["q", "type = claim | select id type path"],
    );
    p("q staged empty", &["q", "type = decision | select id"]);
    p("q staged refused", &["q", "type = claim | select nope"]);
    // the person answers the four exceptions, then approves the batch
    for _ in 0..4 {
        let queue = p("pending", &["pending"]);
        let item = queue["items"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["kind"] == "confirm"))
            .cloned()
            .expect("an exception card is pending");
        p(
            "answer",
            &[
                "answer",
                item["ref"].as_str().unwrap(),
                "confirm",
                "--card",
                item["card_hash"].as_str().unwrap(),
                "--note",
                "fine",
            ],
        );
    }
    let queue = p("pending", &["pending"]);
    let advice = queue["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["kind"] == "resolve"))
        .cloned()
        .expect("the advice card is pending");
    // the person wrote the canon side of the tension: a refusal (E_SELF_REVIEW)
    let tension = b_tension(&p("tensions", &["tensions"]));
    p(
        "resolve",
        &["resolve", &tension, "--dismiss", "checked: they agree"],
    );
    p(
        "answer",
        &[
            "answer",
            advice["ref"].as_str().unwrap(),
            "later",
            "--card",
            advice["card_hash"].as_str().unwrap(),
        ],
    );
    // RULING F1: the release pack was set after the batch was proposed, so the first approval
    // refuses with a fresh card (`E_PROPOSAL_MOVED`); the person reviews it and approves again
    let moved = p("approve", &["approve", &proposal]);
    assert_eq!(moved["code"], "E_PROPOSAL_MOVED", "{moved}");
    assert!(moved["corrected"]["card"].is_object(), "{moved}");
    p("approve", &["approve", &proposal]);
    p("tag", &["tag", "v1.1.0", "-m", "Second"]);
    p("log", &["log", "--limit", "2"]);
    // the person's own view
    p("new folder", &["new", "folder", "guides"]);
    p(
        "new doc",
        &[
            "new",
            "doc",
            "guides/intro",
            "--type",
            "page",
            "--title",
            "Intro",
        ],
    );
    p("ls", &["ls", "guides"]);
    p(
        "propose",
        &[
            "propose",
            "--title",
            "Guides",
            "--summary",
            "Adds a guides folder.",
        ],
    );
    let queue = p("pending", &["pending"]);
    if let Some(item) = queue["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["kind"] == "approve"))
    {
        p(
            "answer",
            &[
                "answer",
                item["ref"].as_str().unwrap(),
                "reject",
                "--card",
                item["card_hash"].as_str().unwrap(),
            ],
        );
    }
    p("view new", &["view", "new", "scratch"]);
    p(
        "view close",
        &["view", "close", "scratch", "--reason", "done"],
    );
    let posted = p(
        "intent post",
        &["intent", "post", "--angle", "tidy", "--blocks", &c],
    );
    p("intent list", &["intent", "list"]);
    if let Some(id) = posted["intent"]["id"].as_str() {
        p("intent withdraw", &["intent", "withdraw", id]);
    }
    p("undo", &["undo"]);
    p("inbox", &["inbox"]);
    // ain5: the instructions, with a home of its own, so no real person layer is read
    let home = tempfile::tempdir().expect("a home");
    let home_text = home.path().to_string_lossy().into_owned();
    let mut home_env = env.clone();
    home_env.push(("HOME".to_string(), home_text.clone()));
    home_env.push(("USERPROFILE".to_string(), home_text));
    cli_probe(&mut seen, dir, &home_env, "instructions", &["instructions"]);
    cli_probe(
        &mut seen,
        dir,
        &home_env,
        "instructions full",
        &["instructions", "--full"],
    );
    // agi6: setup, in a project and a home of its own, so it writes nothing the others read
    let (setup_dir, setup_project) = project();
    drop(setup_project);
    let setup_home = tempfile::tempdir().expect("a home");
    let setup_text = setup_home.path().to_string_lossy().into_owned();
    let mut setup_env = env.clone();
    setup_env.push(("HOME".to_string(), setup_text.clone()));
    setup_env.push(("USERPROFILE".to_string(), setup_text));
    cli_probe(&mut seen, setup_dir.path(), &setup_env, "setup", &["setup"]);
    // wck7 (D-ZRXY0, D-N1GG5): `rdy pack check` lists the rich pack's module rules above; a
    // pack whose module does not load is its refusal
    let (bad, bad_project) = project();
    drop(bad_project);
    rdy_qa::packs::use_pack(
        bad.path(),
        "probe",
        &format!(
            "name: probe\nversion: \"1\"\nextends: rdy-standard\nrules:\n  - name: r\n    select: type = note\n    module: {}\n    message: m\n    fix: f\n",
            wasm_fixture("imports").trim()
        ),
        "",
    );
    let refused = cli_probe(
        &mut seen,
        bad.path(),
        &env,
        "pack check",
        &["pack", "check"],
    );
    assert_eq!(refused["code"], "E_CONFIG", "{refused}");
    cli_rule_probes(&mut seen);
    cli_publication_probes(&mut seen, &env);
    cli_review_probes(&mut seen, &env);
    cli_links_probes(&mut seen, &env);
    cli_hook_probes(&mut seen);
    cli_markdown_probes(&mut seen, &env);
    cli_export_probes(&mut seen, &env);
    cli_clone_probes(&mut seen, &env);
    cli_port_probes(&mut seen, &env);
    cli_vector_probes(&mut seen, &env);
    cli_search_mode_probes(&mut seen, &env);
    cli_hub_floor_probes(&mut seen, &env);
    check_loop(&mut seen, dir, &env, &b.spec.a);
    let (code, out, _) = rdy_in(dir, &env, &["--version"]);
    let version = out.trim().replace(env!("CARGO_PKG_VERSION"), "<version>");
    drop(cfg);
    let not_captured: Map<String, Value> = CLI_NOT_CAPTURED
        .iter()
        .map(|(c, why)| ((*c).to_string(), json!(why)))
        .collect();
    json!({
        "exit_values": {"success": 0, "refusal": 1, "usage": 2},
        "version_text": {"exit": code, "text": version},
        "probes": seen.into_value(),
        "not_probed_commands": not_captured,
    })
}

/// rtc6: `rdy rule`, all four forms, as an agent relaying a person. A project rule lands, is edited
/// and is removed; a repeat of a rule is held back with its issues; refusals; under the card policy
/// the commands stop at the card and the answer form lands the rule; a person's rule goes to the
/// meta project of a world of its own, so no probe reads a real meta override.
fn cli_rule_probes(seen: &mut Seen) {
    use rdy_qa::instructions::World;
    let w = World::new();
    let meta = w.project();
    w.person(meta.path());
    let env = w.env();
    let who = ("agent:rlc", "rlc");
    let words = |session: &'static str| {
        vec![
            "--why",
            "The person asked for it.",
            "--evidence",
            "Please keep this rule.",
            "--relayed-by",
            "agent:rlc",
            "--question",
            "Shall I save this rule?",
            "--session",
            session,
        ]
    };
    let run = |seen: &mut Seen, dir: &Path, label: &str, head: &[&str], session: &'static str| {
        let mut args = head.to_vec();
        args.extend(words(session));
        agent_cli_probe(seen, dir, &env, who, label, &args)
    };
    let dir = w.project();
    let added = run(
        seen,
        dir.path(),
        "rule add",
        &[
            "rule",
            "add",
            "--scope",
            "project",
            "--text",
            "Say what you changed.",
        ],
        "chat-9",
    );
    let id = added["rule"]["id"]
        .as_str()
        .expect("the rule landed")
        .to_string();
    run(
        seen,
        dir.path(),
        "rule edit",
        &[
            "rule",
            "edit",
            &id,
            "--scope",
            "project",
            "--text",
            "Say what you changed and why.",
        ],
        "chat-10",
    );
    // a repeat of the same words is held back with its issues: no card exists for it
    run(
        seen,
        dir.path(),
        "rule add",
        &[
            "rule",
            "add",
            "--scope",
            "project",
            "--text",
            "Say what you changed and why.",
        ],
        "chat-11",
    );
    run(
        seen,
        dir.path(),
        "rule remove",
        &["rule", "remove", &id, "--scope", "project"],
        "chat-12",
    );
    // the refusals: an unknown rule and an answer to no card
    run(
        seen,
        dir.path(),
        "rule remove",
        &["rule", "remove", "ai-00000", "--scope", "project"],
        "chat-13",
    );
    agent_cli_probe(
        seen,
        dir.path(),
        &env,
        who,
        "rule answer",
        &[
            "rule",
            "answer",
            "P-23456@1",
            "approve",
            "--scope",
            "project",
            "--card",
            &"0".repeat(64),
            "--evidence",
            "Yes.",
            "--relayed-by",
            "agent:rlc",
        ],
    );
    // a person's rule, in the world's own meta project
    run(
        seen,
        dir.path(),
        "rule add person",
        &[
            "rule",
            "add",
            "--scope",
            "person",
            "--text",
            "Answer in British English.",
        ],
        "chat-14",
    );

    // the card policy: the commands stop at the card, and the answer form lands the rule
    let cdir = w.project();
    {
        let mut r = rdy_engine::Rdy::open(cdir.path()).expect("open the card project");
        land_rule_policy(
            &mut r,
            json!({"key": "authority-policy", "agent_may_accept": [], "roles": {}, "require": [],
                "owners": [], "rules_from_chat": "card"}),
        );
    }
    let card = run(
        seen,
        cdir.path(),
        "rule add card",
        &[
            "rule",
            "add",
            "--scope",
            "project",
            "--text",
            "Keep one idea per change.",
        ],
        "chat-15",
    );
    assert_eq!(card["state"], "card", "{card}");
    let answer = |seen: &mut Seen, item: &Value, option: &str, hash: &Value| {
        agent_cli_probe(
            seen,
            cdir.path(),
            &env,
            who,
            "rule answer",
            &[
                "rule",
                "answer",
                item.as_str().expect("a ref"),
                option,
                "--scope",
                "project",
                "--card",
                hash.as_str().expect("a hash"),
                "--evidence",
                "Yes, keep it.",
                "--relayed-by",
                "agent:rlc",
                "--question",
                "Shall I land this rule?",
            ],
        )
    };
    let landed = answer(seen, &card["ref"], "approve", &card["card_hash"]);
    let id = landed["rule"]["id"]
        .as_str()
        .expect("the approval landed")
        .to_string();
    // an edit stops at the card, with the confirm card that rests beside it
    let edit = run(
        seen,
        cdir.path(),
        "rule edit card",
        &[
            "rule",
            "edit",
            &id,
            "--scope",
            "project",
            "--text",
            "Keep one idea in each change.",
        ],
        "chat-16",
    );
    assert_eq!(edit["state"], "card", "{edit}");
    let confirm = edit["cards"][0].clone();
    let answered = answer(seen, &confirm["ref"], "confirm", &confirm["card_hash"]);
    assert_eq!(answered["state"], "answered", "{answered}");
    let next = answered["remaining_cards"][0].clone();
    let landed = answer(seen, &next["ref"], "approve", &next["card_hash"]);
    assert_eq!(landed["rule"]["text"], "Keep one idea in each change.");
}

/// The id of the advised semantic tension in a `tensions` reply.
fn b_tension(v: &Value) -> String {
    v["tensions"]
        .as_array()
        .and_then(|t| t.iter().find(|t| t["kind"] == "semantic"))
        .and_then(|t| t["id"].as_str())
        .expect("the advised tension is listed")
        .to_string()
}

// ---- mcp ----

/// The code, message and fix of a refused call.
fn refusal_of(reply: rdy_qa::mcp::Reply) -> Value {
    match reply {
        rdy_qa::mcp::Reply::ToolError(v) => json!({
            "code": v["code"], "message": v["message"], "fix": v["fix"],
        }),
        other => panic!("the call is refused, not {:?}", other.is_ok()),
    }
}

/// The tools whose result fields the row does not record, each with the reason. Every other tool
/// is called against the seeded project; the row pins the tool list and every parameter schema.
const MCP_NOT_CAPTURED: &[(&str, &str)] = &[
    (
        "rdy_accept",
        "takes suggestions from a write or search reply and writes links",
    ),
    ("rdy_asset", "stores a file"),
    ("rdy_auth", "signs in to a hosted service"),
    (
        "rdy_dispute",
        "a person's act on a landing; mcp_dispute pins its replies",
    ),
    (
        "rdy_dump",
        "writes a file; the dump_load row covers the bytes",
    ),
    ("rdy_key_bind", "changes the signing key"),
    ("rdy_key_retire", "changes the signing key"),
    ("rdy_key_revoke", "changes the signing key"),
    (
        "rdy_land",
        "needs an authority policy that accepts the version; gate_policy_land pins its replies",
    ),
    (
        "rdy_load",
        "replaces a project from a dump; the dump_load row covers it",
    ),
    (
        "rdy_policy",
        "writes a decision and a policy block and proposes them; mcp_policy_init pins its replies",
    ),
    (
        "rdy_publication_baseline",
        "makes a baseline of a tagged publication; cli_sync_baseline and mcp_sync_baseline pin its replies",
    ),
    ("rdy_publish", "uploads a site to a host"),
    ("rdy_pull", "pulls from a hub; mcp_sync pins its replies"),
    ("rdy_push", "pushes to a hub; mcp_sync pins its replies"),
    ("rdy_redact", "destroys content; no dry run is probed"),
    ("rdy_remote", "edits the remotes of the project"),
    (
        "rdy_render",
        "writes a site to a directory; the site_urls row covers its routes",
    ),
    ("rdy_sign", "needs a signing key"),
    ("rdy_site", "starts or reads the live site"),
    (
        "rdy_stream_check",
        "checks a stream file; the sync row covers it",
    ),
];

/// The operations of the `op` tools that the probes do not run, as `tool op`, each with the
/// reason. The test `ok14_probes_account_for_every_command` checks each against the tool's
/// parameter text.
const MCP_OPS_NOT_PROBED: &[(&str, &str)] = &[
    (
        "rdy_alternatives create",
        "needs two open views and a question block",
    ),
    ("rdy_alternatives add", "needs an alternative set"),
    ("rdy_alternatives remove", "needs an alternative set"),
    ("rdy_alternatives compare", "needs an alternative set"),
    ("rdy_alternatives abandon", "needs an alternative set"),
    ("rdy_intent renew", "the same reply as post"),
    ("rdy_view include", "needs another view's change"),
    ("rdy_view exclude", "needs an included change"),
    ("rdy_view replay", "needs excluded changes"),
    ("rdy_view own", "changes who owns a view"),
    ("rdy_view resolve", "needs a view with a conflict"),
];

/// Runs the MCP probes: a writer reads the seeded project and answers the exception cards, a
/// reviewer judges requests and dismisses the advice, and the writer approves the batch, tags,
/// writes, decides, supersedes, revokes and proposes.
fn mcp_probes(rich: &Rich, seen: &mut Seen) {
    use rdy_qa::mcp::McpClient;
    let b = &rich.batch;
    let dir = rich.dir.path();
    let (a, c, doc, section) = (
        b.spec.a.to_string(),
        b.spec.c.to_string(),
        b.spec.doc.to_string(),
        b.spec.section.to_string(),
    );
    let words = |extra: Value| {
        let mut v = json!({
            "evidence": "Yes, go ahead.",
            "question": "Shall I record your answer?",
            "session_ref": "chat-7"
        });
        for (k, x) in extra.as_object().expect("an object") {
            v[k] = x.clone();
        }
        v
    };
    let session =
        |who: &str, role: &str| json!({"actor": format!("agent:{who}"), "run": who, "role": role});

    // the writer reads
    let mut w = isolated_mcp(dir);
    let mut batch_session = session("batch", "writer");
    batch_session["areas"] = json!(["spec"]);
    batch_session["profile"] = json!(["reviewer"]);
    mcp_probe(
        seen,
        &mut w,
        "rdy_session",
        "rdy_session",
        batch_session.clone(),
    );
    for (tool, args) in [
        ("rdy_overview", json!({})),
        ("rdy_schema", json!({})),
        ("rdy_schema", json!({"block_type": "claim"})),
        ("rdy_tags", json!({})),
        ("rdy_links", json!({})),
        ("rdy_suspects", json!({})),
        ("rdy_tensions", json!({"view": "batch"})),
        ("rdy_pending", json!({})),
        ("rdy_coverage", json!({})),
        ("rdy_log", json!({"limit": 3})),
        ("rdy_read", json!({"id": doc})),
        ("rdy_read", json!({"id": c})),
        ("rdy_plan", json!({"proposal": b.r#ref})),
        ("rdy_key_show", json!({})),
        ("rdy_upgrade", json!({"dry_run": true})),
        ("rdy_compact", json!({"dry_run": true})),
        ("rdy_context", json!({"id": a})),
        ("rdy_impact", json!({"id": a})),
        ("rdy_trace", json!({"id": a})),
        ("rdy_search", json!({"query": "holds"})),
        ("rdy_diff", json!({"from": "batch"})),
        ("rdy_query", json!({"filter": "type = claim"})),
        ("rdy_brief", json!({"ids": [a]})),
        (
            "rdy_brief",
            json!({"ids": [rich.mention.clone(), rich.claim_mention.clone()]}),
        ),
        ("rdy_view", json!({"op": "list"})),
        ("rdy_view", json!({"op": "show", "name": "batch"})),
        (
            "rdy_view",
            json!({"op": "compare", "a": "batch", "b": "canon"}),
        ),
        ("rdy_view", json!({"op": "compare", "a": "a", "b": "canon"})),
        ("rdy_alternatives", json!({"op": "list"})),
        ("rdy_context", json!({"id": "c-ZZZZZ"})),
    ] {
        let label = match args["op"].as_str() {
            Some(op) => format!("{tool} {op}"),
            None => tool.to_string(),
        };
        mcp_probe(seen, &mut w, tool, &label, args);
    }
    // qly4: a separate source yields value rows; keep the old filter probe above intact.
    let values = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_query",
        "rdy_query rows",
        json!({"query": "type = claim | select id type path status suspect coverage fields.title"}),
    ));
    assert!(
        values["rows"].as_array().is_some_and(|r| !r.is_empty()),
        "{values}"
    );
    // A separate project keeps these authored JSON kinds out of every legacy probe.
    let (kind_dir, old) = rdy_qa::fixtures::project();
    drop(old);
    rdy_qa::packs::use_pack(
        kind_dir.path(),
        "query-contract",
        "name: query-contract\nversion: \"1\"\nextends: rdy-standard\nblock_types:\n  claim:\n    prefix: c\n    traits: [normative, describes]\n    body: required\n    fields:\n      label: { kind: str }\n      n: { kind: int }\n      flag: { kind: bool }\n      tags: { kind: list }\n      meta: { kind: map }\n",
        "",
    );
    let mut kind_engine = rdy_engine::Rdy::open(kind_dir.path()).expect("kind project");
    rdy_qa::fixtures::write(
        &mut kind_engine, "work", json!([
            {"op":"create", "type":"doc", "id":"$d", "fields":{"name":"kinds", "title":"Kinds", "doc_type":"page"}},
            {"op":"create", "type":"section", "id":"$s", "parent":"$d", "fields":{"title":"Kinds"}},
            {"op":"create", "type":"claim", "parent":"$s", "body":"Every kind.", "fields":{
                "label":"str", "n":7, "flag":true, "tags":["one"], "meta":{"key":"value"}
            }}
        ])
    ).expect("authored kinds");
    kind_engine.close().expect("close kinds");
    let mut kind_client = isolated_mcp(kind_dir.path());
    kind_client
        .call(
            "rdy_session",
            json!({
                "actor":"agent:query-kinds", "run":"kinds", "role":"reader", "view":"work"
            }),
        )
        .ok();
    let kinds = ok_of(&mcp_probe(
        seen,
        &mut kind_client,
        "rdy_query",
        "rdy_query value kinds",
        json!({
            "query":"type = claim | select fields.label fields.n fields.flag fields.tags fields.meta fields.missing"
        }),
    ));
    assert_eq!(
        kinds["rows"][0],
        json!(["str", 7, true, ["one"], {"key":"value"}, null])
    );
    let groups = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_query",
        "rdy_query grouped",
        json!({"query": "type = claim | count by type"}),
    ));
    assert!(
        groups["rows"].as_array().is_some_and(|r| !r.is_empty()),
        "{groups}"
    );
    mcp_probe(
        seen,
        &mut w,
        "rdy_query",
        "rdy_query empty",
        json!({"query": "type = claim and id = c-ZZZZZ | select id"}),
    );
    let first = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_query",
        "rdy_query page",
        json!({"query": "type = claim | select id type path summary", "max_tokens": 100}),
    ));
    assert!(first["next"].is_string(), "{first}");
    mcp_probe(
        seen,
        &mut w,
        "rdy_query",
        "rdy_query page",
        json!({
            "query": "type = claim | select id type path summary", "max_tokens": 100, "page": first["next"]
        }),
    );
    for args in [
        json!({}),
        json!({"filter": "type = claim", "query": "type = claim"}),
    ] {
        assert_eq!(
            mcp_probe(seen, &mut w, "rdy_query", "rdy_query source refused", args).code(),
            Some("E_BAD_INPUT")
        );
    }
    // qly7: exact refusal words accompany the captured envelope shapes.
    let mut refused = |label: &str, args: Value| {
        let reply = mcp_probe(seen, &mut w, "rdy_query", label, args);
        let rdy_qa::mcp::Reply::ToolError(error) = reply else {
            panic!("{label}: {reply:?}")
        };
        seen.note(
            label,
            "exact",
            json!({
                "code": error["code"], "message": error["message"], "fix": error["fix"]
            }),
        );
    };
    refused(
        "rdy_query syntax refused",
        json!({"query":"type = claim | select count"}),
    );
    refused(
        "rdy_query token cap refused",
        json!({"query":"type = claim", "max_tokens":100001}),
    );
    refused(
        "rdy_query cursor refused",
        json!({"query":"type = claim", "page":"bad"}),
    );
    refused(
        "rdy_query cursor stale",
        json!({
            "query":"type = claim | select id", "max_tokens":100, "page":first["next"]
        }),
    );
    refused(
        "rdy_query source and syntax refused",
        json!({
            "query":"type = claim | select", "filter":"type = claim"
        }),
    );
    // wck7 (D-WV7ZS): the exact rules object of `rdy_schema`'s checks, its tests and the fixed
    // module limits included
    let schema = ok_of(&w.call("rdy_schema", json!({})));
    seen.note(
        "rdy_schema checks.rules",
        "exact",
        schema["checks"]["rules"].clone(),
    );
    seen.note("rdy_schema query", "exact", schema["query"].clone());
    // a landing's row and its change list (O15): a label of its own, since the object would
    // merge with the log's array
    mcp_probe(
        seen,
        &mut w,
        "rdy_log",
        "rdy_log landing",
        json!({"landing": "tag:v1.0.0"}),
    );
    let tension = b_tension(&ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_tensions",
        "rdy_tensions",
        json!({"view": "batch"}),
    )));
    // intents and views
    let posted = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_intent",
        "rdy_intent post",
        json!({"op": "post", "angle": "tidy", "blocks": [c]}),
    ));
    mcp_probe(
        seen,
        &mut w,
        "rdy_intent",
        "rdy_intent list",
        json!({"op": "list"}),
    );
    mcp_probe(
        seen,
        &mut w,
        "rdy_view",
        "rdy_view create",
        json!({"op": "create", "name": "scratch"}),
    );
    // the person answers the four exceptions
    for _ in 0..4 {
        let queue = ok_of(&mcp_probe(
            seen,
            &mut w,
            "rdy_pending",
            "rdy_pending",
            json!({}),
        ));
        let item = queue["items"]
            .as_array()
            .and_then(|items| items.iter().find(|i| i["kind"] == "confirm"))
            .cloned()
            .expect("an exception card is pending");
        mcp_probe(
            seen,
            &mut w,
            "rdy_answer",
            "rdy_answer",
            words(json!({"ref": item["ref"], "option": "confirm", "card_hash": item["card_hash"]})),
        );
    }
    // a refused answer: the card moved
    mcp_probe(
        seen,
        &mut w,
        "rdy_answer",
        "rdy_answer",
        words(json!({"ref": b.r#ref, "option": "approve", "card_hash": "0".repeat(64)})),
    );
    drop(w);

    // a reviewer dismisses the advice (the person wrote the other side, so the writer cannot)
    let mut rv = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut rv,
        "rdy_session",
        "rdy_session",
        session("rev", "reviewer"),
    );
    mcp_probe(seen, &mut rv, "rdy_tensions", "rdy_tensions", json!({}));
    mcp_probe(
        seen,
        &mut rv,
        "rdy_resolve",
        "rdy_resolve",
        json!({"tension": tension, "dismiss": {"reason": "checked: they agree"}}),
    );
    drop(rv);

    // the writer approves, tags and writes
    let mut w = isolated_mcp(dir);
    mcp_probe(seen, &mut w, "rdy_session", "rdy_session", batch_session);
    let queue = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_pending",
        "rdy_pending",
        json!({}),
    ));
    let approval = queue["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["kind"] == "approve"))
        .cloned()
        .expect("the approval card is pending");
    mcp_probe(
        seen,
        &mut w,
        "rdy_answer",
        "rdy_answer",
        words(json!({
            "ref": approval["ref"],
            "option": approval["options"][0]["id"],
            "card_hash": approval["card_hash"],
        })),
    );
    mcp_probe(
        seen,
        &mut w,
        "rdy_tag",
        "rdy_tag",
        words(json!({"version": "v1.1.0", "message": "Second"})),
    );
    if let Some(id) = posted["intent"]["id"].as_str() {
        mcp_probe(
            seen,
            &mut w,
            "rdy_intent",
            "rdy_intent withdraw",
            json!({"op": "withdraw", "intent": id}),
        );
    }
    mcp_probe(
        seen,
        &mut w,
        "rdy_view",
        "rdy_view close",
        json!({"op": "close", "name": "scratch", "reason": "done"}),
    );
    // an edit of the claim that view `a` also edits: a collision, its tension in the reply
    mcp_briefed(
        seen,
        &mut w,
        "rdy_write",
        "rdy_write",
        json!({"view": "side", "ops": [{"op": "update", "id": c, "body": "C stands, in a new way."}]}),
        std::slice::from_ref(&c),
        "side",
    );
    let created = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_write",
        "rdy_write",
        json!({"view": "side", "ops": [
            {"op": "create", "type": "claim", "id": "$n", "parent": section, "body": "Side notes stay short."}
        ]}),
    ));
    // nb8: the neighbor row of each unchanged block of C's section names the least changed
    // block, C (edited: the row has `values`) or the new claim (created: none), and the claim's
    // id is not seeded. So the version also edits k1 (its neighbor k2 names k1 alone) and
    // creates a claim in crowd-0 (its neighbor, the mention, names that claim alone): its rows
    // always hold both kinds, whatever the ids
    mcp_probe(
        seen,
        &mut w,
        "rdy_write",
        "rdy_write",
        json!({"view": "side", "ops": [
            {"op": "update", "id": rich.k1, "body": "Crowd claim one, now."},
            {"op": "create", "type": "claim", "id": "$n", "parent": rich.crowd, "body": "Crowd notes stay short."}
        ]}),
    );
    assert!(
        created["created"]["$n"].is_string(),
        "the write created a claim: {created}"
    );
    let decided = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_decide",
        "rdy_decide",
        json!({
            "view": "side", "statement": "Side notes end at one line",
            "title": "Side notes end at one line",
            "why": "Side notes end at one line: the person decides it",
            "reversibility": "two_way", "affects": [c], "parent": section,
        }),
    ));
    let first = decided["created"]["$decision"].as_str();
    let briefed_ids = vec![c.clone(), section.clone()];
    let decided = if first.is_some() {
        decided
    } else {
        ok_of(&mcp_briefed(
            seen,
            &mut w,
            "rdy_decide",
            "rdy_decide",
            json!({
                "view": "side", "statement": "Side notes end at one line",
                "title": "Side notes end at one line",
                "why": "Side notes end at one line: the person decides it",
                "reversibility": "two_way", "affects": [c], "parent": section,
            }),
            &briefed_ids,
            "side",
        ))
    };
    let decision = decided["created"]["$decision"]
        .as_str()
        .expect("the decision was recorded")
        .to_string();
    let superseded = ok_of(&mcp_briefed(
        seen,
        &mut w,
        "rdy_supersede",
        "rdy_supersede",
        json!({
            "old": decision,
            "decision": {
                "view": "side", "statement": "Side notes end at two lines",
                "title": "Side notes end at two lines",
                "why": "Side notes end at two lines: the person decides it",
                "reversibility": "two_way", "parent": section,
            },
        }),
        &briefed_ids,
        "side",
    ));
    let newest = superseded["created"]["$decision"]
        .as_str()
        .map(str::to_string);
    if let Some(newest) = newest {
        mcp_briefed(
            seen,
            &mut w,
            "rdy_revoke",
            "rdy_revoke",
            json!({"view": "side", "target": newest, "reason": "the rule is dropped", "parent": section}),
            &briefed_ids,
            "side",
        );
    }
    mcp_probe(
        seen,
        &mut w,
        "rdy_view",
        "rdy_view fork",
        json!({"op": "fork", "from": "side", "name": "side2"}),
    );
    mcp_probe(
        seen,
        &mut w,
        "rdy_view",
        "rdy_view undo",
        json!({"op": "undo", "view": "side2"}),
    );
    mcp_probe(
        seen,
        &mut w,
        "rdy_propose",
        "rdy_propose",
        json!({"view": "side", "title": "Side notes", "summary": "Adds a short side note and a rule about it."}),
    );
    let queue = ok_of(&mcp_probe(
        seen,
        &mut w,
        "rdy_pending",
        "rdy_pending",
        json!({}),
    ));
    if let Some(item) = queue["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["kind"] == "approve"))
    {
        mcp_probe(
            seen,
            &mut w,
            "rdy_answer",
            "rdy_answer",
            words(json!({"ref": item["ref"], "option": "reject", "card_hash": item["card_hash"]})),
        );
    }
    for (tool, args) in [
        ("rdy_inbox", json!({})),
        ("rdy_inbox", json!({"person": true})),
        ("rdy_log", json!({"limit": 2})),
        ("rdy_tags", json!({})),
        ("rdy_suspects", json!({})),
        ("rdy_coverage", json!({})),
        ("rdy_plan", json!({"view": "side"})),
    ] {
        mcp_probe(seen, &mut w, tool, tool, args);
    }
    drop(w);

    // a reviewer judges requests: a tension with advice to block, a settled request, no tension
    let mut rv = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut rv,
        "rdy_session",
        "rdy_session",
        session("rev", "reviewer"),
    );
    for (i, verdict) in ["tension", "no_tension", "no_tension"].iter().enumerate() {
        let next = ok_of(&mcp_probe(
            seen,
            &mut rv,
            "rdy_review_next",
            "rdy_review_next",
            json!({"kind": "tension"}),
        ));
        if !next["request"].is_string() {
            break;
        }
        let mut args = json!({
            "request": next["request"], "case_hash": next["case_hash"], "verdict": verdict,
        });
        if i == 0 {
            args["citations"] = json!([{
                "block": next["case"]["blocks"][0]["id"],
                "note": "these two cannot both hold"
            }]);
            args["severity"] = json!("blocking");
            args["reason"] = json!("it contradicts the gate rule");
        }
        mcp_probe(
            seen,
            &mut rv,
            "rdy_review_submit",
            "rdy_review_submit",
            args.clone(),
        );
        if i == 0 {
            // the same request again is stale
            mcp_probe(
                seen,
                &mut rv,
                "rdy_review_submit",
                "rdy_review_submit",
                args,
            );
        }
    }
    mcp_probe(
        seen,
        &mut rv,
        "rdy_review_next",
        "rdy_review_next",
        json!({"kind": "mention"}),
    );
    mcp_probe(seen, &mut rv, "rdy_tensions", "rdy_tensions", json!({}));
    drop(rv);
    // the check surfaces (ck8, D-JQD5X): a writer writes a note that the pack rule flags, so
    // its on_change carries a failure row, records a proposed decision, runs a check on it and
    // asks for an independent review; a reviewer answers it, and the writer answers its own
    // run. These calls come last, so the tension probes above do not meet the new view. One
    // server holds the project at a time, so each session ends before the next starts.
    let mut ck = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut ck,
        "rdy_session",
        "rdy_session",
        session("chk", "writer"),
    );
    let note = ok_of(&mcp_briefed(
        seen,
        &mut ck,
        "rdy_write",
        "rdy_write",
        json!({"ops": [
            {"op": "create", "type": "note", "id": "$k", "parent": section, "body": "Checks are authoring tools."}
        ]}),
        std::slice::from_ref(&section),
        "chk",
    ));
    assert!(
        note["on_change"]["checks"][0]["rule"] == "notes-are-claims",
        "the note fails the pack rule in on_change.checks: {note}"
    );
    // wck6 (D-ZRXY0): the module rules give a failure row with the module's text and a
    // cannot-judge row, each advisory, in the filter rule's row shape; their member pins the
    // rows alone
    let rows = note["on_change"]["checks"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let row = |rule: &str| {
        rows.iter()
            .find(|r| r["rule"] == rule)
            .unwrap_or_else(|| panic!("a row of {rule}: {note}"))
            .clone()
    };
    let (fails, traps) = (row("notes-module"), row("notes-module-traps"));
    assert_eq!(fails["code"], "W_RULE_CHECK", "{fails}");
    assert!(
        fails["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("rule notes-module fails on ")),
        "{fails}"
    );
    assert_eq!(traps["code"], "W_RULE_CHECK", "{traps}");
    assert!(
        traps["message"].as_str().is_some_and(|m| m
            .starts_with("rule notes-module-traps could not judge ")
            && m.contains(": the module trapped: ")),
        "{traps}"
    );
    seen.note(
        "rdy_write module rules",
        "ok",
        shape(&json!({"on_change": {"checks": rows}})),
    );
    // the decision is written without a probe: the other views' decisions pin that reply's shape,
    // and this one would only fill their empty arrays
    let briefed_ids = vec![c.clone(), section.clone()];
    let mut decide = json!({
        "statement": "Checks never gate", "title": "Checks never gate",
        "why": "A person decides whether a check gates",
        "reversibility": "two_way", "affects": [c], "parent": section,
    });
    let mut proposed = ck.call("rdy_decide", decide.clone());
    if matches!(proposed.code(), Some("E_BRIEF_REQUIRED" | "E_BRIEF_STALE")) {
        let brief = ck
            .call("rdy_brief", json!({"ids": briefed_ids, "scope": "chk"}))
            .ok();
        decide["brief"] = brief["base"]["token"].clone();
        proposed = ck.call("rdy_decide", decide);
    }
    let proposed = proposed.ok();
    let subject = proposed["created"]["$decision"]
        .as_str()
        .expect("the decision was recorded")
        .to_string();
    mcp_probe(
        seen,
        &mut ck,
        "rdy_review",
        "rdy_review checks",
        json!({"op": "checks"}),
    );
    let run = ok_of(&mcp_probe(
        seen,
        &mut ck,
        "rdy_review",
        "rdy_review run",
        json!({"op": "run", "check": "decision_review", "subject": subject}),
    ));
    mcp_probe(
        seen,
        &mut ck,
        "rdy_review",
        "rdy_review request",
        json!({"op": "request", "check": "decision_review", "subject": subject,
               "reason": "Check the basis."}),
    );

    drop(ck);
    // the independent request: a concern with its reason and citations. Each verdict has a label
    // of its own, so the tension probes above keep their shapes.
    let mut rv = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut rv,
        "rdy_session",
        "rdy_session",
        session("rev", "reviewer"),
    );
    let next = ok_of(&mcp_probe(
        seen,
        &mut rv,
        "rdy_review_next",
        "rdy_review_next decision_review",
        json!({"kind": "decision_review"}),
    ));
    assert!(
        next["request"].is_string(),
        "the independent request is queued: {next}"
    );
    mcp_probe(
        seen,
        &mut rv,
        "rdy_review_submit",
        "rdy_review_submit concern",
        json!({"request": next["request"], "case_hash": next["case_hash"], "verdict": "concern",
               "citations": [{"block": subject, "note": "the basis names no measure"}],
               "reason": "The decision names no measure."}),
    );
    drop(rv);
    // the author's own run: a pass; then both requests are answered, and the list shows each verdict
    let mut ck = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut ck,
        "rdy_session",
        "rdy_session",
        session("chk", "writer"),
    );
    mcp_probe(
        seen,
        &mut ck,
        "rdy_review_submit",
        "rdy_review_submit pass",
        json!({"request": run["request"], "case_hash": run["case_hash"], "verdict": "pass"}),
    );
    mcp_probe(
        seen,
        &mut ck,
        "rdy_review",
        "rdy_review list",
        json!({"op": "list"}),
    );
    drop(ck);
    // the import (ui6, D-Y9DNZ): a writer imports a format-3 tree into its own view and a
    // misspelt key is refused; a reader is refused. These calls come last, so no probe above
    // meets the new view.
    let tree = tempfile::tempdir().expect("a tree directory");
    write_import_tree(tree.path());
    let tree_dir = tree.path().to_string_lossy().into_owned();
    let mut im = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut im,
        "rdy_session",
        "rdy_session",
        session("imp", "writer"),
    );
    mcp_probe(
        seen,
        &mut im,
        "rdy_import",
        "rdy_import unknown key",
        json!({"dri": tree_dir, "view": "imp"}),
    );
    let imported = ok_of(&mcp_probe(
        seen,
        &mut im,
        "rdy_import",
        "rdy_import",
        json!({"dir": tree_dir, "view": "imp"}),
    ));
    assert!(
        imported["created"].is_object(),
        "the writer's import succeeds: {imported}"
    );
    // m4bc5: the Markdown import. A preview, the import it describes, and the refusal of an
    // option without `md`. The old probes above keep their inputs and their shapes.
    let md = tempfile::tempdir().expect("a Markdown source");
    write_markdown_source(md.path());
    let md_dir = md.path().to_string_lossy().into_owned();
    let preview = ok_of(&mcp_probe(
        seen,
        &mut im,
        "rdy_import",
        "rdy_import md preview",
        json!({"dir": md_dir, "view": "imp-md", "md": true, "dry_run": true}),
    ));
    let digest = preview["source_digest"].clone();
    assert!(digest.is_string(), "the preview has a digest: {preview}");
    let md_imported = ok_of(&mcp_probe(
        seen,
        &mut im,
        "rdy_import",
        "rdy_import md",
        json!({"dir": md_dir, "view": "imp-md", "md": true, "expected_source": digest}),
    ));
    assert!(
        md_imported["unmapped"]
            .as_array()
            .is_some_and(|u| !u.is_empty()),
        "the Markdown import reports what it kept as text: {md_imported}"
    );
    mcp_probe(
        seen,
        &mut im,
        "rdy_import",
        "rdy_import md without flag",
        json!({"dir": md_dir, "view": "imp-md", "dry_run": true}),
    );
    drop(im);
    let mut rdr = isolated_mcp(dir);
    mcp_probe(
        seen,
        &mut rdr,
        "rdy_session",
        "rdy_session",
        session("rdr", "reader"),
    );
    mcp_probe(
        seen,
        &mut rdr,
        "rdy_import",
        "rdy_import reader",
        json!({"dir": tree_dir, "view": "rdr"}),
    );
    drop(rdr);
    // ain4: the instructions, with a home of its own, so no real person layer is read; a load
    // id that no layer holds is refused
    let home = tempfile::tempdir().expect("a home");
    let mut ins = McpClient::start_isolated(dir, home.path());
    mcp_probe(
        seen,
        &mut ins,
        "rdy_session",
        "rdy_session",
        session("ins", "writer"),
    );
    mcp_probe(
        seen,
        &mut ins,
        "rdy_instructions",
        "rdy_instructions",
        json!({}),
    );
    mcp_probe(
        seen,
        &mut ins,
        "rdy_instructions",
        "rdy_instructions full",
        json!({"full": true}),
    );
    mcp_probe(
        seen,
        &mut ins,
        "rdy_instructions",
        "rdy_instructions unknown load",
        json!({"load": ["project:d-ZZZZZ"]}),
    );
    drop(ins);
    rule_probes(seen);
    elicitation_probes(seen);
    let _ = (doc, a);
}

/// Lands in the closed store `r` a doc with the authority policy `fields` and the decision that
/// adopts it.
fn land_rule_policy(r: &mut rdy_engine::Rdy, fields: Value) {
    use rdy_engine::WriteRequest;
    use rdy_model::Justification;
    use rdy_qa::fixtures::{land, parse_test_ops, write, writer};
    let w = write(
        r,
        "pol",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "rules", "title": "Rules", "doc_type": "page"}},
            {"op": "create", "type": "decision", "id": "$dec", "parent": "$d", "fields": {"statement": "Adopt the policy", "status": "proposed", "needs_content": false}}
        ]),
    )
    .expect("write the rules");
    r.write(
        &writer(),
        WriteRequest {
            view: "pol".into(),
            ops: parse_test_ops(json!([
                {"op": "create", "type": "authority_policy", "id": "$p", "parent": w.created["$d"], "fields": fields}
            ]))
            .expect("the policy ops"),
            justification: Some(Justification::Implements(vec![
                BlockId::parse(&w.created["$dec"]).expect("a decision id"),
            ])),
            message: String::new(),
        },
    )
    .expect("write the policy");
    land(r, "pol").expect("land the policy");
}

/// rtc5: `rdy_rule`, both input forms. A project rule lands, is edited and is removed, and a
/// repeat of a rule is held back with its issues; under the card policy the call stops at a card
/// and the answer form lands it; a person's rule goes to the meta project of a world of its own,
/// so no probe reads a real meta override.
fn rule_probes(seen: &mut Seen) {
    use rdy_qa::instructions::World;
    let session = json!({"actor": "agent:rl", "run": "rl", "role": "writer"});
    let words = |extra: Value| {
        let mut v = json!({
            "why": "The person asked for it.",
            "evidence": "Please keep this rule.",
            "question": "Shall I save this rule?",
            "session_ref": "chat-9"
        });
        for (k, x) in extra.as_object().expect("an object") {
            v[k] = x.clone();
        }
        v
    };
    let (dir, r) = project();
    drop(r);
    let mut c = isolated_mcp(dir.path());
    mcp_probe(seen, &mut c, "rdy_session", "rdy_session", session.clone());
    let added = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule add",
        words(json!({"scope": "project", "op": "add", "text": "Say what you changed."})),
    ));
    let id = added["rule"]["id"].clone();
    assert!(id.is_string(), "the rule landed: {added}");
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule edit",
        words(json!({"scope": "project", "op": "edit", "id": id,
            "text": "Say what you changed and why.", "session_ref": "chat-10"})),
    );
    // a repeat of the same words is held back with its issues: no card exists for it
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule add",
        words(
            json!({"scope": "project", "op": "add", "text": "Say what you changed and why.",
            "session_ref": "chat-11"}),
        ),
    );
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule remove",
        words(json!({"scope": "project", "op": "remove", "id": id, "session_ref": "chat-12"})),
    );
    // the refusals: a missing key, an unknown rule and an answer to no card
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule add",
        json!({"scope": "project", "op": "add"}),
    );
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule remove",
        words(
            json!({"scope": "project", "op": "remove", "id": "ai-00000", "session_ref": "chat-13"}),
        ),
    );
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule answer",
        json!({"scope": "project", "answer": {"ref": "P-ZZZZZ@1", "option": "approve",
            "card_hash": "0".repeat(64), "evidence": "Yes."}}),
    );
    drop(c);
    // a reader writes nothing
    let mut rdr = isolated_mcp(dir.path());
    mcp_probe(
        seen,
        &mut rdr,
        "rdy_session",
        "rdy_session",
        json!({"actor": "agent:rlr", "run": "rlr", "role": "reader"}),
    );
    mcp_probe(
        seen,
        &mut rdr,
        "rdy_rule",
        "rdy_rule add",
        words(json!({"scope": "project", "op": "add", "text": "A reader's rule."})),
    );
    drop(rdr);

    // the card policy: the call stops at the card, and the answer form lands it
    let (cdir, mut r) = project();
    land_rule_policy(
        &mut r,
        json!({"key": "authority-policy", "agent_may_accept": [], "roles": {}, "require": [],
            "owners": [], "rules_from_chat": "card"}),
    );
    drop(r);
    let mut c = isolated_mcp(cdir.path());
    mcp_probe(seen, &mut c, "rdy_session", "rdy_session", session);
    let card = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule card",
        words(json!({"scope": "project", "op": "add", "text": "Keep one idea per change."})),
    ));
    assert_eq!(card["state"], "card", "{card}");
    // the person's answers, relayed: an approval lands the rule
    fn answer(
        seen: &mut Seen,
        c: &mut rdy_qa::mcp::McpClient,
        item: &Value,
        option: &str,
        hash: &Value,
    ) -> Value {
        ok_of(&mcp_probe(
            seen,
            c,
            "rdy_rule",
            "rdy_rule answer",
            json!({"scope": "project", "answer": {"ref": item, "option": option,
                "card_hash": hash, "evidence": "Yes, keep it.",
                "question": "Shall I land this rule?"}}),
        ))
    }
    let landed = answer(seen, &mut c, &card["ref"], "approve", &card["card_hash"]);
    let id = landed["rule"]["id"].clone();
    assert!(id.is_string(), "the approval landed the rule: {landed}");
    // an edit stops at the card, with the confirm card that rests beside it
    let edit = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule card",
        words(json!({"scope": "project", "op": "edit", "id": id,
            "text": "Keep one idea in each change.", "session_ref": "chat-14"})),
    ));
    assert_eq!(edit["state"], "card", "{edit}");
    let confirm = edit["cards"][0].clone();
    assert!(confirm["card_hash"].is_string(), "a confirm card: {edit}");
    let answered = answer(
        seen,
        &mut c,
        &confirm["ref"],
        "confirm",
        &confirm["card_hash"],
    );
    assert_eq!(answered["state"], "answered", "{answered}");
    let next = answered["remaining_cards"][0].clone();
    let landed = answer(seen, &mut c, &next["ref"], "approve", &next["card_hash"]);
    assert_eq!(landed["rule"]["text"], "Keep one idea in each change.");
    drop(c);

    // a person's rule, in a world with a meta project of its own
    let w = World::new();
    let meta = w.project();
    w.person(meta.path());
    let src = w.project();
    let mut c = w.mcp(src.path());
    mcp_probe(
        seen,
        &mut c,
        "rdy_session",
        "rdy_session",
        json!({"actor": "agent:rlp", "run": "rlp", "role": "writer"}),
    );
    mcp_probe(
        seen,
        &mut c,
        "rdy_rule",
        "rdy_rule add person",
        words(json!({"scope": "person", "op": "add", "text": "Answer in British English."})),
    );
    drop(c);
}

/// ui10: the elicit input, its unavailable refusal, and the protocol envelopes and outcomes of a
/// client that states the 2026-07-28 context in its requests.
fn elicitation_probes(seen: &mut Seen) {
    use rdy_qa::fixtures::{approver, project, seed_doc, write, writer};
    use rdy_qa::mcp::DEADLINE;
    let (dir, mut r) = project();
    let (_, section, _) = seed_doc(&mut r, "seed");
    let p = r
        .propose(&writer(), "seed", "Seed", Some("Seeds."))
        .unwrap();
    r.land(&approver(), &p.id).unwrap();
    write(
        &mut r,
        "one",
        json!([{"op": "create", "type": "claim", "parent": section, "body": "A claim of one."}]),
    )
    .unwrap();
    rdy_qa::intake::answer_open_items(&mut r, &writer(), "one");
    r.propose(&writer(), "one", "One", Some("Adds one claim."))
        .unwrap();
    drop(r);
    std::fs::write(dir.path().join(".rdy/local.yaml"), "actor: human:qa\n").unwrap();
    let mut c = isolated_mcp(dir.path());
    mcp_probe(
        seen,
        &mut c,
        "rdy_session",
        "rdy_session",
        json!({"actor": "agent:elc", "run": "elc", "role": "writer"}),
    );
    let queue = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_pending",
        "rdy_pending",
        json!({}),
    ));
    let item = queue["items"][0].clone();
    assert!(item.is_object(), "an item waits: {queue}");
    let ask = json!({"ref": item["ref"], "card_hash": item["card_hash"], "elicit": true});
    mcp_probe(
        seen,
        &mut c,
        "rdy_answer",
        "rdy_answer elicit unavailable",
        ask.clone(),
    );
    let mut mixed = ask.clone();
    mixed["option"] = json!("later");
    mcp_probe(seen, &mut c, "rdy_answer", "rdy_answer elicit mixed", mixed);
    // the session's current value (this client derives it from the project's secret)
    let value = c
        .kungfu_value("rdy_answer")
        .expect("the session's rdy_answer value");
    let mut raw = |extra: Value| {
        let id = c.next_id();
        let mut args = ask.clone();
        args["kungfu"] = json!(value);
        let mut params = json!({"name": "rdy_answer", "arguments": args, "_meta": {
            "rdy/actor": "agent:elc", "rdy/run": "elc",
            "io.modelcontextprotocol/protocolVersion": "2026-07-28",
            "io.modelcontextprotocol/clientCapabilities": {"elicitation": {"form": {}}},
        }});
        for (k, v) in extra.as_object().unwrap() {
            params[k] = v.clone();
        }
        c.send_raw(
            &json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": params})
                .to_string(),
        );
        c.recv(id, DEADLINE)["result"].clone()
    };
    let asked = raw(json!({}));
    seen.note("rdy_answer input_required", "ok", shape(&asked));
    let handle = asked["requestState"].clone();
    let first =
        raw(json!({"requestState": handle, "inputResponses": {"answer": {"action": "decline"}}}));
    seen.note("rdy_answer declined", "ok", shape(&first));
    let again =
        raw(json!({"requestState": handle, "inputResponses": {"answer": {"action": "decline"}}}));
    seen.note("rdy_answer elicit used", "refused", shape(&again));
    let asked = raw(json!({}));
    let cancelled = raw(json!({"requestState": asked["requestState"],
        "inputResponses": {"answer": {"action": "cancel"}}}));
    seen.note("rdy_answer cancelled", "ok", shape(&cancelled));
    let asked = raw(json!({}));
    let invalid = raw(json!({"requestState": asked["requestState"],
        "inputResponses": {"answer": {"action": "maybe"}}}));
    seen.note("rdy_answer elicit invalid", "refused", shape(&invalid));
    let later = item["options"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["id"] == "later")
        .unwrap_or_else(|| panic!("the first card has Later: {item}"));
    let asked = raw(json!({}));
    let elicited = raw(
        json!({"requestState": asked["requestState"], "inputResponses": {
        "answer": {"action": "accept", "content": {"choice": later["id"]}}}}),
    );
    seen.note("rdy_answer elicited", "ok", shape(&elicited));
}

/// A format-3 export tree at `out`: doc `imported` with a section by agent:a (run r1) at 100 and
/// two decisions by agent:b (run r2) at 200, one accepted and one proposed.
fn write_import_tree(out: &Path) {
    std::fs::create_dir_all(out.join("docs")).expect("docs directory");
    std::fs::write(
        out.join("rdy-export.yaml"),
        "format: 3\npack: rdy-standard\nscope: work\n",
    )
    .expect("manifest");
    let docs = "\
- id: d-QM001
  type: doc
  order: a1
  fields:
    doc_type: overview
    key: imported
    title: Imported
- id: s-QM001
  type: section
  parent: d-QM001
  order: a1
  fields:
    title: Rulings
- id: D-QMAC1
  type: decision
  parent: s-QM001
  order: a1
  fields:
    needs_content: false
    statement: Decision D-QMAC1 holds
    status: accepted
- id: D-QMPR1
  type: decision
  parent: s-QM001
  order: a2
  fields:
    needs_content: false
    statement: Decision D-QMPR1 holds
    status: proposed
";
    std::fs::write(out.join("docs/imported.yaml"), docs).expect("docs");
    let row = |id: &str, actor: &str, run: &str, at: i64| {
        format!("- id: {id}\n  actor: {actor}\n  run: {run}\n  role: writer\n  at_ms: {at}\n")
    };
    let authors = row("d-QM001", "agent:a", "r1", 100)
        + &row("s-QM001", "agent:a", "r1", 100)
        + &row("D-QMAC1", "agent:b", "r2", 200)
        + &row("D-QMPR1", "agent:b", "r2", 200);
    std::fs::write(out.join("authors.yaml"), authors).expect("authors");
}

/// kfu6 (D-Y18E1): the local kungfu counts as `rdy status` and `rdy_overview` show them, from a
/// project with fixed rows in its count file. The days are named by their distance from today, so
/// the capture does not depend on the date. The two zero replies come first: with no count file
/// neither surface has a member for it.
fn kungfu_counts_row() -> Value {
    use rdy_engine::kungfu_counts::{self as kc, Case, Counts, Day, Hooks, Key, Recorder, Rows};
    let (dir, r) = rdy_qa::fixtures::project();
    drop(r);
    let (cfg, env) = rdy_qa::fixtures::human_env("human:qa");
    let status = |args: &[&str]| rdy_in(dir.path(), &env, args);
    let json_status = || -> Value {
        let (code, out, err) = status(&["--json", "status"]);
        assert_eq!(code, 0, "{err}");
        serde_json::from_str(out.trim()).expect("status JSON")
    };
    let zero = json_status();
    assert!(
        zero.get("kungfu").is_none() && zero.get("kungfu_counts").is_none(),
        "no count, no member: {zero}"
    );

    let today = Day::today();
    let mut rows = Rows::new();
    let mut put = |back: i64, actor: &str, run: Option<&str>, ruleset: &str, c: (u64, u64, u64)| {
        rows.insert(
            Key {
                day: today.minus(back),
                actor: actor.into(),
                run: run.map(Into::into),
                ruleset: ruleset.into(),
            },
            Counts {
                not_loaded: c.0,
                lost: c.1,
                wrong: c.2,
            },
        );
    };
    put(0, "agent:a1", Some("r1"), "write", (2, 1, 0));
    put(0, "agent:a1", Some("r1"), "read", (1, 0, 0));
    put(0, "agent:a2", None, "bootstrap", (0, 2, 1));
    put(5, "agent:a3", Some("r9"), "approvals", (1, 0, 0));
    // the recorder makes the private run directory; the rows are then the file as it is
    let rec = Recorder::detached(&dir.path().join(".rdy"), Hooks::default()).expect("a recorder");
    rec.record("agent:seed", None, "read", Case::Lost);
    while !rec.settled() {
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(rec);
    std::fs::write(
        dir.path().join(".rdy/run").join(kc::FILE_NAME),
        kc::to_bytes(&rows),
    )
    .expect("write the count file");
    let line = "kungfu: 4 not loaded, 3 lost, 1 wrong, in 3 sessions.";

    let by_day = |v: &Value| -> Value {
        let names: Vec<(String, String)> = [0, 5]
            .iter()
            .map(|n| {
                let name = if *n == 0 {
                    "today".to_string()
                } else {
                    format!("today-{n}")
                };
                (today.minus(*n).to_string(), name)
            })
            .collect();
        let mut out = v.clone();
        for row in out.as_array_mut().expect("rows") {
            let day = row["day"].as_str().expect("a day").to_string();
            let name = names.iter().find(|(d, _)| *d == day).expect("a seeded day");
            row["day"] = json!(name.1);
        }
        out
    };
    let seeded = json_status();
    assert_eq!(seeded["kungfu"], line, "{seeded}");
    let counts = by_day(&seeded["kungfu_counts"]);
    let mut row_members: Vec<&String> = seeded["kungfu_counts"][0]
        .as_object()
        .expect("a row")
        .keys()
        .collect();
    row_members.sort();
    let (code, text, err) = status(&["status"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(text.lines().filter(|l| *l == line).count(), 1, "{text}");
    assert_eq!(text.matches("kungfu").count(), 1, "{text}");
    drop(cfg);

    // the overview of a server in the same project: the recorder reads the file on its own
    let mut c = isolated_mcp(dir.path());
    let opened = c.call(
        "rdy_session",
        json!({"actor": "agent:ov", "run": "ov", "role": "writer"}),
    );
    assert!(opened.is_ok(), "{opened:?}");
    let start = std::time::Instant::now();
    let overview = loop {
        let o = c.call("rdy_overview", json!({})).ok();
        if o.get("kungfu").is_some() {
            break o;
        }
        assert!(
            start.elapsed() < rdy_qa::mcp::DEADLINE,
            "the overview never showed the counts: {o}"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(overview["kungfu"], line, "{overview}");
    assert!(overview.get("kungfu_counts").is_none(), "{overview}");
    json!({
        "sources": ["rdy status --json against a seeded count file", "rdy_overview against the same project"],
        "template": "kungfu: <not_loaded> not loaded, <lost> lost, <wrong> wrong, in <sessions> sessions.",
        "zero_omits": ["kungfu", "kungfu_counts"],
        "status": {
            "kungfu": line,
            "kungfu_counts": counts,
            "row_members": row_members,
            "text_lines": 1,
        },
        "overview": {"kungfu": overview["kungfu"], "kungfu_counts": null},
    })
}

/// D-4PHYQ, D-CDC9J: the claim keys of `_meta`, and what the harness session key takes. A call
/// that states a string runs; an empty string and another kind are refused by the key's name; a
/// misspelt key is refused with the nearest key of the closed set.
fn claim_meta_row() -> Value {
    use rdy_mcp::claims;
    let (dir, r) = project();
    drop(r);
    let mut c = isolated_mcp(dir.path());
    let mut call = |key: &str, id: Value| {
        let mut meta = json!({claims::ACTOR: "agent:hm", claims::RUN: "hm"});
        meta[key] = id;
        c.try_call_meta("rdy_overview", json!({}), &meta)
            .expect("a reply")
    };
    let accepted = call(claims::HARNESS_SESSION, json!("contract-probe"));
    assert!(accepted.is_ok(), "{accepted:?}");
    json!({
        "sources": ["rdy_mcp::claims", "tools/call with _meta against a fresh project"],
        "keys": [
            claims::ACTOR,
            claims::DEDUPE,
            claims::HARNESS_SESSION,
            claims::PROFILE,
            claims::ROLE,
            claims::RUN,
        ],
        "harness_session": {
            "accepted": accepted.is_ok(),
            "empty": refusal_of(call(claims::HARNESS_SESSION, json!(""))),
            "not_a_string": refusal_of(call(claims::HARNESS_SESSION, json!(1))),
            "misspelt": refusal_of(call("rdy/harness_sesion", json!("contract-probe"))),
        },
    })
}

/// The publication check over the chat tool, as the CLI probes run it.
fn mcp_publication_probes(seen: &mut Seen) {
    let dir = publication_project();
    let mut c = isolated_mcp(dir.path());
    let opened = c.call(
        "rdy_session",
        json!({"actor": "agent:pub", "run": "pub", "role": "reader"}),
    );
    assert!(opened.is_ok(), "the reader session opens");
    for profile in ["plan", "quiet"] {
        mcp_probe(
            seen,
            &mut c,
            "rdy_publication_check",
            "rdy_publication_check first",
            json!({"profile": profile}),
        );
        mcp_probe(
            seen,
            &mut c,
            "rdy_publication_check",
            "rdy_publication_check against",
            json!({"profile": profile, "against": "tag:v1.0.0"}),
        );
    }
    // hfp5 (D-B2AC3): the hidden-list form of a first check, alone. It is the form the engine
    // prints (`HiddenList::to_json`), which the adapter exposes as the same method.
    let reply = ok_of(&c.call("rdy_publication_check", json!({"profile": "plan"})));
    let hidden = reply["hidden_planned"].clone();
    drop(c);
    assert_eq!(
        shape_keys(&hidden),
        ["blocks", "docs", "omitted_rows", "rows"],
        "{hidden}"
    );
    assert!(
        hidden["rows"]
            .as_array()
            .is_some_and(|rows| !rows.is_empty()
                && rows.iter().all(|r| shape_keys(r)
                    == ["doc", "doc_hidden", "hidden_blocks", "redacted", "title"])),
        "{hidden}"
    );
    let engine = rdy_engine::Rdy::open(dir.path()).expect("open the project");
    let printed = rdy_engine::publication::check(&engine.read(), "plan", None, None, None)
        .expect("the engine's check");
    assert_eq!(
        printed["hidden_planned"], hidden,
        "the tool prints the engine's form"
    );
    engine.close().expect("close the project");
    seen.note(
        "rdy_publication_check hidden form",
        "ok",
        json!({"hidden_planned": shape(&hidden)}),
    );
}

/// drv6: the review probes over the chat tool, as the CLI probes run them.
fn mcp_review_probes(seen: &mut Seen) {
    let dir = rdy_qa::disclosure_review::review_project();
    let profile = rdy_qa::disclosure_review::PROFILE;
    let mut c = isolated_mcp(dir.path());
    let opened = c.call(
        "rdy_session",
        json!({"actor": "agent:drv", "run": "drv", "role": "reader"}),
    );
    assert!(opened.is_ok(), "the reader session opens");
    mcp_probe(
        seen,
        &mut c,
        "rdy_publication_check",
        "rdy_publication_check review rows",
        json!({"profile": profile}),
    );
    mcp_probe(
        seen,
        &mut c,
        "rdy_publication_check",
        "rdy_publication_check review rows",
        json!({"profile": profile, "against": rdy_qa::disclosure_review::V1}),
    );
}

/// rfr3: `rdy_export` runs in the daemon, so its probes go through the proxy of a served project
/// (which stops its daemon at drop): the single file's result and a refusal under one label, and
/// a tree export's result.
fn mcp_export_probes(seen: &mut Seen) {
    let s = rdy_qa::daemon::Served::new();
    write_export_project(s.dir.path());
    let out = rdy_qa::daemon::short_tempdir();
    let at = |n: &str| out.path().join(n).to_string_lossy().into_owned();
    let mut c = rdy_qa::mcp::McpClient::start_proxy(&s);
    let opened = c.call(
        "rdy_session",
        json!({"actor": "agent:exp", "run": "exp", "role": "writer"}),
    );
    assert!(opened.is_ok(), "the session opens");
    let v = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_export",
        "rdy_export single",
        json!({"out": at("one.md"), "format": "md", "layout": "single", "profile": "onep", "assets": "img"}),
    ));
    assert!(
        v["assets"] == json!(1) && v["warnings"].as_array().is_some_and(|w| !w.is_empty()),
        "the single file's result is populated: {v}"
    );
    let refused = mcp_probe(
        seen,
        &mut c,
        "rdy_export",
        "rdy_export single",
        json!({"out": at("two.md"), "format": "md", "layout": "single"}),
    );
    assert_eq!(refused.code(), Some("E_BAD_INPUT"));
    let v = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_export",
        "rdy_export",
        json!({"out": at("tree"), "format": "md"}),
    ));
    assert!(v["docs"].as_u64().is_some_and(|n| n > 1), "{v}");
}

/// hfp5 (D-99CWC): `rdy_clone` with `fork` and `at`, through the proxy of a served project. The
/// reply is the CLI's: a populated fork at the first of two tags. Its refusals are pinned in
/// `errors_warnings.fork_at`, so none is noted here.
fn mcp_clone_probes(seen: &mut Seen) {
    let s = rdy_qa::daemon::Served::new();
    let mut project = rdy_engine::Rdy::open(s.dir.path()).expect("open the served project");
    let (v1, _) = super::release_hub_forks_contract::populate_tagged(&mut project);
    project.close().expect("close the served project");
    let out = rdy_qa::daemon::short_tempdir();
    let mut c = rdy_qa::mcp::McpClient::start_proxy(&s);
    let opened = c.call(
        "rdy_session",
        json!({"actor": "agent:fork", "run": "fork", "role": "writer"}),
    );
    assert!(opened.is_ok(), "the session opens");
    let to = out.path().join("forked").to_string_lossy().into_owned();
    let v = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_clone",
        "rdy_clone",
        json!({"dir": to, "fork": true, "at": "v1.0.0"}),
    ));
    assert_eq!(v["fork"], true, "{v}");
    assert_eq!(v["forked_from"]["tag"], "v1.0.0", "{v}");
    assert_eq!(v["forked_from"]["landing"], v1.to_string(), "{v}");
    assert_eq!((&v["tags"], &v["landings"]), (&json!(1), &json!(1)), "{v}");
    assert!(
        v.get("origin").is_none() && v.get("warnings").is_none(),
        "{v}"
    );
}

/// hpt5 (D-G4PZX): `rdy_view {op: replay, from_file}` of a landing of a dump, as an agent that
/// cites a briefing of the target; `rdy_view {op: show}` of the view then names the source.
fn mcp_port_probes(seen: &mut Seen) {
    let w = super::release_hub_ports_contract::port_world();
    let mut c = isolated_mcp(&w.target);
    let opened = c.call(
        "rdy_session",
        json!({"actor": "agent:port", "run": "port", "role": "writer"}),
    );
    assert!(opened.is_ok(), "the session opens");
    let made = c.call("rdy_view", json!({"op": "create", "name": "mine"}));
    assert!(made.is_ok(), "a view of the agent's own");
    let b = c.call("rdy_brief", json!({"ids": [w.section], "scope": "mine"}));
    let token = b.ok()["base"]["token"].clone();
    assert!(token.is_string(), "the briefing holds a token");
    let v = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_view",
        "rdy_view replay port",
        json!({"op": "replay", "view": "mine", "from_file": w.dump.to_string_lossy(),
            "brief": token, "changes": [w.landing.to_string()]}),
    ));
    assert_eq!(v["changes"], 1, "{v}");
    assert_eq!(v["replayed"][0]["source"], w.change.to_string(), "{v}");
    let shown = ok_of(&mcp_probe(
        seen,
        &mut c,
        "rdy_view",
        "rdy_view show port",
        json!({"op": "show", "name": "mine"}),
    ));
    assert_eq!(
        shown["changes"][0]["ported_from"]["change"],
        w.change.to_string(),
        "{shown}"
    );
}

/// The `rdy_links` reads over a project that holds a live link, a revoked one and a repo no link
/// names (see [`links_project`]): each reply of the list, the show and the refs has its rows.
fn mcp_links_probes(seen: &mut Seen) {
    for keep in [true, false] {
        let (_world, dir) = links_project(keep);
        let mut c = isolated_mcp(&dir);
        let opened = c.call(
            "rdy_session",
            json!({"actor": "agent:links", "run": "links", "role": "reader"}),
        );
        assert!(opened.is_ok(), "the reader session opens");
        mcp_probe(seen, &mut c, "rdy_links", "rdy_links", json!({}));
        if keep {
            mcp_probe(
                seen,
                &mut c,
                "rdy_links",
                "rdy_links show",
                json!({"op": "show", "alias": "core"}),
            );
        }
        mcp_probe(
            seen,
            &mut c,
            "rdy_links",
            "rdy_links refs",
            json!({"op": "refs"}),
        );
    }
}

/// m4a4: the `rdy_hook` tool over a daemon-backed stdio session, each reply with populated
/// warnings and files: checks that warn, pass and cannot finish, a refused form, installs and
/// removes that write, keep, remove and skip a file, and a reader that may check and not install.
fn mcp_hook_probes(seen: &mut Seen) {
    let h = HookWorld::new();
    let hooks = h.app.path().join(".git").join("hooks");
    h.app
        .run(&["config", "core.hooksPath", &hooks.to_string_lossy()]);
    let root = h.root.clone();
    let app = h.app.path().to_path_buf();
    let checkout = app.to_string_lossy().into_owned();
    let head = h.app.run(&["rev-parse", "HEAD"]);
    let (code, _, err) = h.run(&root, &["checkout"], None);
    assert_eq!(code, 0, "rdy checkout: {err}");
    let doc = root.join("spec.yaml");
    assert!(doc.is_file(), "the checkout wrote the doc");
    let doc_text = doc.to_string_lossy().into_owned();
    // the checkout command ran direct and left no daemon; the probes start their own
    h.w.stop(h.project.path());

    let session =
        |who: &str, role: &str| json!({"actor": format!("agent:{who}"), "run": who, "role": role});
    let mut r = h.w.mcp(h.project.path());
    mcp_probe(
        seen,
        &mut r,
        "rdy_session",
        "rdy_session",
        session("hook-r", "reader"),
    );
    let mut w = h.w.mcp(h.project.path());
    mcp_probe(
        seen,
        &mut w,
        "rdy_session",
        "rdy_session",
        session("hook-w", "writer"),
    );

    // checks: a warned code check, a cited one, one at a HEAD the checkout no longer has, a
    // warned edit check, a refused form, and a reader's check
    let message = "feat: change\n";
    let cited = format!("feat: change\n\nImplements: {}\n", h.decision);
    let code_check = |head: &str, paths: Value, message: &str| {
        json!({"op": "check", "kind": "code", "repo": "app", "checkout": checkout,
               "head": head, "paths": paths, "message": message})
    };
    let zero = "0".repeat(40);
    for args in [
        code_check(&head, json!(["src/anchored.rs", "src/plain.rs"]), message),
        code_check(&head, json!(["src/anchored.rs"]), &cited),
        code_check(&zero, json!(["src/anchored.rs"]), message),
        json!({"op": "check", "kind": "edit", "paths": [doc_text]}),
        json!({"op": "check", "kind": "edit", "pathz": [doc_text]}),
    ] {
        mcp_probe(seen, &mut w, "rdy_hook", "rdy_hook check", args);
    }
    mcp_probe(
        seen,
        &mut r,
        "rdy_hook",
        "rdy_hook check",
        json!({"op": "check", "kind": "edit", "paths": [doc_text]}),
    );

    // installs and removes: written, kept and removed, then skipped beside a person's own hook
    // and a settings file that is not JSON; a reader's install is refused
    let code_hook = json!({"kind": "code", "repo": "app"});
    let edit_hook = json!({"kind": "edit", "harness": "claude-code"});
    let with_op = |op: &str, target: &Value| {
        let mut v = target.clone();
        v["op"] = json!(op);
        v
    };
    for target in [&code_hook, &edit_hook] {
        for op in ["install", "install", "remove"] {
            mcp_probe(
                seen,
                &mut w,
                "rdy_hook",
                &format!("rdy_hook {op}"),
                with_op(op, target),
            );
        }
    }
    mcp_probe(
        seen,
        &mut r,
        "rdy_hook",
        "rdy_hook install",
        with_op("install", &code_hook),
    );
    let own = hooks.join("commit-msg");
    std::fs::create_dir_all(&hooks).expect("the hooks folder");
    std::fs::write(&own, "#!/bin/sh\nexit 0\n").expect("the person's own hook");
    let settings = root.join(".claude").join("settings.local.json");
    std::fs::create_dir_all(settings.parent().unwrap()).expect("the settings folder");
    std::fs::write(&settings, "not json").expect("a settings file that is not JSON");
    for target in [&code_hook, &edit_hook] {
        for op in ["install", "remove"] {
            let reply = mcp_probe(
                seen,
                &mut w,
                "rdy_hook",
                &format!("rdy_hook {op}"),
                with_op(op, target),
            );
            assert_eq!(
                ok_of(&reply)["warnings"][0]["code"],
                "W_HOOK_CONFLICT",
                "{reply:?}"
            );
        }
    }
    std::fs::remove_file(&own).expect("drop the person's hook");
    std::fs::remove_file(&settings).expect("drop the settings file");
    drop((r, w));
    h.w.stop(h.project.path());
}

/// The project of the vector probes (D-Y1WEY, D-0ZPAP), landed, tagged `v1.0.0` and landed
/// again. Section One of doc `vec-alpha` holds two sources that share words and the link target
/// `$t` with the claims of doc `vec-beta`, so their briefing lists two rows for each source, each
/// neighbor once, with words and links, sorted together. Doc `vec-many` holds 501 claims, more than 20, so its briefing
/// scores none and counts 501 skipped sources. Returns the project, the addresses of section One and
/// of `vec-many`'s section, and a budget whose first page shows some vector rows and cuts the
/// rest (`omitted.vector_neighbors`).
fn vector_project() -> (tempfile::TempDir, String, String, usize) {
    let (dir, mut r) = project();
    let mut ops = vec![
        json!({"op": "create", "type": "doc", "id": "$g", "fields": {"name": "vec-gamma", "title": "Gamma", "doc_type": "overview"}}),
        json!({"op": "create", "type": "prose", "id": "$t", "parent": "$g", "body": "The shared target."}),
        json!({"op": "create", "type": "doc", "id": "$a", "fields": {"name": "vec-alpha", "title": "Alpha", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$sa", "parent": "$a", "fields": {"title": "One"}}),
        json!({"op": "create", "type": "claim", "id": "$c1", "parent": "$sa", "body": "Zebras graze near the walrus colony.", "links": {"describes": [{"target": "$t"}]}}),
        json!({"op": "create", "type": "claim", "id": "$c2", "parent": "$sa", "body": "Otters swim past the moose herd.", "links": {"describes": [{"target": "$t"}]}}),
        json!({"op": "create", "type": "doc", "id": "$b", "fields": {"name": "vec-beta", "title": "Beta", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$sb", "parent": "$b", "fields": {"title": "Two"}}),
        json!({"op": "create", "type": "claim", "id": "$t1", "parent": "$sb", "body": "Zebras graze by the walrus colony.", "links": {"describes": [{"target": "$t"}]}}),
        json!({"op": "create", "type": "claim", "id": "$t2", "parent": "$sb", "body": "Otters swim by the moose herd.", "links": {"describes": [{"target": "$t"}]}}),
        json!({"op": "create", "type": "claim", "id": "$t3", "parent": "$sb", "body": "The walrus colony and the moose herd."}),
        json!({"op": "create", "type": "claim", "id": "$t4", "parent": "$sb", "body": "Otters swim past the herd."}),
        json!({"op": "create", "type": "claim", "id": "$t5", "parent": "$sb", "body": "Zebras graze near the colony."}),
        json!({"op": "create", "type": "doc", "id": "$m", "fields": {"name": "vec-many", "title": "Many", "doc_type": "overview"}}),
        json!({"op": "create", "type": "section", "id": "$sm", "parent": "$m", "fields": {"title": "Rows"}}),
        json!({"op": "create", "type": "term", "id": "$e", "parent": "$sm", "fields": {"name": "Inventory"}, "body": "Holds the lots."}),
    ];
    // each describes the term, so no claim adds a coverage issue past the briefing's cap
    for k in 0..501 {
        ops.push(json!({"op": "create", "type": "claim", "parent": "$sm", "body": format!("Entry lot{k} holds."),
            "links": {"describes": [{"target": "$e"}]}}));
    }
    let w = rdy_qa::fixtures::write(&mut r, "vec", Value::Array(ops)).expect("write the vectors");
    rdy_qa::fixtures::land(&mut r, "vec").expect("land the vectors");
    r.tag(&rdy_qa::fixtures::approver(), "v1.0.0", None, None)
        .expect("tag the vectors");
    // a later landing: the tag is a past landing, and a briefing there has no vector advice
    rdy_qa::fixtures::write(
        &mut r,
        "later",
        json!([{"op": "create", "type": "doc", "fields": {"name": "vec-delta", "title": "Delta", "doc_type": "overview"}}]),
    )
    .expect("write later");
    rdy_qa::fixtures::land(&mut r, "later").expect("land later");
    let address = format!("{}#one", w.created["$a"]);
    let cov = rdy_engine::brief::Coverage {
        ids: vec![address.clone()],
        path: None,
    };
    let full = r
        .read()
        .brief(&Scope::Canon, &cov, Some(1_000_000))
        .expect("brief section One");
    assert!(full.vector_neighbors.len() >= 4, "rows of both sources");
    // the budgets whose first page shows some rows and cuts the rest; the largest one
    let cuts: Vec<usize> = (1..4_000)
        .filter(|max| {
            let b = r
                .read()
                .brief(&Scope::Canon, &cov, Some(*max))
                .expect("a page");
            !b.vector_neighbors.is_empty() && b.omitted.contains_key("vector_neighbors")
        })
        .collect();
    assert!(!cuts.is_empty(), "some budget cuts the vector rows");
    let many = format!("{}#rows", w.created["$m"]);
    r.close().expect("close");
    std::fs::write(dir.path().join(".rdy/local.yaml"), "actor: human:qa\n").expect("the person");
    (dir, address, many, *cuts.last().unwrap())
}

/// One briefing on a surface: target, scope, budget and cursor in, the reply's JSON out.
type BriefCall<'a> = dyn FnMut(&str, Option<&str>, Option<usize>, Option<&str>) -> Value + 'a;

/// The vector probes of one surface: the rows of two sources with words and links, a cut first
/// page and the rest, a briefing of more than 20 sources, and a past landing with no rows. `brief` runs
/// one briefing (target, scope, budget, cursor) and returns its JSON.
fn vector_probes(address: &str, many: &str, cut: usize, brief: &mut BriefCall<'_>) {
    let full = brief(address, None, None, None);
    let rows = full["vector_neighbors"]
        .as_array()
        .unwrap_or_else(|| panic!("vector rows: {full}"));
    let fors: std::collections::BTreeSet<&str> =
        rows.iter().filter_map(|v| v["for"].as_str()).collect();
    assert_eq!(fors.len(), 2, "rows of both sources: {full}");
    for f in &fors {
        let n = rows.iter().filter(|v| v["for"].as_str() == Some(f)).count();
        assert!(n <= 2, "at most two rows for {f}: {full}");
    }
    let blocks: std::collections::BTreeSet<&str> =
        rows.iter().filter_map(|v| v["block"].as_str()).collect();
    assert_eq!(blocks.len(), rows.len(), "each neighbor once: {full}");
    assert!(
        rows.iter()
            .any(|v| !v["links"].as_array().unwrap().is_empty())
    );
    let scores: Vec<f64> = rows.iter().map(|v| v["score"].as_f64().unwrap()).collect();
    assert!(
        scores.windows(2).all(|w| w[0] >= w[1]),
        "one order: {scores:?}"
    );
    assert!(full.get("vector_neighbors_skipped").is_none(), "{full}");
    let first = brief(address, None, Some(cut), None);
    assert!(
        first["omitted"]["vector_neighbors"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "{first}"
    );
    if let Some(next) = first["next"].as_str() {
        brief(address, None, Some(cut), Some(next));
    }
    let skipped = brief(many, None, None, None);
    assert_eq!(skipped["vector_neighbors_skipped"], json!(501), "{skipped}");
    assert!(skipped.get("vector_neighbors").is_none(), "{skipped}");
    // a past landing has no rows and no count (the command line has no such scope)
    let old = brief(address, Some("tag:v1.0.0"), None, None);
    if !old.is_null() {
        assert!(old["base"]["token"].is_string(), "{old}");
        assert!(old.get("vector_neighbors").is_none(), "{old}");
        assert!(old.get("vector_neighbors_skipped").is_none(), "{old}");
    }
}

fn mcp_vector_probes(seen: &mut Seen) {
    let (dir, address, many, cut) = vector_project();
    let mut c = isolated_mcp(dir.path());
    let who = json!({"actor": "agent:vectors", "run": "vectors", "role": "writer"});
    mcp_probe(seen, &mut c, "rdy_session", "rdy_session", who);
    vector_probes(&address, &many, cut, &mut |target, scope, max, page| {
        let args = match page {
            Some(p) => json!({"page": p, "max_tokens": max}),
            None => json!({"ids": [target], "scope": scope, "max_tokens": max}),
        };
        if scope.is_some() {
            // checked, not noted: a past landing's briefing also leaves out its coverage, which
            // would mark `coverage` optional in the shape of every briefing
            let past = ok_of(&c.call("rdy_brief", args));
            assert!(past.is_object(), "a past landing's briefing: {past}");
            return past;
        }
        ok_of(&mcp_probe(seen, &mut c, "rdy_brief", "rdy_brief", args))
    });
    let section = mcp_write_vector_probes(seen, &mut c, &address);
    mcp_relevance_probes(seen, &mut c, &address, &section);
}

/// D-Y1WEY, D-0ZPAP: the vector rows of a write result through MCP. Two claims created in
/// section One list rows `{for, block, score, words, links, doc}` with words and links, at most
/// three each; a write of eleven created claims counts the one past ten as skipped. Returns the
/// section the claims went to.
fn mcp_write_vector_probes(
    seen: &mut Seen,
    c: &mut rdy_qa::mcp::McpClient,
    address: &str,
) -> String {
    let briefed = |c: &mut rdy_qa::mcp::McpClient| {
        let b = ok_of(&c.call("rdy_brief", json!({"ids": [address]})));
        assert!(b["base"]["token"].is_string(), "{b}");
        b
    };
    let b = briefed(c);
    let target = b["vector_neighbors"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|v| v["links"].as_array()?.first()?.as_str().map(str::to_string))
        .expect("a briefing row with a link");
    // the section of the briefing's first source
    let source = b["vector_neighbors"][0]["for"]
        .as_str()
        .expect("a row")
        .to_string();
    let read = ok_of(&c.call("rdy_read", json!({"id": source, "format": "yaml"})));
    let section = read["text"]
        .as_str()
        .and_then(|t| t.lines().find_map(|l| l.trim().strip_prefix("parent: ")))
        .map(|p| p.trim_matches('"').to_string())
        .unwrap_or_else(|| panic!("the source's section: {read}"));
    let reply = mcp_probe(
        seen,
        c,
        "rdy_write",
        "rdy_write",
        json!({"brief": b["base"]["token"], "ops": [
            {"op": "create", "type": "claim", "id": "$n", "parent": section, "body": "Zebras graze near the walrus colony today.", "links": {"describes": [{"target": target}]}},
            {"op": "create", "type": "claim", "id": "$k", "parent": section, "body": "Otters swim past the moose herd today.", "links": {"describes": [{"target": target}]}}
        ]}),
    );
    let w = ok_of(&reply);
    let rows = w["vector_neighbors"]
        .as_array()
        .unwrap_or_else(|| panic!("write rows: {reply:?}"))
        .clone();
    assert!(!rows.is_empty(), "{w}");
    assert!(
        rows.iter()
            .any(|r| !r["links"].as_array().unwrap().is_empty()
                && !r["words"].as_array().unwrap().is_empty()),
        "a row with words and links: {w}"
    );
    let fors: std::collections::BTreeSet<&str> =
        rows.iter().filter_map(|r| r["for"].as_str()).collect();
    assert_eq!(fors.len(), 2, "rows of both created claims: {w}");
    for f in &fors {
        let n = rows.iter().filter(|r| r["for"].as_str() == Some(f)).count();
        assert!(n <= 3, "at most three rows for {f}: {w}");
    }
    assert!(rows.iter().all(|r| r.get("summary").is_none()), "{w}");
    assert!(w.get("vector_neighbors_skipped").is_none(), "{w}");
    let b = briefed(c);
    let ops: Vec<Value> = (0..11)
        .map(|k| json!({"op": "create", "type": "claim", "parent": section, "body": format!("Zebras graze near the colony, herd {k}.")}))
        .collect();
    let w = ok_of(&mcp_probe(
        seen,
        c,
        "rdy_write",
        "rdy_write",
        json!({"brief": b["base"]["token"], "ops": ops}),
    ));
    assert_eq!(w["vector_neighbors_skipped"], json!(1), "{w}");
    let fors: std::collections::BTreeSet<&str> = w["vector_neighbors"]
        .as_array()
        .expect("write rows")
        .iter()
        .filter_map(|r| r["for"].as_str())
        .collect();
    assert!(fors.len() <= 10, "{w}");
    section
}

/// vxs6 (D-76Y9H, D-5VGAS): `sort: relevance` through MCP. Two claims in `section` share their
/// matching line, so one entry carries a `score` and its `also` member its own; a regex or an
/// unknown sort value is refused.
fn mcp_relevance_probes(
    seen: &mut Seen,
    c: &mut rdy_qa::mcp::McpClient,
    address: &str,
    section: &str,
) {
    let b = ok_of(&c.call("rdy_brief", json!({"ids": [address]})));
    let w = ok_of(&c.call(
        "rdy_write",
        json!({"brief": b["base"]["token"], "ops": [
            {"op": "create", "type": "claim", "parent": section, "body": "Walrus pups rest.\nThey sleep on the ice floe all day."},
            {"op": "create", "type": "claim", "parent": section, "body": "Walrus pups rest.\nOften."}
        ]}),
    ));
    assert!(w.is_object(), "the pups: {w}");
    let ranked = ok_of(&mcp_probe(
        seen,
        c,
        "rdy_search",
        "rdy_search relevance",
        json!({"query": "Walrus pups", "sort": "relevance"}),
    ));
    let entry = &ranked["matches"][0];
    assert!(entry["score"].is_number(), "{ranked}");
    assert!(entry["also"][0]["score"].is_number(), "{ranked}");
    for args in [
        json!({"query": "walrus", "sort": "relevance", "regex": true}),
        json!({"query": "walrus", "sort": "score"}),
    ] {
        let reply = mcp_probe(seen, c, "rdy_search", "rdy_search refused", args);
        assert!(
            matches!(reply, rdy_qa::mcp::Reply::ToolError(_)),
            "{reply:?}"
        );
    }
    mcp_like_probes(seen, c, address, section);
}

/// vxs7 (D-76Y9H, D-5VGAS): `like` and `like_text` through MCP. Two tusk claims describe one
/// term; the first is like its twin, whose hit carries `score`, `words` and `links`, and the
/// result echoes the source; a text that names the term finds both. Two sources, a sort with a
/// like mode, a long `like_text` and an unknown `like` id are refused.
fn mcp_like_probes(seen: &mut Seen, c: &mut rdy_qa::mcp::McpClient, address: &str, section: &str) {
    let b = ok_of(&c.call("rdy_brief", json!({"ids": [address]})));
    let w = ok_of(&c.call(
        "rdy_write",
        json!({"brief": b["base"]["token"], "ops": [
            {"op": "create", "type": "term", "id": "$t", "parent": section, "fields": {"name": "Tusk sensor"}, "body": "Senses the water."},
            {"op": "create", "type": "claim", "id": "$a", "parent": section, "body": "Narwhal tusks sense the cold water.", "links": {"describes": [{"target": "$t"}]}},
            {"op": "create", "type": "claim", "parent": section, "body": "Narwhal tusks sense the salt.", "links": {"describes": [{"target": "$t"}]}}
        ]}),
    ));
    let source = w["created"]["$a"]
        .as_str()
        .unwrap_or_else(|| panic!("the tusks: {w}"))
        .to_string();
    let source = source.as_str();
    let like = ok_of(&mcp_probe(
        seen,
        c,
        "rdy_search",
        "rdy_search like",
        json!({"like": source}),
    ));
    assert_eq!(like["like"], json!(source), "{like}");
    let hit = &like["matches"][0];
    assert!(hit["score"].is_number(), "{like}");
    assert!(
        hit["words"].as_array().is_some_and(|w| !w.is_empty()),
        "{like}"
    );
    assert!(
        hit["links"].as_array().is_some_and(|l| !l.is_empty()),
        "{like}"
    );
    let text = ok_of(&mcp_probe(
        seen,
        c,
        "rdy_search",
        "rdy_search like_text",
        json!({"like_text": "A Tusk sensor in narwhal tusks."}),
    ));
    assert!(text["like_text"].is_string(), "{text}");
    assert!(text["total"].as_u64().is_some_and(|n| n >= 2), "{text}");
    for args in [
        json!({"query": "narwhal", "like": source}),
        json!({"like_text": "narwhal", "sort": "relevance"}),
        json!({"like_text": "w".repeat(16_385)}),
        json!({"like": "c-ZZZZZ"}),
    ] {
        let reply = mcp_probe(seen, c, "rdy_search", "rdy_search like refused", args);
        assert!(
            matches!(reply, rdy_qa::mcp::Reply::ToolError(_)),
            "{reply:?}"
        );
    }
}

fn cli_vector_probes(seen: &mut Seen, env: &[(String, String)]) {
    let (dir, address, many, cut) = vector_project();
    vector_probes(&address, &many, cut, &mut |target, scope, max, page| {
        if scope.is_some() || page.is_some() {
            // the command line briefs a block in canon, one page
            return Value::Null;
        }
        let budget = max.map(|m| m.to_string());
        let mut args = vec!["brief", target];
        if let Some(b) = &budget {
            args.extend(["--max-tokens", b]);
        }
        cli_probe(seen, dir.path(), env, "brief", &args)
    });
}

/// vxs8 (D-76Y9H, D-5VGAS): the three search modes at the command line, in a project of their
/// own: two tusk claims describe one term. `--sort relevance` scores each hit; `--like` the
/// first finds its twin, whose hit carries `score`, `words` and `links`, and the result echoes
/// the source; a `--like-text` that names the term finds both. Two sources, a sort with a like
/// mode, a long `--like-text` and an unknown `--like` id are refused.
fn cli_search_mode_probes(seen: &mut Seen, env: &[(String, String)]) {
    let (dir, mut r) = project();
    let w = rdy_qa::fixtures::write(
        &mut r,
        "tusks",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "tusks", "title": "Tusks", "doc_type": "overview"}},
            {"op": "create", "type": "term", "id": "$t", "parent": "$d", "fields": {"name": "Tusk sensor"}, "body": "Senses the water."},
            {"op": "create", "type": "claim", "id": "$a", "parent": "$d", "body": "Narwhal tusks sense the cold water.", "links": {"describes": [{"target": "$t"}]}},
            {"op": "create", "type": "claim", "parent": "$d", "body": "Narwhal tusks sense the salt.", "links": {"describes": [{"target": "$t"}]}}
        ]),
    )
    .expect("write the tusks");
    rdy_qa::fixtures::land(&mut r, "tusks").expect("land the tusks");
    r.close().expect("close");
    std::fs::write(dir.path().join(".rdy/local.yaml"), "actor: human:qa\n").expect("the person");
    let dir = dir.path();
    let source = w.created["$a"].clone();
    let ranked = cli_probe(
        seen,
        dir,
        env,
        "search relevance",
        &["search", "Narwhal tusks", "--sort", "relevance"],
    );
    assert!(ranked["matches"][0]["score"].is_number(), "{ranked}");
    // a hit with a score, shared words and a shared link
    let linked = |v: &Value| {
        v["matches"].as_array().is_some_and(|m| {
            m.iter().any(|hit| {
                hit["score"].is_number()
                    && hit["words"].as_array().is_some_and(|w| !w.is_empty())
                    && hit["links"].as_array().is_some_and(|l| !l.is_empty())
            })
        })
    };
    let like = cli_probe(
        seen,
        dir,
        env,
        "search like",
        &["search", "--like", &source],
    );
    assert_eq!(like["like"], json!(source), "{like}");
    assert!(linked(&like), "{like}");
    let text = cli_probe(
        seen,
        dir,
        env,
        "search like_text",
        &["search", "--like-text", "A Tusk sensor in narwhal tusks."],
    );
    assert!(text["like_text"].is_string(), "{text}");
    assert!(text["total"].as_u64().is_some_and(|n| n >= 2), "{text}");
    assert!(linked(&text), "{text}");
    let long = "w".repeat(16_385);
    for args in [
        vec!["search", "narwhal", "--like", &source],
        vec!["search", "--like-text", "narwhal", "--sort", "relevance"],
        vec!["search", "--like-text", &long],
        vec!["search", "--like", "c-ZZZZZ"],
    ] {
        let refused = cli_probe(seen, dir, env, "search like refused", &args);
        assert!(refused["code"].is_string(), "{args:?}: {refused}");
    }
}

/// D-1JVRB: one `markdown` write that creates, updates, moves and deletes, with a local link in
/// its new text for an `unmapped` row, in a project of its own. Its reply is the normal write
/// reply and one field more, so only that field joins the `rdy_write` shape.
fn mcp_markdown_write_probe(seen: &mut Seen) {
    let (d, mut r) = project();
    rdy_qa::fixtures::write(
        &mut r,
        "notes",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "notes", "title": "Notes", "doc_type": "overview"}},
            {"op": "create", "type": "prose", "parent": "$d", "body": "First paragraph."},
            {"op": "create", "type": "prose", "parent": "$d", "body": "Second paragraph."},
            {"op": "create", "type": "prose", "parent": "$d", "body": "Third paragraph."},
            {"op": "create", "type": "prose", "parent": "$d", "body": "Fourth paragraph."}
        ]),
    )
    .expect("write the notes");
    rdy_qa::fixtures::land(&mut r, "notes").expect("land the notes");
    r.close().expect("close");
    let mut c = isolated_mcp(d.path());
    let who = json!({"actor": "agent:markdown", "run": "markdown", "role": "writer"});
    let session = c.call("rdy_session", who);
    assert!(session.is_ok(), "the writer session opens");
    let read = ok_of(&c.call(
        "rdy_read",
        json!({"id": "notes", "format": "markdown", "max_tokens": 100_000}),
    ));
    let text = read["text"]
        .as_str()
        .unwrap_or_else(|| panic!("the notes: {read}"));
    let doc = text
        .lines()
        .next()
        .and_then(|l| l.rsplit_once("{#"))
        .map(|(_, id)| id.trim_end_matches('}'))
        .expect("the title line's anchor");
    let block = |words: &str| {
        let line = text.lines().find(|l| l.ends_with(words));
        format!("{}\n\n", line.unwrap_or_else(|| panic!("{words}: {text}")))
    };
    let (first, third, fourth) = (
        block("First paragraph."),
        block("Third paragraph."),
        block("Fourth paragraph."),
    );
    // one deleted, one moved to the front, one changed and one new
    let changed = first.replace("First paragraph.", "First paragraph, changed.");
    let sent = text.replace(&third, "").replace(&fourth, "").replace(
        &first,
        &format!("{fourth}{changed}See [x](./other.md).\n\n"),
    );
    let brief = ok_of(&c.call("rdy_brief", json!({"ids": [doc]})));
    let reply = ok_of(&c.call(
        "rdy_write",
        json!({
            "ops": [{"op": "markdown", "id": doc, "markdown": sent}],
            "brief": brief["base"]["token"],
        }),
    ));
    let report = &reply["markdown"];
    for list in ["creates", "updates", "moves", "deletes", "unmapped"] {
        assert!(
            report[list].as_array().is_some_and(|a| !a.is_empty()),
            "{list}: {reply}"
        );
    }
    let ok = &mut seen.0.get_mut("rdy_write").expect("the write probes")["ok"];
    for key in reply.as_object().expect("the write reply").keys() {
        assert!(
            key == "markdown" || !ok[key].is_null() || !ok[format!("{key}?")].is_null(),
            "`{key}` is in no other write reply: {reply}"
        );
    }
    ok["markdown?"] = shape(report);
}

fn mcp_row() -> Value {
    use rdy_qa::mcp::Reply;
    let rich = rich_project();
    let mut seen = Seen::default();
    mcp_probes(&rich, &mut seen);
    mcp_publication_probes(&mut seen);
    mcp_review_probes(&mut seen);
    mcp_links_probes(&mut seen);
    mcp_hook_probes(&mut seen);
    mcp_export_probes(&mut seen);
    mcp_clone_probes(&mut seen);
    mcp_port_probes(&mut seen);
    mcp_vector_probes(&mut seen);
    mcp_markdown_write_probe(&mut seen);
    let (d, r) = rdy_qa::fixtures::project();
    drop(r);
    let mut c = isolated_mcp(d.path());
    // D-6XAC2: the listing shows compact schemas; the accepted inputs are the full help's
    let mut tools = c.full_tools();
    tools.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    assert!(tools.len() > 20, "the server lists its tools");
    fn sort_required(v: &mut Value) {
        match v {
            Value::Object(m) => {
                for (k, x) in m.iter_mut() {
                    if k == "required"
                        && let Some(a) = x.as_array_mut()
                    {
                        a.sort_by_key(|e| e.as_str().map(str::to_string));
                    }
                    sort_required(x);
                }
            }
            Value::Array(a) => a.iter_mut().for_each(sort_required),
            _ => {}
        }
    }
    let mut schemas = Map::new();
    for t in &mut tools {
        sort_required(t);
        let name = t["name"].as_str().expect("tool name").to_string();
        schemas.insert(name, json!({"input_schema": t["inputSchema"]}));
    }
    // every tool is probed or listed with a reason, and not both
    let probed: std::collections::BTreeSet<String> = seen
        .0
        .keys()
        .map(|l| l.split(' ').next().unwrap_or_default().to_string())
        .collect();
    for (tool, _) in MCP_NOT_CAPTURED {
        assert!(schemas.contains_key(*tool), "{tool} is not a tool");
        assert!(
            !probed.contains(*tool),
            "{tool} is probed and listed as not captured"
        );
    }
    for name in schemas.keys() {
        assert!(
            probed.contains(name) || MCP_NOT_CAPTURED.iter().any(|(t, _)| t == name),
            "{name} is neither probed nor listed in MCP_NOT_CAPTURED"
        );
    }
    // the refusal envelope: a tool error holds code, message and fix
    let refusal = match c.call("rdy_context", json!({"id": "c-ZZZZZ"})) {
        Reply::ToolError(v) => shape(&v),
        other => panic!("an unknown block is a tool error: {:?}", other.is_ok()),
    };
    drop(c);
    // a fabricated request is no request (E_REVIEW_STALE whatever the verdict), and `check` is
    // an unknown check
    let mut rv = isolated_mcp(d.path());
    let opened = rv.call(
        "rdy_session",
        json!({"actor": "agent:qa", "run": "qa", "role": "reviewer"}),
    );
    assert!(opened.is_ok(), "the reviewer session opens");
    let mut refusals = Map::new();
    for verdict in ["pass", "concern", "fail"] {
        let args =
            json!({"request": "rq-000000000000", "case_hash": "0".repeat(64), "verdict": verdict});
        refusals.insert(
            format!("rdy_review_submit {verdict}"),
            refusal_of(rv.call("rdy_review_submit", args)),
        );
    }
    refusals.insert(
        "rdy_review_next check".into(),
        refusal_of(rv.call("rdy_review_next", json!({"kind": "check"}))),
    );
    let not_captured: Map<String, Value> = MCP_NOT_CAPTURED
        .iter()
        .map(|(t, why)| ((*t).to_string(), json!(why)))
        .collect();
    let ops_not_probed: Map<String, Value> = MCP_OPS_NOT_PROBED
        .iter()
        .map(|(t, why)| ((*t).to_string(), json!(why)))
        .collect();
    json!({
        "sources": ["rdy mcp tools/list", "tools/call against a seeded project"],
        "tool_names": tools.iter().map(|t| t["name"].clone()).collect::<Vec<_>>(),
        "tools": schemas,
        "result_fields": seen.into_value(),
        "result_fields_not_captured": not_captured,
        "ops_not_probed": ops_not_probed,
        "carried_value_refusals": refusals,
        "kungfu_counts": kungfu_counts_row(),
        "claim_meta": claim_meta_row(),
        "refusal_envelope": refusal,
        "refusal_error_rows": rdy_mcp::tools::ERROR_ROWS.iter().map(|(c, _, _)| *c).collect::<Vec<_>>(),
    })
}

// ---- errors and warnings ----

/// The refusal a normal open of a seeded follower gets, with its repo id named by the row's word.
fn follower_refusal() -> Value {
    let d = tempfile::tempdir().expect("a directory");
    let r = rdy_engine::Rdy::init(&d.path().join("p"), "rdy-standard").expect("a project");
    let dump = d.path().join("p.rdydump");
    r.read().dump(&dump).expect("a dump");
    let repo = r.store().repo_id().expect("a repo id").expect("a repo id");
    r.close().expect("a close");
    let follower = d.path().join("f");
    rdy_engine::follower::seed(&dump, &follower).expect("a seed");
    let e = rdy_engine::Rdy::open(&follower)
        .err()
        .expect("a follower refuses a normal open");
    json!({
        "code": e.code,
        "message": e.message.replace(&repo.to_string(), "<repo id>"),
        "fix": e.fix,
    })
}

/// Every `E_` and `W_` code constant in the sources, and every `_FIX` and `_MESSAGE` template
/// constant, by scanning the crates' source text.
/// The pattern of a string constant: its name and its quoted text.
pub(super) fn template_regex() -> Regex {
    Regex::new(
        r#"(?s)const\s+([A-Z][A-Z0-9_]*)\s*:\s*&(?:'static\s+)?str\s*=\s*("(?:[^"\\]|\\.)*")\s*;"#,
    )
    .expect("a valid pattern")
}

/// The template constants that two product files already name with different text when the
/// Release 1 contract was captured. The released row `errors_warnings.templates` holds the text of
/// the file that sorts last, so these pairs stay as they are; a constant of any other name that two
/// files share with different text is refused (rpl34): the later file would shadow the earlier text
/// in the contract and hide a change to it.
pub(super) const RELEASED_SHARED_TEMPLATES: [&str; 2] = ["LIMIT_FIX", "WALK_FIX"];

/// The template constants (`*_FIX`, `*_MESSAGE`) of the product files `sources` (path, product
/// text; in path order), by name. A name that two files share with the same text is one entry; a
/// name they share with different text is an error that names both files, unless
/// [`RELEASED_SHARED_TEMPLATES`] lists it, and then the last file's text stands as released.
pub(super) fn collect_templates(
    sources: &[(String, String)],
    consts: &Regex,
) -> Result<BTreeMap<String, String>, String> {
    let mut out: BTreeMap<String, (String, String)> = BTreeMap::new();
    for (file, product) in sources {
        for m in consts.captures_iter(product) {
            let (name, value) = (m[1].to_string(), m[2].to_string());
            if !(name.ends_with("_FIX") || name.ends_with("_MESSAGE")) {
                continue;
            }
            if let Some((was, text)) = out.get(&name)
                && *text != value
                && !RELEASED_SHARED_TEMPLATES.contains(&name.as_str())
            {
                return Err(format!(
                    "the template {name} is a constant of {was} and of {file} with different text: rename one, so the contract keeps both"
                ));
            }
            out.insert(name, (file.clone(), value));
        }
    }
    Ok(out.into_iter().map(|(n, (_, v))| (n, v)).collect())
}

fn errors_row() -> Value {
    let consts = template_regex();
    let mut codes: BTreeMap<String, String> = BTreeMap::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).expect("read the sources") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = vec![];
    for krate in std::fs::read_dir(workspace_root().join("crates")).expect("crates") {
        let src = krate.expect("crate").path().join("src");
        if src.is_dir() {
            walk(&src, &mut files);
        }
    }
    files.sort();
    let mut sources: Vec<(String, String)> = vec![];
    for f in files {
        // test modules and the QA crate are not product text
        if f.components().any(|c| c.as_os_str() == "rdy-qa") {
            continue;
        }
        let text = std::fs::read_to_string(&f).expect("read a source file");
        let rel = f
            .strip_prefix(workspace_root())
            .unwrap_or(&f)
            .to_string_lossy()
            .replace('\\', "/");
        sources.push((rel, product_text(&text)));
    }
    let templates = collect_templates(&sources, &consts).unwrap_or_else(|e| panic!("{e}"));
    for (_, product) in &sources {
        for m in consts.captures_iter(product) {
            let (name, value) = (m[1].to_string(), m[2].to_string());
            let template = name.ends_with("_FIX") || name.ends_with("_MESSAGE");
            if (name.starts_with("E_") || name.starts_with("W_")) && !template {
                codes.insert(name, value);
            }
        }
    }
    assert!(
        codes.len() > 80 && templates.len() > 10,
        "the sources hold the registry: {} codes, {} templates",
        codes.len(),
        templates.len()
    );
    // the registered rows rdy_schema reports, in their order
    let rows: Vec<Value> = rdy_mcp::tools::ERROR_ROWS
        .iter()
        .map(|(code, when, fix)| json!([code, when, fix]))
        .collect();
    // the envelope of an error value
    let e = rdy_engine::RdyError::new(rdy_engine::E_BAD_INPUT, "message", "fix");
    let envelope = shape(&serde_json::to_value(&e).expect("an error serializes"));
    json!({
        "sources": ["crates/*/src error and warning constants", "rdy_mcp::tools::ERROR_ROWS", "rdy_engine::RdyError"],
        "codes": codes,
        "templates": templates,
        "error_rows": rows,
        "envelope": envelope,
        // hfp5 (D-99CWC): the refusals of a fork at a tag, each with the code, message and fix
        "fork_at": super::release_hub_forks_contract::fork_probe().errors.clone(),
        // hub ports: the stages of a make and of a take in the order they run, with the result
        // of a pair of faults at two stages; and each refusal by cause
        "port_check_order": super::release_hub_ports_contract::check_order(),
        "port_refusals": super::release_hub_ports_contract::refusals(),
        "follower_refusal": follower_refusal(),
        "daemon_build_warning": rdy_mcp::server::DaemonBuildWarning {
            version: "1.2.3".into(),
            daemon_build: "0123456789abcdef".into(),
            client_build: "fedcba9876543210".into(),
        }
        .to_json(),
        "redaction_warning": {
            "copies": rdy_engine::W_REDACTION_COPIES_MESSAGE,
            "inventory": rdy_engine::W_REDACTION_INVENTORY_MESSAGE,
            "quotes": rdy_engine::W_REDACTION_QUOTES_MESSAGE,
            "reuse": rdy_engine::W_REDACTION_REUSE_MESSAGE,
            "quarantine": rdy_engine::W_REDACTION_QUARANTINE_MESSAGE,
            "secret": rdy_engine::W_REDACTION_SECRET_MESSAGE,
        },
    })
}

// ---- config ----

/// relc5: `rdy config` lists every key of the table. One project with nothing set but the
/// defaults, and one with values at each level and a populated `remotes` group, each run as
/// text and as JSON, with and without `--show-origin`. The paths are normalized.
fn config_listing() -> Value {
    let run = |dir: &Path, env: &[(String, String)], paths: &[&Path], args: &[&str]| -> Value {
        let (code, out, err) = rdy_in(dir, env, args);
        assert_eq!(code, 0, "{args:?}: {out}{err}");
        let text = normalize(&out, paths);
        if args.contains(&"--json") {
            serde_json::from_str(&text).expect("json rows")
        } else {
            json!(text)
        }
    };
    let capture = |dir: &Path, env: &[(String, String)], paths: &[&Path]| -> Value {
        json!({
            "text": run(dir, env, paths, &["config"]),
            "text_show_origin": run(dir, env, paths, &["config", "--show-origin"]),
            "json": run(dir, env, paths, &["--json", "config"]),
            "json_show_origin": run(dir, env, paths, &["--json", "config", "--show-origin"]),
        })
    };
    let (d, r) = project();
    drop(r);
    let (cfg, env) = rdy_qa::fixtures::human_env("human:qa");
    let paths = [d.path(), cfg.path()];
    let defaults = capture(d.path(), &env, &paths);
    let append = |path: PathBuf, text: &str| {
        let mut t = std::fs::read_to_string(&path).unwrap_or_default();
        t.push_str(text);
        std::fs::write(path, t).expect("write config");
    };
    append(d.path().join(".rdy.yaml"), "propose:\n  changes: 7\n");
    append(
        config_levels::local_path(d.path()),
        "signing:\n  sign: always\nremotes:\n  origin: {url: \"https://hub.example.com/team\", mode: share}\n",
    );
    append(
        cfg.path().join("rdy/config.yaml"),
        "views:\n  idle_days: 4\n",
    );
    let configured = capture(d.path(), &env, &paths);
    json!({"defaults": defaults, "configured": configured})
}

fn config_row() -> Value {
    let keys: Vec<Value> = config_levels::KEY_LEVELS
        .iter()
        .map(|k| {
            json!({
                "key": k.key,
                "levels": k.levels.iter().map(|l| serde_json::to_value(l).unwrap()).collect::<Vec<_>>(),
                "type": format!("{:?}", k.ty),
                "default": k.default,
            })
        })
        .collect();
    assert!(!keys.is_empty());
    // an unknown key warns and the project still opens
    let (d, r) = project();
    drop(r);
    let cfg = d.path().join(".rdy.yaml");
    let mut text = std::fs::read_to_string(&cfg).expect("config");
    text.push_str("bogus_key: 1\n");
    std::fs::write(&cfg, &text).expect("write config");
    let warnings: Vec<Value> = config_levels::config_warnings(d.path(), None)
        .iter()
        .map(|w| {
            json!({
                "code": w.code,
                "message": normalize(&w.message, &[d.path()]),
                "fix": normalize(&w.fix, &[d.path()]),
            })
        })
        .collect();
    assert!(
        warnings.iter().any(|w| w["code"] == "W_CONFIG_UNKNOWN"),
        "an unknown key warns: {warnings:?}"
    );
    // a doc file a person edits refuses an unknown key
    let doc = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        doc.path().join("page.yaml"),
        "- id: d-AAAAA\n  type: doc\n  order: a0\n  fields:\n    title: Page\n    doc_type: page\n  bogus: 1\n",
    )
    .expect("write a doc");
    let (cfgdir, env) = rdy_qa::fixtures::human_env("human:qa");
    let (code, out, err) = rdy_in(
        d.path(),
        &env,
        &[
            "--json",
            "check",
            doc.path().join("page.yaml").to_str().unwrap(),
        ],
    );
    drop(cfgdir);
    let body = if out.trim().is_empty() {
        err.trim()
    } else {
        out.trim()
    };
    let refusal: Value = serde_json::from_str(&normalize(body, &[doc.path(), d.path()]))
        .unwrap_or(json!({"text": normalize(body, &[doc.path(), d.path()])}));
    json!({
        "sources": ["rdy_engine::config_levels::KEY_LEVELS", "config_warnings", "rdy check"],
        "project_file": config_levels::PROJECT_FILE,
        "local_file": config_levels::LOCAL_FILE,
        "keys": keys,
        "listing": config_listing(),
        "propose_cadences": config_levels::PROPOSE_CADENCES,
        "sign_modes": config_levels::SIGN_MODES,
        "unknown_key_warning": warnings,
        "editable_file_unknown_key": {"exit": code, "reply": refusal},
    })
}

// ---- schema packs ----

fn packs_row() -> Value {
    let set = PackSet::with_builtin();
    let std_pack = set
        .resolve("rdy-standard")
        .expect("the built-in pack resolves");
    let pack_json = serde_json::to_value(&std_pack).expect("a pack serializes");
    let bad_key = PackSet::default()
        .add_yaml("name: x\nversion: \"1\"\nbogus: 1\n")
        .expect_err("an unknown pack key is refused")
        .to_string();
    let bad_field = PackSet::default()
        .add_yaml(
            "name: x\nversion: \"1\"\nblock_types:\n  t:\n    prefix: t\n    fields:\n      f:\n        kind: nope\n",
        )
        .expect_err("an unknown field kind is refused")
        .to_string();
    let duplicate = {
        let mut s = PackSet::with_builtin();
        s.add_yaml_from("name: rdy-standard\nversion: \"9\"\n", "x.yaml")
            .expect_err("a taken name is refused")
            .to_string()
    };
    // nb3 (D-YXBXH, O6): a pack that sets every coverage key, the level setting's default, and
    // the two refusals at its edges
    let coverage_pack = {
        let mut s = PackSet::with_builtin();
        s.add_yaml(
            "name: probe\nversion: \"1\"\nextends: rdy-standard\ncoverage:\n  weights: {governed: 2}\n  dismissed_weight: 25\n  drift_threshold: 70\n  max_docs_per_level: 12\n",
        )
        .expect("a pack with every coverage key parses");
        s.resolve("probe").expect("it resolves")
    };
    let level_refusal = |n: u32| {
        let mut s = PackSet::with_builtin();
        s.add_yaml(&format!(
            "name: probe\nversion: \"1\"\nextends: rdy-standard\ncoverage:\n  max_docs_per_level: {n}\n"
        ))
        .expect("the key parses");
        s.resolve("probe")
            .expect_err("a level outside 1 to 100000 is refused")
            .to_string()
    };
    let pack_keys: Vec<String> = pack_json.as_object().unwrap().keys().cloned().collect();
    // rtc1 (D-ZSRBN): the policy field `rules_from_chat`: absent reads land, both values, and the
    // two refusals of a value outside the field
    let policy_probe = |value: Option<rdy_model::FieldValue>| -> Value {
        let mut block = rdy_model::Block {
            id: BlockId::parse("ap-APQ01").expect("a policy id"),
            block_type: rdy_schema::policy::POLICY_TYPE.to_string(),
            parent: Some(BlockId::parse("d-D0C11").expect("a doc id")),
            order: "V".to_string(),
            fields: rdy_schema::policy::template_fields(),
            body: String::new(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        };
        if let Some(v) = value {
            block.fields.insert("rules_from_chat".to_string(), v);
        }
        let mut doc = block.clone();
        doc.id = BlockId::parse("d-D0C11").expect("a doc id");
        doc.block_type = "doc".to_string();
        doc.parent = None;
        doc.fields = [("name", "plan"), ("title", "Plan"), ("doc_type", "page")]
            .into_iter()
            .map(|(k, v)| (k.to_string(), rdy_model::FieldValue::Str(v.to_string())))
            .collect();
        let issues: Vec<Value> = rdy_schema::validate_block(&std_pack, &block, Some(&doc))
            .into_iter()
            .map(|i| json!([i.code, i.message, i.fix]))
            .collect();
        let read = rdy_schema::policy::policy_fields(&std_pack, &block)
            .map(|f| f.rules_from_chat.as_str());
        json!({"issues": issues, "reads": read})
    };
    let text = |s: &str| Some(rdy_model::FieldValue::Str(s.to_string()));
    // rfr1 (D-3VVNC): the section field `collapsed`: optional, a boolean, and the refusal of
    // another kind
    let collapsed_probe = |value: Option<rdy_model::FieldValue>| -> Value {
        let field = |k: &str, v: &str| (k.to_string(), rdy_model::FieldValue::Str(v.to_string()));
        let doc = rdy_model::Block {
            id: BlockId::parse("d-D0C11").expect("a doc id"),
            block_type: "doc".to_string(),
            parent: None,
            order: "V".to_string(),
            fields: [
                field("name", "plan"),
                field("title", "Plan"),
                field("doc_type", "page"),
            ]
            .into_iter()
            .collect(),
            body: String::new(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        };
        let mut section = doc.clone();
        section.id = BlockId::parse("s-SECT1").expect("a section id");
        section.block_type = "section".to_string();
        section.parent = Some(doc.id.clone());
        section.fields = [field("title", "Goals")].into_iter().collect();
        if let Some(v) = value {
            section.fields.insert("collapsed".to_string(), v);
        }
        let issues: Vec<Value> = rdy_schema::validate_block(&std_pack, &section, Some(&doc))
            .into_iter()
            .map(|i| json!([i.code, i.message, i.fix]))
            .collect();
        json!(issues)
    };
    // rfr2 (D-6PR3Y): a figure's dark image and its media type, as one optional pair
    let figure_dark_probe = |dark_blob: Option<rdy_model::FieldValue>,
                             dark_media_type: Option<&str>|
     -> Value {
        let field = |k: &str, v: &str| (k.to_string(), rdy_model::FieldValue::Str(v.to_string()));
        let doc = rdy_model::Block {
            id: BlockId::parse("d-D0C11").expect("a doc id"),
            block_type: "doc".to_string(),
            parent: None,
            order: "V".to_string(),
            fields: [
                field("name", "plan"),
                field("title", "Plan"),
                field("doc_type", "page"),
            ]
            .into_iter()
            .collect(),
            body: String::new(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        };
        let mut figure = doc.clone();
        figure.id = BlockId::parse("fg-F1G01").expect("a figure id");
        figure.block_type = "figure".to_string();
        figure.parent = Some(doc.id.clone());
        figure.fields = [
            field("blob", &"a".repeat(64)),
            field("media_type", "image/png"),
            field("alt", "A chart"),
        ]
        .into_iter()
        .collect();
        if let Some(v) = dark_blob {
            figure.fields.insert("dark_blob".to_string(), v);
        }
        if let Some(v) = dark_media_type {
            figure.fields.insert(
                "dark_media_type".to_string(),
                rdy_model::FieldValue::Str(v.to_string()),
            );
        }
        let issues: Vec<Value> = rdy_schema::validate_block(&std_pack, &figure, Some(&doc))
            .into_iter()
            .map(|i| json!([i.code, i.message, i.fix]))
            .collect();
        json!(issues)
    };
    let dark = || Some(rdy_model::FieldValue::Str("b".repeat(64)));
    let (module_structure, module_refusals) = module_rule_probes();
    // D-CDC9J "Selector forms": an instruction that selects by `path:` or `command:`, and each
    // of the two with nothing after the colon
    let selector_probe = |selector: &str| -> Value {
        let field = |k: &str, v: &str| (k.to_string(), rdy_model::FieldValue::Str(v.to_string()));
        let doc = rdy_model::Block {
            id: BlockId::parse("d-D0C11").expect("a doc id"),
            block_type: "doc".to_string(),
            parent: None,
            order: "V".to_string(),
            fields: [
                field("name", "plan"),
                field("title", "Plan"),
                field("doc_type", "page"),
            ]
            .into_iter()
            .collect(),
            body: String::new(),
            links: Default::default(),
            pins: Default::default(),
            foreign: Default::default(),
            read_identity: None,
        };
        let mut instruction = doc.clone();
        instruction.id = BlockId::parse("ai-A1111").expect("an instruction id");
        instruction.block_type = rdy_schema::instruction::INSTRUCTION.to_string();
        instruction.parent = Some(doc.id.clone());
        instruction.fields = [(
            rdy_schema::instruction::APPLIES_TO.to_string(),
            rdy_model::FieldValue::List(vec![rdy_model::FieldValue::Str(selector.to_string())]),
        )]
        .into_iter()
        .collect();
        instruction.body = "Say what you changed.".to_string();
        let issues: Vec<Value> = rdy_schema::validate_block(&std_pack, &instruction, Some(&doc))
            .into_iter()
            .filter(|i| i.message.contains("selector"))
            .map(|i| json!([i.code, i.message, i.fix]))
            .collect();
        json!({"selector": selector, "issues": issues})
    };
    let instruction_selectors = json!({
        "accepted": [selector_probe("path:src/**"), selector_probe("command:git push")],
        "refused": [selector_probe("path:"), selector_probe("command:")],
    });
    json!({
        "sources": ["rdy_schema::Pack", "rdy_schema::PackSet", "crates/rdy-schema/packs"],
        "manifest_keys": pack_keys,
        "builtin_packs": [{"name": std_pack.name, "version": std_pack.version}],
        "rdy_standard": pack_json,
        "tension_kinds": TensionKind::ALL.iter().map(|k| k.name()).collect::<Vec<_>>(),
        "tension_table": std_pack
            .tension_table()
            .iter()
            .map(|(k, s, soft)| json!([k.name(), s.to_string(), soft]))
            .collect::<Vec<_>>(),
        "severities": [TensionSeverity::Blocking.to_string(), TensionSeverity::Advisory.to_string()],
        "store_only": {
            "link_kinds": rdy_schema::STORE_ONLY_LINK_KINDS,
            "target_types": rdy_schema::STORE_ONLY_TARGET_TYPES,
            "fields": rdy_schema::STORE_ONLY_FIELDS,
        },
        "limits": {
            "max_reflects_globs": rdy_schema::MAX_REFLECTS_GLOBS,
            "max_glob_len": rdy_schema::MAX_GLOB_LEN,
            "max_path_segments": rdy_schema::MAX_PATH_SEGMENTS,
        },
        "module_rules": module_structure,
        "instruction_selectors": instruction_selectors,
        "coverage_settings": {
            "pack": coverage_pack.coverage,
            "max_docs_per_level_default": std_pack.max_docs_per_level(),
            "max_docs_per_level_set": coverage_pack.max_docs_per_level(),
        },
        "validation": {
            "unknown_pack_key": bad_key,
            "unknown_field_kind": bad_field,
            "duplicate_pack_name": duplicate,
            "coverage_level_too_low": level_refusal(0),
            "coverage_level_too_high": level_refusal(100_001),
            "policy_rules_from_chat_default": policy_probe(None),
            "policy_rules_from_chat_land": policy_probe(text("land")),
            "policy_rules_from_chat_card": policy_probe(text("card")),
            "policy_rules_from_chat_bad_value": policy_probe(text("later")),
            "policy_rules_from_chat_bad_kind": policy_probe(Some(rdy_model::FieldValue::Int(3))),
            "section_collapsed": {
                "absent": collapsed_probe(None),
                "true": collapsed_probe(Some(rdy_model::FieldValue::Bool(true))),
                "false": collapsed_probe(Some(rdy_model::FieldValue::Bool(false))),
                "bad_kind": collapsed_probe(Some(rdy_model::FieldValue::Str("yes".to_string()))),
            },
            "figure_dark": {
                "light_only": figure_dark_probe(None, None),
                "pair": figure_dark_probe(dark(), Some("image/png")),
                "dark_blob_only": figure_dark_probe(dark(), None),
                "dark_media_type_only": figure_dark_probe(None, Some("image/png")),
                "bad_kind": figure_dark_probe(Some(rdy_model::FieldValue::Int(3)), Some("image/png")),
            },
            "module_rules": module_refusals,
        },
    })
}

/// The check modules of the contract probes (D-ZRXY0): small modules kept as base64 files.
const WASM_PASS: &str = include_str!("../../fixtures/wasm/pass.b64");
const WASM_FAIL_TEXT: &str = include_str!("../../fixtures/wasm/fail-text.b64");
const WASM_TRAP: &str = include_str!("../../fixtures/wasm/trap.b64");
/// wck8: the example pack, with its module inline.
const WASM_EXAMPLE_PACK: &str = include_str!("../../fixtures/wasm/body-required.yaml");

/// wck6 (D-ZRXY0, D-N1GG5): the structure of a module rule and every refusal of a pack load. The
/// structure is a resolved pack's rules: a filter rule, a module rule that sets neither `args`
/// nor `depth`, and one that sets both. Each refusal is the `[code, message, fix]` of the
/// compiled pack read, the read that `rdy pack check` and a project open make; the pack file's
/// path reads `<path>`. wck7 (D-WV7ZS): the structure adds each module rule's metadata, the
/// empty list of a pack with none, and `rdy pack check`'s rule lines and `modules`.
fn module_rule_probes() -> (Value, Value) {
    let pass = WASM_PASS.trim();
    let yaml = format!(
        "name: probe\nversion: \"1\"\nextends: rdy-standard\nrules:\n  - name: filter\n    select: type = note\n    require: type = claim\n    message: m\n    fix: f\n  - name: plain\n    select: type = note\n    module: {pass}\n    message: m\n    fix: f\n  - name: set\n    select: type = note\n    module: {pass}\n    args:\n      flag: true\n      limit: 3\n      word: w\n      words: [a, b]\n    depth: 3\n    severity: blocking\n    message: m\n    fix: f\n"
    );
    let mut set = PackSet::with_builtin();
    set.add_yaml(&yaml)
        .expect("a pack with module rules parses");
    let probe = set.resolve("probe").expect("it resolves");
    // wck7 (D-ZRXY0, D-WV7ZS): each module rule's metadata, in rule name order, and the empty
    // list of a pack with no module rule; then `rdy pack check` on a project of the probe pack,
    // in text and JSON
    let metadata = |pack: &rdy_schema::Pack| {
        let rules = rdy_engine::check::rules::compile_rule_specs(pack, &pack.rules)
            .expect("the rules compile");
        serde_json::to_value(rdy_engine::check::rules::module_metadata(&rules))
            .expect("the metadata serializes")
    };
    let std_pack = set
        .resolve("rdy-standard")
        .expect("the built-in pack resolves");
    let pack_check = |yaml: &str| {
        let (d, r) = project();
        drop(r);
        rdy_qa::packs::use_pack(d.path(), "probe", yaml, "");
        let (cfg, env) = rdy_qa::fixtures::human_env("human:qa");
        let (code, text, err) = rdy_in(d.path(), &env, &["pack", "check"]);
        assert_eq!(code, 0, "{err}");
        let (code, out, err) = rdy_in(d.path(), &env, &["--json", "pack", "check"]);
        assert_eq!(code, 0, "{err}");
        drop(cfg);
        let v: Value = serde_json::from_str(out.trim()).expect("pack check JSON");
        let rule_lines: Vec<&str> = text.lines().filter(|l| l.starts_with("rule ")).collect();
        json!({"text_rule_lines": rule_lines, "modules": v["modules"]})
    };
    // wck8: the example pack (body-required), its module rule's metadata and `rdy pack check`
    let example = {
        let mut set = PackSet::with_builtin();
        set.add_yaml(WASM_EXAMPLE_PACK)
            .expect("the example pack parses");
        let pack = set.resolve("body-required").expect("it resolves");
        let mut probe_pack =
            pack_check(&WASM_EXAMPLE_PACK.replace("name: body-required", "name: probe"));
        probe_pack["metadata"] = metadata(&pack);
        probe_pack
    };
    let structure = json!({
        "metadata": metadata(&probe),
        "metadata_no_module": metadata(&std_pack),
        "pack_check": pack_check(&yaml),
        "example": example,
        "rules": serde_json::to_value(&probe.rules).expect("the rules serialize"),
        "limits": {
            "max_module_bytes": rdy_schema::MAX_MODULE_BYTES,
            "max_pack_module_bytes": rdy_schema::MAX_PACK_MODULE_BYTES,
            "max_args_bytes": rdy_schema::MAX_ARGS_BYTES,
            "max_args_int": rdy_schema::MAX_ARGS_INT,
            "max_depth": rdy_schema::MAX_DEPTH,
            "default_depth": rdy_schema::DEFAULT_DEPTH,
        },
    });
    let rule = |test: &str| {
        format!("  - name: r\n    select: type = section\n{test}    message: m\n    fix: f\n")
    };
    let module = |name: &str| rule(&format!("    module: {}\n", wasm_fixture(name).trim()));
    // nine modules of 999,999 zero bytes each are over the pack's total
    let zeros = "AAAA".repeat(333_333);
    let nine: String = (0..9)
        .map(|k| {
            format!("  - name: r{k}\n    select: type = section\n    module: {zeros}\n    message: m\n    fix: f\n")
        })
        .collect();
    let cases = [
        ("module_null", rule("    module: null\n")),
        (
            "require_and_module",
            rule(&format!(
                "    require: type = section\n    module: {pass}\n"
            )),
        ),
        ("no_test", rule("")),
        (
            "args_on_filter_rule",
            rule("    require: type = section\n    args:\n      k: v\n"),
        ),
        (
            "depth_on_filter_rule",
            rule("    require: type = section\n    depth: 1\n"),
        ),
        (
            "depth_too_deep",
            rule(&format!("    module: {pass}\n    depth: 4\n")),
        ),
        ("module_not_base64", rule("    module: AAA*\n")),
        ("pack_module_total", nine),
        ("module_invalid", module("invalid-unused")),
        ("module_imports", module("imports")),
        ("module_lacks_export", module("no-alloc")),
        ("module_start", module("start")),
        ("module_memory", module("memory-257")),
        ("module_two_tables", module("two-tables")),
        ("module_table_size", module("table-10001")),
    ];
    let mut refusals = Map::new();
    for (name, rules) in cases {
        let (d, r) = project();
        drop(r);
        rdy_qa::packs::use_pack(
            d.path(),
            "probe",
            &format!("name: probe\nversion: \"1\"\nextends: rdy-standard\nrules:\n{rules}"),
            "",
        );
        // joined part by part, as rdy builds it: a "/" in the join stays as is on Windows
        let file = d.path().join(".rdy").join("packs").join("probe.yaml");
        let e = rdy_engine::project_pack_compiled(d.path())
            .err()
            .unwrap_or_else(|| panic!("{name}: the compiled read refuses"));
        refusals.insert(
            name.into(),
            json!([
                e.code,
                normalize(&e.message, &[file.as_path(), d.path()]),
                e.fix
            ]),
        );
    }
    (structure, Value::Object(refusals))
}

/// A check module of `fixtures/wasm`, as base64 text.
fn wasm_fixture(name: &str) -> String {
    let path = qa_root().join(format!("fixtures/wasm/{name}.b64"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

// ---- markdown exports ----

fn markdown_row() -> Value {
    use rdy_render::print::md::{Layout, write_markdown};
    // fixed ids and a pinned clock: the ids and hashes in the exported text are pinned with it
    rdy_model::seed_ids_for_tests(14);
    let _clock = rdy_qa::golden::fixture_clock();
    let (_d, r, _ids) = rdy_qa::golden::site_with_decision();
    let p = rdy_render::print::build(&r.read(), &Scope::Canon).expect("the print builds");
    let mut layouts = Map::new();
    let heading = Regex::new(r"(?m)^#{1,6} .*$").unwrap();
    let link = Regex::new(r"\]\(([^)\s]+)\)").unwrap();
    let anchor = Regex::new(r#"\{#[^}]+\}|<a (?:id|name)="[^"]+""#).unwrap();
    for (name, layout) in [
        ("plain", Layout::Plain),
        ("mkdocs", Layout::Mkdocs),
        ("techdocs", Layout::Techdocs),
    ] {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("md");
        write_markdown(&p, &out, layout).expect("write the tree");
        let mut files = Map::new();
        fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
            for e in std::fs::read_dir(dir).expect("read dir") {
                let p = e.expect("entry").path();
                if p.is_dir() {
                    walk(&p, base, out);
                } else {
                    out.push((
                        p.strip_prefix(base)
                            .unwrap()
                            .to_string_lossy()
                            .replace('\\', "/"),
                        std::fs::read(&p).expect("read"),
                    ));
                }
            }
        }
        let mut all = vec![];
        walk(&out, &out, &mut all);
        all.sort();
        for (rel, bytes) in all {
            let entry = if rel.ends_with(".md") || rel.ends_with(".yml") {
                let text = normalize(&String::from_utf8_lossy(&bytes), &[dir.path()]);
                let front: Value = text
                    .strip_prefix("---\n")
                    .and_then(|r| r.split_once("\n---\n"))
                    .and_then(|(f, _)| serde_yaml_ng::from_str::<Value>(f).ok())
                    .unwrap_or(json!(null));
                json!({
                    "front_matter_keys": front.as_object().map(|m| m.keys().cloned().collect::<Vec<_>>()),
                    "headings": heading.find_iter(&text).map(|m| m.as_str().to_string()).collect::<Vec<_>>(),
                    "anchors": anchor.find_iter(&text).map(|m| m.as_str().to_string()).collect::<Vec<_>>(),
                    "link_targets": link.captures_iter(&text).map(|c| c[1].to_string()).collect::<Vec<_>>(),
                    "blake3": blake3_of(text.as_bytes()),
                })
            } else {
                json!({"len": bytes.len(), "blake3": blake3_of(&bytes)})
            };
            files.insert(rel, entry);
        }
        assert!(files.contains_key("index.md") || files.contains_key("docs/index.md"));
        layouts.insert(name.into(), json!({"files": files}));
    }
    // rfr3 (D-ESHXM, D-6PR3Y): the single file of the one doc and its images
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("README.md");
        let summary = rdy_render::print::export_with(
            &r.read(),
            &Scope::Canon,
            &out,
            rdy_render::print::Format::Md,
            &rdy_render::print::ExportOptions {
                layout: Some(rdy_render::print::ExportLayout::Single),
                assets: Some("assets"),
            },
        )
        .expect("the single file");
        let mut files = Map::new();
        let text = normalize(&std::fs::read_to_string(&out).expect("read"), &[dir.path()]);
        files.insert(
            "README.md".into(),
            json!({
                "front_matter_keys": null,
                "headings": heading.find_iter(&text).map(|m| m.as_str().to_string()).collect::<Vec<_>>(),
                "anchors": anchor.find_iter(&text).map(|m| m.as_str().to_string()).collect::<Vec<_>>(),
                "link_targets": link.captures_iter(&text).map(|c| c[1].to_string()).collect::<Vec<_>>(),
                "blake3": blake3_of(text.as_bytes()),
            }),
        );
        let assets = dir.path().join("assets");
        if assets.is_dir() {
            let mut names: Vec<_> = std::fs::read_dir(&assets)
                .expect("read dir")
                .map(|e| e.expect("entry").path())
                .collect();
            names.sort();
            for p in names {
                let bytes = std::fs::read(&p).expect("read");
                files.insert(
                    format!("assets/{}", p.file_name().unwrap().to_string_lossy()),
                    json!({"len": bytes.len(), "blake3": blake3_of(&bytes)}),
                );
            }
        }
        let mut result = serde_json::to_value(&summary).expect("a result");
        result["out"] = json!("<out>");
        layouts.insert(
            "single".into(),
            json!({"files": files, "result": shape(&result), "warnings": summary.warnings}),
        );
    }
    // rfr3 (D-7M4TR): a list item's paragraph after a blank line, its fenced code and its nested
    // list, as each layout writes the doc's file
    {
        use rdy_qa::fixtures::{land, write};
        let (_d, mut r) = rdy_qa::golden::tiny();
        write(
            &mut r,
            "parts",
            json!([
                {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "parts", "title": "Parts", "doc_type": "page"}},
                {"op": "create", "type": "prose", "parent": "$d", "body": "1. **Make a project.**\n\n   ```sh\n   rdy init ~/p\n   ```\n\n2. Second\n   line.\n\n   A paragraph of its own.\n\n   ~~~~text\n   <b> *not em* `x`\n   ~~~~\n   - nested"}
            ]),
        )
        .expect("the list-part doc");
        land(&mut r, "parts").expect("land it");
        let p = rdy_render::print::build(&r.read(), &Scope::Canon).expect("the print builds");
        for (name, layout) in [
            ("plain", Layout::Plain),
            ("mkdocs", Layout::Mkdocs),
            ("techdocs", Layout::Techdocs),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let out = dir.path().join("md");
            write_markdown(&p, &out, layout).expect("write the tree");
            let file = [out.join("parts.md"), out.join("docs/parts.md")]
                .into_iter()
                .find(|f| f.is_file())
                .expect("the doc's file");
            let text = normalize(&std::fs::read_to_string(file).expect("read"), &[dir.path()]);
            layouts[name]["list_parts"] = json!(text);
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("parts.md");
        rdy_render::print::export_with(
            &r.read(),
            &Scope::Canon,
            &out,
            rdy_render::print::Format::Md,
            &rdy_render::print::ExportOptions {
                layout: Some(rdy_render::print::ExportLayout::Single),
                assets: None,
            },
        )
        .expect("the single file");
        layouts["single"]["list_parts"] = json!(std::fs::read_to_string(&out).expect("read"));
    }
    rdy_model::unseed_ids_for_tests();
    json!({
        "sources": ["rdy_render::print::md::write_markdown", "rdy_qa::golden site_with_decision"],
        "layouts": layouts,
    })
}

// ---- site urls ----

fn site_row() -> Value {
    use rdy_engine::site_scope::{CHANGES_PAGE, SINCE_PAGE, ScopeRef};
    use rdy_engine::site_target::SiteTarget;
    let hash = Hash([0xab; 32]);
    let proposal = rdy_engine::site_scope::proposal_ref(&format!("P-{}@2", &hash.to_string()[..8]))
        .expect("a proposal reference");
    let scopes = vec![
        ("canon", ScopeRef::Canon),
        ("view", ScopeRef::View("editing".into())),
        ("view_with_slash", ScopeRef::View("team/a b".into())),
        ("proposal", ScopeRef::Proposal(proposal)),
        ("tag", ScopeRef::Tag("v1.2.0".into())),
        ("versions", ScopeRef::Versions),
    ];
    let mut scope_rows = Map::new();
    for (name, s) in &scopes {
        scope_rows.insert(
            (*name).to_string(),
            json!({"text": s.text(), "prefix": s.path_prefix()}),
        );
    }
    let mut targets = Map::new();
    for (name, s) in &scopes {
        let source = SiteTarget::Source(s.clone());
        targets.insert(
            format!("source_{name}"),
            json!({"root": source.root(), "menu": source.menu_url(), "events": source.events_query()}),
        );
    }
    let profile = SiteTarget::Profile {
        scope: ScopeRef::Tag("v1.2.0".into()),
        key: "acme.docs".into(),
    };
    let only = SiteTarget::ProfileOnly { key: "acme".into() };
    let menu = SiteTarget::Menu {
        scope: ScopeRef::View("editing".into()),
        profile: Some("acme".into()),
    };
    for (name, t) in [
        ("profile", &profile),
        ("profile_only", &only),
        ("menu", &menu),
    ] {
        targets.insert(
            name.into(),
            json!({"root": t.root(), "menu": t.menu_url(), "events": t.events_query()}),
        );
    }
    // the pages of a rendered site: canon pages, block permalinks and assets
    rdy_model::seed_ids_for_tests(14);
    let _clock = rdy_qa::golden::fixture_clock();
    let (_d, r, _ids) = rdy_qa::golden::site_with_decision();
    let out = tempfile::tempdir().expect("tempdir");
    rdy_render::render_site(&r.read(), &Scope::Canon, out.path()).expect("render canon");
    let mut routes: Vec<String> = rdy_qa::golden::pages(out.path())
        .iter()
        .map(|p| {
            normalize(
                &p.strip_prefix(out.path())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/"),
                &[],
            )
        })
        .collect();
    routes.sort();
    routes.dedup();
    // the asset route: the one top directory of the rendered site that holds its stylesheets
    let asset_route = asset_route_of(out.path());
    rdy_model::unseed_ids_for_tests();
    let has_go = routes
        .iter()
        .any(|r| r.starts_with("go/") && r.ends_with(".html"));
    assert!(has_go, "a block permalink route is in the site: {routes:?}");
    let tag_ok: Vec<Value> = ["v1.2.0", "1.0", ".", "..", "a/b"]
        .iter()
        .map(|t| json!([t, rdy_engine::site_scope::tag_name_ok(t)]))
        .collect();
    let view_ok: Vec<Value> = ["editing", "a:b", ""]
        .iter()
        .map(|t| json!([t, rdy_engine::site_scope::view_name_ok(t)]))
        .collect();
    json!({
        "sources": ["rdy_engine::site_scope", "rdy_engine::site_target", "rdy_render::render_site"],
        "scopes": scope_rows,
        "targets": targets,
        "summary_pages": {"changes": CHANGES_PAGE, "since": SINCE_PAGE},
        "tag_name_ok": tag_ok,
        "view_name_ok": view_ok,
        "percent_encode": rdy_engine::site_scope::percent_encode("a b/c.d"),
        "canon_routes": routes,
        "block_route": "go/<block id>.html",
        "asset_route": asset_route,
    })
}

/// The route of a rendered site's assets: the top directory of `site` that holds every
/// stylesheet and script, with a trailing slash. A site with none, or with them in two places, is
/// no contract row.
fn asset_route_of(site: &Path) -> String {
    fn walk(dir: &Path, base: &Path, out: &mut Vec<String>) {
        for e in std::fs::read_dir(dir).expect("read the rendered site") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                walk(&p, base, out);
            } else if p.extension().is_some_and(|x| x == "css" || x == "js") {
                let rel = p.strip_prefix(base).expect("under the site");
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
    let mut files = vec![];
    walk(site, site, &mut files);
    let mut tops: Vec<String> = files
        .iter()
        .map(|f| match f.split_once('/') {
            Some((top, _)) => format!("{top}/"),
            None => String::new(),
        })
        .collect();
    tops.sort();
    tops.dedup();
    assert!(
        tops.len() == 1 && !tops[0].is_empty(),
        "one asset directory holds the stylesheets and scripts: {files:?}"
    );
    tops.remove(0)
}

/// The sync batch purposes: each header byte the reader accepts, with the purpose's JSON name.
fn purposes() -> Value {
    let rows: Vec<Value> = (0..=u8::MAX)
        .filter_map(|b| sync_stream::StreamPurpose::of(b).map(|p| (b, p)))
        .map(|(b, p)| {
            assert_eq!(p.byte(), b, "a purpose's byte reads back as itself");
            json!([b, p])
        })
        .collect();
    assert!(!rows.is_empty(), "the reader accepts a purpose");
    json!(rows)
}

/// Stream format 4's facts: the format, the formats this rdy reads, each purpose's first format
/// and root kind, and the feature classes that raise a manifest's minimum rdy (probed through
/// `StoreFeatures::min_rdy`).
fn history_facts() -> Value {
    let roots: Vec<Value> = (0..=u8::MAX)
        .filter_map(sync_stream::StreamPurpose::of)
        .map(|p| json!([p.byte(), p.first_format(), p.root_kind()]))
        .collect();
    let counts = |class: FeatureClass| {
        rdy_store::format::StoreFeatures::of(vec![rdy_store::format::StoreFeature {
            name: "probe".into(),
            class,
            required_rdy: rdy_store::format::SYNC_STATE_REQUIRED_RDY.into(),
        }])
        .min_rdy()
        .is_some()
    };
    let minimum_classes: Vec<&str> = [
        FeatureClass::Compatible,
        FeatureClass::ReadOnlyCompatible,
        FeatureClass::Incompatible,
    ]
    .into_iter()
    .filter(|c| counts(*c))
    .map(|c| c.as_str())
    .collect();
    json!({
        "format": sync_stream::HISTORY_FORMAT,
        "read_formats": sync_stream::READ_FORMATS,
        "roots": roots,
        "minimum_classes": minimum_classes,
    })
}

/// The rules of views that travel with a sync (D-4E32E, D-3RSCW, D-47HVF), each from the code
/// that applies it: the ref of a view's sync state, the `replaced/` kind of a view op, the
/// statuses a pull reports, a push's order and fork-source refusal on a probe project, and each
/// view refusal's code, message and fix with sample values.
fn synced_view_facts() -> Value {
    use rdy_engine::sync_views::{self, ViewPullStatus};
    let (_dir, mut r) = project();
    rdy_qa::fixtures::seed_doc(&mut r, "v");
    r.view_fork(&rdy_qa::fixtures::writer(), "v", "f")
        .expect("the probe fork");
    let names = |v: &[&str]| v.iter().map(|n| n.to_string()).collect::<Vec<_>>();
    let none = BTreeMap::new();
    let order: Vec<String> = sync_views::push_plan(&r.read(), &names(&["f", "v"]), &none)
        .expect("a push of a fork and its source")
        .into_iter()
        .map(|p| p.view)
        .collect();
    let row = |e: RdyError| json!([e.code, e.message, e.fix]);
    let fork_alone = sync_views::push_plan(&r.read(), &names(&["f"]), &none)
        .expect_err("a fork without its source");
    let twice = sync_views::push_plan(&r.read(), &names(&["v", "v"]), &none)
        .expect_err("a name given twice");
    let unknown = sync_views::push_plan(&r.read(), &names(&["nope"]), &none)
        .expect_err("a view this project lacks");
    let (local, hub) = (Hash([1; 32]), Hash([2; 32]));
    let statuses: Vec<Value> = [
        ViewPullStatus::New,
        ViewPullStatus::UpToDate,
        ViewPullStatus::FastForward,
        ViewPullStatus::Rechained,
        ViewPullStatus::Taken,
        ViewPullStatus::Refused,
    ]
    .iter()
    .map(|s| serde_json::to_value(s).expect("a status"))
    .collect();
    json!({
        "state_ref": rdy_store::sync_state::view_ref("<remote>", "<name>"),
        "replaced_kind": rdy_store::hub_canon::ReplacedKind::ViewOp.byte(),
        "pull_statuses": statuses,
        "push_order": {"named": ["f", "v"], "sent": order},
        "refusals": {
            "push_fork_alone": row(fork_alone),
            "push_twice": row(twice),
            "push_unknown": row(unknown),
            "pull_root": row(sync_views::view_exists("v", &local, &hub)),
            "push_root": row(sync_views::view_root("v", &local, &hub)),
            "diverged_proposal": row(sync_views::view_diverged("v", "P-0123456789ab@1")),
            "diverged_view": row(sync_views::view_diverged("v", "view f")),
            "undo_owner": row(sync_views::undo_owner("v")),
            "pull_missing": row(sync_views::view_missing("v", "origin")),
        },
    })
}

// ---- derived identities ----

fn identities_row() -> Value {
    let block = |s: &str| BlockId::parse(s).expect("a block id");
    let h = |n: u8| Hash([n; 32]);
    let involved = vec![
        Involved {
            side: SideRef::Change(h(1)),
            block: block("c-AAAAA"),
            version: Some(h(2)),
            content: Some(h(3)),
        },
        Involved {
            side: SideRef::Canon {
                landing: Some(h(4)),
            },
            block: block("c-AAAAA"),
            version: Some(h(5)),
            content: Some(h(6)),
        },
    ];
    let id = tension_id(
        TensionKind::EditCollision,
        TensionSeverity::Blocking,
        &involved,
    );
    let mut reversed = involved.clone();
    reversed.reverse();
    assert_eq!(
        id,
        tension_id(
            TensionKind::EditCollision,
            TensionSeverity::Blocking,
            &reversed
        ),
        "the order of the sides does not matter"
    );
    let vkey = tension_vkey(
        TensionKind::EditCollision,
        TensionSeverity::Blocking,
        &involved,
    );
    let items = [
        PairItem {
            block: block("c-AAAAA"),
            content: h(7),
        },
        PairItem {
            block: block("c-BBBBB"),
            content: h(8),
        },
    ];
    let side = |change: u8, version: u8| rdy_store::merge::Side {
        change: Some(h(change)),
        version: Some(h(version)),
    };
    let conflict =
        rdy_store::merge::conflict_id(&block("c-AAAAA"), Some(h(9)), &[side(1, 2), side(3, 4)]);
    // the scenario: derived state of a project, before and after a reindex, from fixed ids and
    // a pinned clock
    rdy_model::seed_ids_for_tests(14);
    let _clock = rdy_qa::golden::fixture_clock();
    let (d, r) = rdy_qa::packs::qa_project();
    let e = rdy_engine::Local::new(r);
    rdy_qa::inbox::build_agent(&e);
    let before = rdy_qa::inbox::on(&e, |r| rdy_qa::reindex_check::derived(r).expect("derived"));
    rdy_qa::inbox::on(&e, |r| r.reindex().expect("reindex"));
    let after = rdy_qa::inbox::on(&e, |r| rdy_qa::reindex_check::derived(r).expect("derived"));
    rdy_model::unseed_ids_for_tests();
    drop(d);
    assert_eq!(before, after, "a reindex preserves the derived identities");
    let consequence =
        rdy_engine::consequence::consequence_id(&h(1), "premise_shift", &block("c-AAAAA"));
    json!({
        "sources": ["rdy_engine::tensions", "rdy_store::merge", "rdy_model::semantic", "rdy_engine::consequence", "rdy_qa::reindex_check"],
        "domains": {
            "tension": "rdy-tension-2",
            "tension_vkey": "rdy-tension-vkey-2",
            "pair": "rdy-pair-1",
            "consequence": "rdy-consequence",
            "case": "rdy-case-1",
            "content": "rdy-content-2",
        },
        "tension": {
            "id": id.to_string(),
            "vkey": vkey.to_string(),
            "label": tension_label(&id),
        },
        "pair_key": pair_key(&items).to_string(),
        "conflict_id": conflict.to_string(),
        "consequence_id": consequence,
        "scenario": derived_json(&after),
    })
}

fn derived_json(d: &rdy_qa::reindex_check::Derived) -> Value {
    json!({
        "tensions": d.tensions,
        "conflicts": d.conflicts,
        "inboxes": d.inboxes,
        "logged_tensions": d.logged_tensions,
        "logged_suspects": d.logged_suspects,
        "transitions": d.transitions,
        "events": d.events,
    })
}

// ---- the inventory ----

fn generate() -> BTreeMap<&'static str, Value> {
    let mut rows = BTreeMap::new();
    rows.insert("store", store_row());
    rows.insert("dump_load", dump_load_row());
    rows.insert("sync", sync_row());
    rows.insert("working_copy", wc_row());
    rows.insert("signatures", signatures_row());
    rows.insert("mcp", mcp_row());
    rows.insert("errors_warnings", errors_row());
    rows.insert("config", config_row());
    rows.insert("schema_packs", packs_row());
    rows.insert("markdown_exports", markdown_row());
    rows.insert("site_urls", site_row());
    rows.insert("derived_identities", identities_row());
    // the cli row is generated here only for its runtime member
    rows.insert("cli", json!({"runtime": cli_runtime()}));
    rows
}

/// The released baseline, `release-1.json`, frozen at the Release 1 tag. The guards that pin the
/// bytes of released sections, and the counts and lists of the Release 1 surface (`mh7`, `ck9`,
/// `rtc7`'s rule stops: 60 tools, the command order of that release), read it; every live
/// comparison reads [`read_fixture`], the current fixture. `rpl34_release_one_contract_remains_compatible`
/// holds the current fixture to the baseline.
fn read_released() -> Value {
    let path = qa_root().join("fixtures/contracts/release-1.json");
    let text = std::fs::read_to_string(&path).expect("the released contract baseline");
    serde_json::from_str(&text).expect("the released contract baseline is JSON")
}

fn read_fixture() -> Value {
    if capture_mode() {
        // the generation writes the baseline once, before any test reads it
        rows();
    }
    let path = fixture_path();
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "the release contract baseline {} is absent ({e}); capture it with RDY_CONTRACT_CAPTURE=1",
            path.display()
        )
    });
    serde_json::from_str(&text).expect("the release contract fixture is JSON")
}

fn capture(rows: &BTreeMap<&'static str, Value>) {
    let mut doc: Value = std::fs::read_to_string(fixture_path())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| json!({}));
    doc["inventory_version"] = json!(INVENTORY_VERSION);
    for (name, row) in rows {
        if *name == "cli" {
            if !doc["cli"].is_object() {
                doc["cli"] = json!({});
            }
            doc["cli"]["runtime"] = row["runtime"].clone();
        } else {
            doc[*name] = row.clone();
        }
    }
    std::fs::create_dir_all(fixture_path().parent().unwrap()).expect("create the directory");
    let text = serde_json::to_string_pretty(&doc).expect("encode") + "\n";
    std::fs::write(fixture_path(), text).expect("write the fixture");
}

/// A cached generation: the rows take a while, and three tests read them.
fn rows() -> &'static BTreeMap<&'static str, Value> {
    static ROWS_NOW: std::sync::OnceLock<BTreeMap<&'static str, Value>> =
        std::sync::OnceLock::new();
    ROWS_NOW.get_or_init(|| {
        let rows = generate();
        if capture_mode() {
            capture(&rows);
        }
        rows
    })
}

#[test]
fn ok14_release_contract_matches_all_surfaces() {
    let fixture = read_fixture();
    assert_eq!(fixture["inventory_version"], json!(INVENTORY_VERSION));
    let live = rows();
    for name in ROWS {
        let now = live
            .get(name)
            .unwrap_or_else(|| panic!("no generator for {name}"));
        let want = &fixture[name];
        if name == "cli" {
            assert!(
                want["tree"].is_object(),
                "the fixture's cli.tree is the command tree rdy-cli compares"
            );
            assert_eq!(
                &now["runtime"], &want["runtime"],
                "row {name}: the release binary's exit values or JSON fields changed"
            );
            continue;
        }
        assert!(want.is_object(), "the fixture has no row {name}");
        assert_eq!(
            now, want,
            "row {name} changed: a public contract change needs an upgrade or deprecation path (D-TXFHR)"
        );
    }
}

/// mht1: the successor fixture holds the two released baselines unchanged. `release-1.json` and
/// `repo-links-v1.json` keep their bytes, and `mcp-http-v1.json` differs from `repo-links-v1.json`
/// in exactly the `serve.mcp_http` rows: its key row, its listing line and its probe rows. mht7
/// adds two more members to the allowance, each pinned by [`mht7_public_contract_additions_are_explicit`]:
/// `cli.tree` (the flag of `rdy mcp`) and `errors_warnings.error_rows` (the `E_SITE` row).
#[test]
fn mht1_contract_successor_keeps_released_baselines() {
    let dir = qa_root().join("fixtures/contracts");
    let sha = |name: &str| {
        let bytes = std::fs::read(dir.join(name)).expect("a fixture");
        Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    };
    assert_eq!(
        sha("release-1.json"),
        "635f63e24cb0a743892f52944b9b5182f4f013ca75f5491d9e05c120400a6ef6"
    );
    assert_eq!(
        sha("repo-links-v1.json"),
        "b975e0cad885386f134d9dbfab08bf7677ccdbbc9bdeb0c927289e9346f4ca27"
    );
    let was: Value =
        serde_json::from_slice(&std::fs::read(dir.join("repo-links-v1.json")).unwrap()).unwrap();
    // the frozen MCP over HTTP fixture by name: the current fixture is its successor (m4a1)
    let now: Value =
        serde_json::from_slice(&std::fs::read(dir.join("mcp-http-v1.json")).unwrap()).unwrap();
    // the successor equals the baseline but for the three config members
    let (mut was_rest, mut now_rest) = (was.clone(), now.clone());
    for doc in [&mut was_rest, &mut now_rest] {
        doc["config"]["keys"] = Value::Null;
        doc["config"]["listing"] = Value::Null;
        doc["cli"]["runtime"]["probes"]["config"] = Value::Null;
        // mht7: the command tree and the error rows, pinned by their own test
        doc["cli"]["tree"] = Value::Null;
        doc["errors_warnings"]["error_rows"] = Value::Null;
    }
    assert_eq!(
        was_rest, now_rest,
        "only the serve.mcp_http rows and mht7's rows may move"
    );
    // the key row: one more, right after serve.ui
    let keys = |v: &Value| -> Vec<Value> { v["config"]["keys"].as_array().expect("keys").clone() };
    let (old_keys, new_keys) = (keys(&was), keys(&now));
    assert_eq!(new_keys.len(), old_keys.len() + 1);
    let at = new_keys
        .iter()
        .position(|k| k["key"] == "serve.mcp_http")
        .expect("the new key row");
    assert_eq!(new_keys[at - 1]["key"], "serve.ui");
    assert_eq!(
        new_keys[at],
        json!({"default": "false", "key": "serve.mcp_http", "levels": ["local", "user"], "type": "Bool"})
    );
    let mut without = new_keys.clone();
    without.remove(at);
    assert_eq!(without, old_keys, "every released key row keeps its bytes");
    // the listing: one more line, in the text of both captures
    for capture in ["configured", "defaults"] {
        let listing = now["config"]["listing"][capture]["text"]
            .as_str()
            .expect("listing text");
        assert!(
            listing.contains("serve.ui = true  # set at: local, user\nserve.mcp_http = false  # set at: local, user\n"),
            "{capture}: {listing}"
        );
    }
    // the baseline still reads
    let released = read_released();
    assert!(released["config"]["keys"].is_array());
}

/// mht7: what the successor fixture adds to `repo-links-v1.json` for the connection aid and the
/// discovery fields, and nothing else. The command tree gains one flag on `rdy mcp` and its
/// argument group. The `E_SITE` row of the error table names the two new cases of MCP over HTTP.
/// The MCP row is the baseline's: no tool was added, so the tool inventory and every captured
/// result field keep their bytes (`mcp_url` and `mcp_http` appear only through a daemon, which no
/// probe uses; `rdy mcp` and `rdy site` are in `CLI_NOT_CAPTURED`).
#[test]
fn mht7_public_contract_additions_are_explicit() {
    let dir = qa_root().join("fixtures/contracts");
    let was: Value =
        serde_json::from_slice(&std::fs::read(dir.join("repo-links-v1.json")).unwrap()).unwrap();
    // the frozen MCP over HTTP fixture by name: the current fixture is its successor (m4a1)
    let now: Value =
        serde_json::from_slice(&std::fs::read(dir.join("mcp-http-v1.json")).unwrap()).unwrap();

    // the command tree: `rdy mcp` has one more flag, first, and its argument group
    let mcp_of = |doc: &Value| -> Value {
        doc["cli"]["tree"]["subcommands"]
            .as_array()
            .expect("subcommands")
            .iter()
            .find(|c| c["name"] == "mcp")
            .expect("the mcp command")
            .clone()
    };
    let (old_mcp, new_mcp) = (mcp_of(&was), mcp_of(&now));
    assert!(old_mcp["groups"].is_null(), "{old_mcp}");
    assert_eq!(
        new_mcp["groups"],
        json!([{"args": ["http_config"], "id": "McpArgs", "multiple": true, "required": false}])
    );
    let new_args = new_mcp["args"].as_array().expect("args");
    assert_eq!(
        new_args.len(),
        old_mcp["args"].as_array().unwrap().len() + 1
    );
    assert_eq!(
        new_args[0],
        json!({
            "action": "set_true", "defaults": ["false"], "id": "http_config",
            "long": "http-config", "num_args": "0", "value_names": ["HTTP_CONFIG"]
        })
    );
    assert_eq!(&new_args[1..], &old_mcp["args"].as_array().unwrap()[..]);
    // every other command keeps its bytes
    let (mut was_tree, mut now_tree) = (was["cli"]["tree"].clone(), now["cli"]["tree"].clone());
    for tree in [&mut was_tree, &mut now_tree] {
        let subs = tree["subcommands"].as_array_mut().unwrap();
        subs.retain(|c| c["name"] != "mcp");
    }
    assert_eq!(
        was_tree, now_tree,
        "only rdy mcp changed in the command tree"
    );

    // the error table: the E_SITE row, and no other row
    let rows = |doc: &Value| -> Vec<Value> {
        doc["errors_warnings"]["error_rows"]
            .as_array()
            .expect("error rows")
            .clone()
    };
    let (old_rows, new_rows) = (rows(&was), rows(&now));
    assert_eq!(old_rows.len(), new_rows.len(), "no code was added");
    let moved: Vec<(&Value, &Value)> = old_rows
        .iter()
        .zip(&new_rows)
        .filter(|(a, b)| a != b)
        .collect();
    assert_eq!(moved.len(), 1, "{moved:?}");
    assert_eq!(moved[0].0[0], "E_SITE");
    assert_eq!(
        moved[0].1,
        &json!([
            "E_SITE",
            "the live site has no daemon, cannot bind its port, has reached its profile-site limit, or is stopping; or MCP over HTTP is off or has no valid token file",
            "follow the error's fix"
        ])
    );

    // the MCP row, the runtime row but for the config probes, and the inventory keep their bytes
    assert_eq!(
        now["mcp"], was["mcp"],
        "no tool and no captured reply field moved"
    );
    let (mut was_rt, mut now_rt) = (was["cli"]["runtime"].clone(), now["cli"]["runtime"].clone());
    for rt in [&mut was_rt, &mut now_rt] {
        rt["probes"]["config"] = Value::Null;
    }
    assert_eq!(was_rt, now_rt);
    assert_eq!(
        now["errors_warnings"]["codes"], was["errors_warnings"]["codes"],
        "the error and warning codes are the baseline's"
    );
    // a baseline's contract still reads as a released one
    let released = read_released();
    assert!(released["errors_warnings"]["error_rows"].is_array());
}

/// Every member typed by hand is listed in [`DESCRIPTIVE`], and each listed member is in the
/// fixture, so the list says exactly which members cannot fail on their own.
#[test]
fn ok14_descriptive_members_are_listed_and_present() {
    let fixture = read_fixture();
    let mut sorted = DESCRIPTIVE.to_vec();
    sorted.sort();
    assert_eq!(sorted, DESCRIPTIVE, "sorted, no repeat");
    sorted.dedup();
    assert_eq!(sorted.len(), DESCRIPTIVE.len());
    for path in DESCRIPTIVE {
        let mut v = &fixture;
        for part in path.split('.') {
            v = v
                .get(part)
                .unwrap_or_else(|| panic!("{path}: the fixture has no member {part}"));
        }
        assert!(!v.is_null(), "{path}");
    }
}

#[test]
fn ok14_contract_inventory_cannot_drop_a_surface() {
    let fixture = read_fixture();
    let mut have: Vec<String> = fixture
        .as_object()
        .expect("the inventory is an object")
        .keys()
        .filter(|k| *k != "inventory_version")
        .cloned()
        .collect();
    have.sort();
    assert_eq!(
        have,
        ROWS.to_vec(),
        "the inventory holds the 13 surface rows, no more and no fewer"
    );
    // a row with no content is not coverage
    for name in ROWS {
        let row = &fixture[name];
        let members = row
            .as_object()
            .unwrap_or_else(|| panic!("row {name} is not an object"))
            .len();
        assert!(members >= 2, "row {name} holds no facts");
        if name != "cli" {
            assert!(
                row["sources"].as_array().is_some_and(|s| !s.is_empty()),
                "row {name} names no source"
            );
        }
    }
    // every generator is wired: the live generation has the same 13 rows
    let mut live: Vec<&str> = rows().keys().copied().collect();
    live.sort();
    assert_eq!(live, ROWS.to_vec());
}

#[test]
fn ok14_reindex_preserves_release_derived_identities() {
    let fixture = read_fixture();
    let want = &fixture["derived_identities"];
    let now = &rows()["derived_identities"];
    // the identities of fixed inputs and of the seeded scenario, before and after a rebuild:
    // generation asserted equality; the fixture pins the values
    assert_eq!(
        &now["scenario"], &want["scenario"],
        "the derived identities of unchanged input moved"
    );
    assert_eq!(&now["tension"], &want["tension"]);
    assert_eq!(&now["pair_key"], &want["pair_key"]);
    assert_eq!(&now["conflict_id"], &want["conflict_id"]);
    assert_eq!(&now["consequence_id"], &want["consequence_id"]);
    let scenario = &want["scenario"];
    assert!(
        scenario["tensions"]
            .as_object()
            .is_some_and(|m| !m.is_empty()),
        "the scenario holds a tension: {scenario}"
    );
    assert!(
        scenario["conflicts"]
            .as_object()
            .is_some_and(|m| !m.is_empty()),
        "the scenario holds a conflict: {scenario}"
    );
    assert!(
        scenario["inboxes"]
            .as_object()
            .is_some_and(|m| !m.is_empty()),
        "the scenario holds an inbox: {scenario}"
    );
}

/// No tool or command names an assessment. ap5 (D-ZWP7Q "Disputes") builds the dispute writers,
/// and M3d (D-JQD5X) enables the whole check family: CHECK_REQUEST, the Check review with its
/// three verdicts, and AcceptVerdict keep the kind, encoding and enum positions the store
/// carried.
#[test]
fn ck6_m3d_carriers_keep_their_wire_shapes() {
    let fixture = read_fixture();
    // the MCP tools: no name or parameter writes an assessment
    let tools = fixture["mcp"]["tools"]
        .as_object()
        .expect("the MCP tools are pinned");
    for name in tools.keys() {
        assert!(
            !name.to_lowercase().contains("assessment"),
            "tool {name} names a future record: assessment"
        );
    }
    // the CLI tree: no command or flag names an assessment
    let mut seen = vec![];
    fn names(t: &Value, out: &mut Vec<String>) {
        out.push(t["name"].as_str().unwrap_or_default().to_string());
        for a in t["args"].as_array().into_iter().flatten() {
            out.push(a["id"].as_str().unwrap_or_default().to_string());
            for c in a["choices"].as_array().into_iter().flatten() {
                out.push(c.as_str().unwrap_or_default().to_string());
            }
        }
        for s in t["subcommands"].as_array().into_iter().flatten() {
            names(s, out);
        }
    }
    names(&fixture["cli"]["tree"], &mut seen);
    assert!(seen.len() > 100, "the CLI tree is pinned");
    for n in &seen {
        assert!(
            !n.to_lowercase().contains("assessment"),
            "the CLI names a future record: {n}"
        );
    }
    // the check family keeps its wire shapes: kind 28 at encoding 1, and the appended enum
    // positions of the verdicts, the Check subject, the act and the request mode
    assert_eq!(kinds::CHECK_REQUEST, 28);
    assert!(codec::REGISTERED.contains(&(kinds::CHECK_REQUEST, 1)));
    assert_eq!(codec::first(kinds::CHECK_REQUEST), 1);
    let index = |bytes: Vec<u8>| bytes[0];
    for (v, at) in [
        (Verdict::Pass, 4),
        (Verdict::Concern, 5),
        (Verdict::Fail, 6),
    ] {
        assert_eq!(index(postcard::to_allocvec(&v).unwrap()), at, "{v:?}");
    }
    let check = ReviewSubject::Check {
        request: Hash([0; 32]),
    };
    assert_eq!(index(postcard::to_allocvec(&check).unwrap()), 3);
    assert_eq!(
        index(postcard::to_allocvec(&AnswerAct::AcceptVerdict).unwrap()),
        16
    );
    use rdy_model::check_request::CheckMode;
    assert_eq!(index(postcard::to_allocvec(&CheckMode::Author).unwrap()), 0);
    assert_eq!(
        index(postcard::to_allocvec(&CheckMode::Independent).unwrap()),
        1
    );
    // a fabricated request is no request: the review writer reads it as stale, whatever its
    // verdict; and `check` is no check
    let refusals = fixture["mcp"]["carried_value_refusals"]
        .as_object()
        .expect("the refusals are pinned");
    for v in ["pass", "concern", "fail"] {
        assert_eq!(
            refusals[&format!("rdy_review_submit {v}")],
            json!({
                "code": "E_REVIEW_STALE",
                "message": "request rq-000000000000 is no longer current: a side changed, landed or left every view",
                "fix": "call rdy_review_next again",
            }),
            "the fabricated request with verdict {v}"
        );
    }
    assert_eq!(
        refusals["rdy_review_next check"],
        json!({
            "code": "E_BAD_INPUT",
            "message": "check is not a check",
            "fix": "list the checks: rdy_review {op: \"checks\"} / rdy review checks",
        }),
        "check is an unknown check"
    );
}

/// ck8 (D-JQD5X): the contract holds the check surfaces with populated replies: the tool and its
/// closed schema, the catalogue, a run, a request, the list with both verdicts, the two verdict
/// replies, and a `change` reply whose `on_change.checks` holds a failure row. Every field of
/// the earlier replies stays.
#[test]
fn ck8_wire_contract_adds_check_surfaces() {
    let fixture = read_fixture();
    let mcp = &fixture["mcp"];
    // the tool is listed, and its schema is closed: `op` is required, the rest optional
    assert!(
        mcp["tool_names"]
            .as_array()
            .unwrap()
            .contains(&json!("rdy_review"))
    );
    let schema = &mcp["tools"]["rdy_review"]["input_schema"];
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(schema["required"], json!(["op"]));
    let mut props: Vec<&str> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    props.sort_unstable();
    assert_eq!(
        props,
        [
            "check",
            "evidence",
            "kungfu",
            "op",
            "open",
            "question",
            "reason",
            "session_ref",
            "subject"
        ]
    );
    let r = &mcp["result_fields"];
    // the catalogue
    assert_eq!(
        r["rdy_review checks"]["ok"],
        json!({"checks": [{"name": "string", "subject": "string", "verdicts": ["string"]}]})
    );
    // a run and a request: the first request, its case and every request
    for label in ["rdy_review run", "rdy_review request"] {
        let ok = &r[label]["ok"];
        for key in ["request", "case_hash"] {
            assert_eq!(ok[key], json!("string"), "{label} {key}");
        }
        assert_eq!(ok["omitted"], json!("number"), "{label}");
        assert_eq!(ok["case"]["kind"], json!("string"), "{label}");
        assert_eq!(
            ok["requests"][0]["request"],
            json!("string"),
            "{label} requests"
        );
        assert_eq!(ok["requests"][0]["case_hash"], json!("string"), "{label}");
        assert!(ok["requests"][0]["case"].is_object(), "{label}");
    }
    // the list: a row holds every key, with a populated verdict
    let row = &r["rdy_review list"]["ok"]["requests"][0];
    for key in [
        "request",
        "check",
        "scope",
        "mode",
        "case_hash",
        "status",
        "reason",
    ] {
        assert!(row[key].is_string() || row[key].is_object(), "{key}: {row}");
    }
    assert_eq!(row["subject"]["blocks"], json!(["string"]));
    assert_eq!(row["requested_by"]["actor"], json!("string"));
    let verdict = &row["verdicts"][0];
    for key in ["review", "verdict", "actor", "run", "case_hash"] {
        assert!(verdict[key].is_string(), "{key}: {verdict}");
    }
    // the pass has no reason and the concern has one
    assert_eq!(verdict["reason"], json!("null|string"), "{verdict}");
    assert_eq!(verdict["citations"][0]["block"], json!("string"));
    assert_eq!(verdict["citations"][0]["note"], json!("string"));
    assert_eq!(r["rdy_review list"]["ok"]["omitted"], json!("number"));
    // the two verdict replies and the claim of an independent request
    for label in ["rdy_review_submit concern", "rdy_review_submit pass"] {
        assert_eq!(
            r[label]["ok"],
            json!({"request": "string", "review": "string", "verdict": "string"}),
            "{label}"
        );
    }
    let next = &r["rdy_review_next decision_review"]["ok"];
    assert_eq!(next["kind"], json!("string"));
    assert!(next["case"]["blocks"][0]["id"].is_string());
    // the change reply: a failure row with every key
    assert_eq!(
        r["rdy_write"]["ok"]["on_change"]["checks"],
        json!([{"rule": "string", "code": "string", "block": "string", "message": "string", "fix": "string"}])
    );
    // every earlier field stays
    for (tool, fields) in [
        (
            "rdy_review_next",
            &["case", "case_hash", "kind", "lease_expires_at", "request"][..],
        ),
        ("rdy_review_submit", &["request", "review", "verdict"][..]),
        (
            "rdy_write",
            &["change", "consequences", "coverage", "created", "on_change"][..],
        ),
    ] {
        for field in fields {
            assert!(
                !r[tool]["ok"][*field].is_null(),
                "{tool} lost its field {field}"
            );
        }
    }
    for field in ["resolved", "tensions"] {
        assert!(
            !r["rdy_write"]["ok"]["on_change"][field].is_null(),
            "on_change lost {field}"
        );
    }
    assert!(
        r["rdy_review_submit"]["refusal_codes"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "the tension verdict keeps its refusals"
    );
}

/// The top-level commands of the contract before ck9, in order: every one stays.
const COMMANDS_BEFORE_CK9: [&str; 64] = [
    "init",
    "status",
    "show",
    "log",
    "impact",
    "trace",
    "brief",
    "search",
    "diff",
    "q",
    "suspects",
    "plan",
    "reaffirm",
    "repin",
    "propose",
    "redact",
    "approve",
    "land",
    "dispute",
    "policy",
    "view",
    "alt",
    "intent",
    "tensions",
    "resolve",
    "inbox",
    "pending",
    "answer",
    "coverage",
    "undo",
    "tag",
    "tags",
    "new",
    "publication",
    "publish",
    "ls",
    "edit",
    "site",
    "render",
    "export",
    "import",
    "dump",
    "load",
    "clone",
    "reindex",
    "fsck",
    "upgrade",
    "mcp",
    "check",
    "pack",
    "keys",
    "sign",
    "key",
    "render-stream",
    "stream",
    "serve",
    "config",
    "remote",
    "auth",
    "checkout",
    "add",
    "commit",
    "update",
    "worktree",
];

/// The ids of a command's own arguments: those the global flags and `help` do not make.
fn own_args(cmd: &Value) -> Vec<String> {
    cmd["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["global"] != json!(true) && a["id"] != "help")
        .map(|a| a["id"].as_str().unwrap().to_string())
        .collect()
}

/// The keys of a shape object, sorted, with the mark of an optional key left off.
fn shape_keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v
        .as_object()
        .unwrap_or_else(|| panic!("an object shape: {v}"))
        .keys()
        .map(|k| k.trim_end_matches('?').to_string())
        .collect();
    k.sort();
    k
}

/// ck9 (D-JQD5X, D-WMCFW): the contract holds the command line of the checks and the complete
/// approval loop with populated replies: the `review` tree with its closed grammar, the four
/// commands' replies (a run, a request, the catalogue and a list with both verdicts), the person's
/// card with its verdict rows and acceptance option, the AcceptVerdict answer, and the refusal
/// and the queue row that the accepted verdict makes. Every earlier command and reply key stays.
#[test]
fn ck9_release_probes_cover_nonempty_checks_and_acceptance() {
    let fixture = read_released();
    let tree = &fixture["cli"]["tree"];
    let top: Vec<&str> = tree["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    // the earlier commands, in order, and the new one
    // (mh7 added `compact` after them: its own pin is `mh7_new_surfaces_preserve_the_release_contract`;
    // ain5 added `instructions` and `setup`, and rtc6 added `rule`: their pin is `ok14_cli_contract_from_clap_is_complete`)
    let earlier: Vec<&str> = top
        .iter()
        .copied()
        .filter(|n| !["review", "compact", "instructions", "setup", "rule"].contains(n))
        .collect();
    assert_eq!(earlier, COMMANDS_BEFORE_CK9);
    let review = tree["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "review")
        .expect("the review command");
    assert_eq!(review["subcommand_required"], json!(true));
    let subs: Vec<&str> = review["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        subs,
        ["checks", "run", "request", "list"],
        "no submit and no accept"
    );
    let sub = |name: &str| {
        review["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap()
    };
    assert!(own_args(sub("checks")).is_empty());
    // one subject, or two values: the third is clap's refusal
    for name in ["run", "request"] {
        let positional: Vec<(&str, u64, bool)> = sub(name)["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["positional"] == json!(true))
            .map(|a| {
                (
                    a["id"].as_str().unwrap(),
                    a["index"].as_u64().unwrap(),
                    a["required"] == json!(true),
                )
            })
            .collect();
        assert_eq!(
            positional,
            [
                ("check", 1, true),
                ("subject", 2, true),
                ("second", 3, false)
            ],
            "{name}"
        );
    }
    assert_eq!(own_args(sub("run")), ["check", "subject", "second"]);
    // the relay flags are the answer's, with no run: the run comes from the session
    assert_eq!(
        own_args(sub("request")),
        [
            "check",
            "subject",
            "second",
            "reason",
            "relayed_by",
            "evidence",
            "question",
            "session_ref"
        ]
    );
    let longs: Vec<&str> = sub("request")["args"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["long"].as_str())
        .collect();
    for flag in ["reason", "relayed-by", "evidence", "question", "session"] {
        assert!(longs.contains(&flag), "{flag}: {longs:?}");
    }
    assert!(longs.iter().all(|l| !l.contains("run")), "{longs:?}");
    assert_eq!(own_args(sub("list")), ["subject", "open"]);

    // the replies, populated
    let probes = &fixture["cli"]["runtime"]["probes"];
    let stdout = |label: &str| &probes[label]["stdout"];
    assert_eq!(
        stdout("review checks"),
        &json!({"checks": [{"name": "string", "subject": "string", "verdicts": ["string"]}]})
    );
    for label in ["review run", "review request"] {
        let ok = stdout(label);
        assert_eq!(
            shape_keys(ok),
            ["case", "case_hash", "omitted", "request", "requests"]
        );
        assert_eq!(ok["case"]["kind"], json!("string"), "{label}");
        assert_eq!(
            shape_keys(&ok["requests"][0]),
            ["case", "case_hash", "request"],
            "{label}"
        );
        assert_eq!(probes[label]["exits"], json!([0]), "{label}");
    }
    let row = &stdout("review list")["requests"][0];
    assert_eq!(
        shape_keys(row),
        [
            "case_hash",
            "check",
            "mode",
            "reason",
            "request",
            "requested_by",
            "scope",
            "status",
            "subject",
            "verdicts"
        ]
    );
    assert_eq!(
        shape_keys(&row["verdicts"][0]),
        [
            "actor",
            "case_hash",
            "citations",
            "reason",
            "review",
            "run",
            "verdict"
        ]
    );
    assert_eq!(
        row["verdicts"][0]["citations"][0],
        json!({"block": "string", "note": "string"})
    );
    assert_eq!(
        row["verdicts"][0]["reason"],
        json!("null|string"),
        "a pass and a concern"
    );

    // the person's card: the verdict rows after the stored facts, and the options of the card
    let item = &stdout("pending")["items"][0];
    let rows = &item["check_verdicts?"];
    assert_eq!(
        shape_keys(&rows[0]),
        [
            "actor",
            "case_hash",
            "check",
            "citations",
            "mode",
            "reason",
            "request",
            "review",
            "run",
            "verdict"
        ]
    );
    assert_eq!(
        rows[0]["citations"][0],
        json!({"block": "string", "note": "string"})
    );
    assert_eq!(
        shape_keys(&item["options"][0]),
        ["consequences", "id", "label", "reason", "recommended"]
    );
    // the AcceptVerdict answer, and what it makes: a refusal with issues and a queue row
    let accepted = stdout("answer accept_verdict");
    assert_eq!(
        shape_keys(accepted),
        [
            "act",
            "answer",
            "assurance",
            "label",
            "landing",
            "next",
            "option",
            "ref",
            "relayed_by"
        ]
    );
    assert_eq!(probes["answer accept_verdict"]["exits"], json!([0]));
    assert_eq!(probes["approve held"]["exits"], json!([1]));
    assert_eq!(
        probes["approve held"]["stderr"]["issues"][0],
        json!({"block": "null", "code": "string", "fix": "string", "message": "string", "severity": "string"})
    );
    let not_ready = &stdout("pending")["not_ready"][0];
    assert_eq!(shape_keys(not_ready), ["issues", "ref"]);
    assert_eq!(not_ready["issues"][0]["message"], json!("string"));

    // every reply key of the earlier probes stays: the queue, its items and options, and the
    // answer, as the contract held them before ck9
    assert_eq!(
        shape_keys(stdout("pending")),
        ["items", "not_ready", "omitted", "snoozed"]
    );
    let old_item = [
        "age",
        "batch",
        "blocking",
        "card",
        "card_hash",
        "exception",
        "facts",
        "kind",
        "members",
        "options",
        "raised_at",
        "raised_by",
        "ref",
        "summary",
        "summary_by",
        "title",
        "why",
    ];
    let have = shape_keys(item);
    for key in old_item {
        assert!(
            have.iter().any(|k| k == key),
            "a pending item lost {key}: {have:?}"
        );
    }
    assert_eq!(
        have.len(),
        old_item.len() + 1,
        "check_verdicts is the one addition: {have:?}"
    );
    let answer = stdout("answer");
    for key in [
        "act",
        "answer",
        "assurance",
        "label",
        "landing",
        "next",
        "option",
        "ref",
        "relayed_by",
    ] {
        assert!(!answer[key].is_null(), "an answer lost {key}");
    }
    assert_eq!(
        shape_keys(&probes["answer"]["stderr"]),
        ["code", "fix", "message"]
    );
}

/// A source with a test hook early in a struct, a test module declaration, and product code
/// after both: a scan that stops at the first `#[cfg(test)]` never sees the lines below them.
const PLANTED: &str = r#"
struct Shared {
    seen: u8,
    #[cfg(test)]
    hook: Option<Box<dyn Fn(u8, u8) -> u8>>,
    other: u8,
}
#[cfg(test)]
mod contract;
fn early() -> char { '{' }
#[cfg(test)]
impl Shared {
    fn probe(&self) { let _ = AnswerAct::Dispute; }
}
pub const E_PLANTED: &str = "E_PLANTED";
fn parse(s: &str) -> Option<Verdict> {
    match s {
        "pass" => Some(Verdict::Pass),
        _ => None,
    }
}
fn two(s: &str) -> Verdict { match s { "a" => Verdict::Pass, "b" => Verdict::Fail, _ => x } }
fn late() -> Answer { Answer::new(AnswerAct::ResolveDispute) }
fn reads(v: Verdict) -> bool { v == Verdict::Fail || matches!(v, Verdict::Concern) }
fn arm(v: Verdict) -> u8 { match v { Verdict::Pass | Verdict::Fail => 1, _ => 0 } }
fn subject(s: &ReviewSubject) -> bool { matches!(s, ReviewSubject::Check { .. }) }
fn build(request: Hash) -> ReviewSubject { ReviewSubject::Check { request } }
#[cfg(test)]
mod tests {
    fn t() { let _ = ReviewSubject::Check { request }; let c = '}'; }
}
const AFTER: &str = "x";
fn stmt_site(x: bool) {
    #[cfg(test)]
    if x {
        let _ = 1;
    } else if !x {
        let _ = 2;
    }
    let v = Verdict::Pass;
    #[cfg(test)]
    thread_local! {
        static HOOK: u8 = const { 0 };
    }
    pub const E_X: &str = "E_X";
    #[cfg(test)]
    match x {
        true => {}
        false => {}
    }
    let w = Verdict::Fail;
}
"#;

#[test]
fn ok14_source_scan_keeps_product_code_after_an_early_test_hook() {
    let product = product_text(PLANTED);
    assert_eq!(
        product.lines().count(),
        PLANTED.lines().count(),
        "lines stay aligned"
    );
    for kept in [
        "other: u8",
        "E_PLANTED",
        "fn late",
        "const AFTER",
        "fn build",
    ] {
        assert!(
            product.contains(kept),
            "product code {kept:?} was dropped:\n{product}"
        );
    }
    for gone in [
        "hook",
        "mod contract",
        "fn probe",
        "mod tests",
        "let c = '}'",
    ] {
        assert!(
            !product.contains(gone),
            "test code {gone:?} was kept:\n{product}"
        );
    }
    // the errors row sees a constant defined after the hook
    let consts = Regex::new(r#"const\s+(E_[A-Z_]+)\s*:"#).unwrap();
    assert!(consts.is_match(&product));
}

#[test]
fn ok14_source_scan_ends_a_test_statement_and_a_test_macro_at_their_own_closer() {
    let product = product_text(PLANTED);
    for kept in [
        "let v = Verdict::Pass;",
        "pub const E_X",
        "let w = Verdict::Fail;",
    ] {
        assert!(
            product.contains(kept),
            "product code {kept:?} after a test statement or macro was dropped:\n{product}"
        );
    }
    for gone in [
        "let _ = 1;",
        "let _ = 2;",
        "thread_local",
        "static HOOK",
        "true => {}",
    ] {
        assert!(
            !product.contains(gone),
            "test code {gone:?} was kept:\n{product}"
        );
    }
    let hits = carried_writes("planted.rs", &product, &["Verdict::Pass", "Verdict::Fail"]);
    let text = hits.join("\n");
    assert!(text.contains("let v = Verdict::Pass;"), "{text}");
    assert!(text.contains("let w = Verdict::Fail;"), "{text}");
}

/// Every real source file under the crates: a blanked test item ends at its own closer. The
/// attribute line sits at an indentation; every later line of the blanked run is indented deeper,
/// except the last, which may start with a closer (`}`, `)`, `]`) at the same indentation. A run
/// that swallowed the next statement or item fails here.
#[test]
fn ok14_source_scan_blanks_no_line_outside_the_item_a_test_attribute_marks() {
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).expect("read the sources") {
            let p = e.expect("entry").path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = vec![];
    for krate in std::fs::read_dir(workspace_root().join("crates")).expect("crates") {
        let src = krate.expect("crate").path().join("src");
        if src.is_dir() {
            walk(&src, &mut files);
        }
    }
    files.sort();
    assert!(files.len() > 50, "the crates have sources");
    let indent = |l: &str| l.len() - l.trim_start().len();
    let mut offenders = vec![];
    let mut checked = 0;
    for f in files {
        let text = std::fs::read_to_string(&f).expect("read a source file");
        if text.starts_with("#![cfg(test)]") {
            continue;
        }
        let lines: Vec<&str> = text.lines().collect();
        // the lines that start inside a string, raw string or block comment: their indentation
        // is text, not code
        let mut inside = std::collections::BTreeSet::new();
        {
            let b = text.as_bytes();
            let (mut i, mut line) = (0, 0usize);
            while i < b.len() {
                if let Some(n) = skip_literal(b, i) {
                    inside.extend(
                        (line + 1..=line + b[i..n].iter().filter(|c| **c == b'\n').count())
                            .collect::<Vec<_>>(),
                    );
                    line += b[i..n].iter().filter(|c| **c == b'\n').count();
                    i = n;
                    continue;
                }
                if b[i] == b'\n' {
                    line += 1;
                }
                i += 1;
            }
        }
        for (from, to) in test_regions(&text) {
            let first = text[..from].matches('\n').count();
            let last = text[..to].matches('\n').count();
            let attr_line = lines[first];
            if !attr_line.trim_start().starts_with("#[cfg(test)]") {
                continue;
            }
            checked += 1;
            let base = indent(attr_line);
            // the item's own first line follows the attribute (and any further attributes or
            // comments); an attribute written before the item on one line has no such line
            let mut body_from = first + 1;
            if attr_line.trim() == "#[cfg(test)]" {
                while lines.get(body_from).is_some_and(|l| {
                    l.trim_start().starts_with("#[") || l.trim_start().starts_with("//")
                }) {
                    body_from += 1;
                }
                body_from += 1;
            }
            for (n, l) in lines.iter().enumerate().take(last + 1).skip(body_from) {
                if l.trim().is_empty() || indent(l) > base || inside.contains(&n) {
                    continue;
                }
                let closer = l.trim_start().starts_with(['}', ')', ']']);
                if !(closer && indent(l) == base) {
                    offenders.push(format!(
                        "{}:{}: blanked, but outside the item marked at line {}: {}",
                        f.display(),
                        n + 1,
                        first + 1,
                        l.trim()
                    ));
                }
            }
        }
    }
    assert!(checked > 100, "the sources hold test items ({checked})");
    assert!(offenders.is_empty(), "{}", offenders.join("\n"));
}

#[test]
fn ok14_source_scan_finds_a_writer_after_a_hook_and_in_a_match_arm() {
    let product = product_text(PLANTED);
    let needles = [
        "AnswerAct::Dispute",
        "AnswerAct::ResolveDispute",
        "Verdict::Pass",
        "Verdict::Concern",
        "Verdict::Fail",
        "ReviewSubject::Check",
    ];
    // the old cut at the first attribute sees none of them
    let cut = PLANTED.split("#[cfg(test)]").next().unwrap();
    assert!(carried_writes("planted.rs", cut, &needles).is_empty());
    let hits = carried_writes("planted.rs", &product, &needles);
    let text = hits.join("\n");
    // the parser arm, both arms of the one-line match, the late construction, the builder and the
    // two statements that follow a test `if` and a test macro
    assert_eq!(hits.len(), 7, "{text}");
    for want in [
        "\"pass\" => Some",
        "\"b\" => Verdict::Fail",
        "AnswerAct::ResolveDispute",
        "ReviewSubject::Check { request }",
    ] {
        assert!(text.contains(want), "no hit for {want}:\n{text}");
    }
    // reads and the test module are not hits
    for not in ["fn reads", "fn arm", "fn subject", "fn probe", "fn t()"] {
        assert!(!text.contains(not), "{not} is a read or a test:\n{text}");
    }
}

/// A carried value inside a `matches!(..)` is a read; one after the `matches!` closed, on the
/// same line, is a write.
#[test]
fn ok14_source_scan_counts_a_write_after_a_closed_matches() {
    let needles = ["Verdict::Pass"];
    let read = "fn r(v: Verdict) -> bool { matches!(v, Verdict::Pass) }\n";
    assert!(carried_writes("a.rs", read, &needles).is_empty());
    let nested = "fn r(v: Option<Verdict>) -> bool { matches!(v, Some(Verdict::Pass)) }\n";
    assert!(carried_writes("a.rs", nested, &needles).is_empty());
    let write =
        "fn w(b: bool) -> Verdict { if matches!(b, true) { Verdict::Pass } else { x() } }\n";
    assert_eq!(carried_writes("a.rs", write, &needles).len(), 1);
    assert!(!inside_matches("if matches!(b, true) { "));
    assert!(inside_matches("matches!(v, Some("));
}

/// The paths in `v` that end in an empty array: a field set the probes could not see.
fn empty_arrays(path: &str, v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Array(a) if a.is_empty() => out.push(path.to_string()),
        Value::Array(a) => a
            .iter()
            .for_each(|x| empty_arrays(&format!("{path}[]"), x, out)),
        Value::Object(m) => m
            .iter()
            .for_each(|(k, x)| empty_arrays(&format!("{path}/{k}"), x, out)),
        _ => {}
    }
}

/// The replies of the seeded project that still hold an empty array, so the fields of its
/// elements are not pinned, so a field of such an element is outside the contract this fixture
/// pins. They are empty because no project of this size holds the kind (signatures, quarantined
/// frames, upgrade steps, lineage, stale states, code files) or because the one call that fills
/// them is not worth its set-up (a conflict, a moved block, a plan note). The list is explicit
/// so that coverage is not claimed for them: a new empty array fails the test, and a path that
/// fills up must leave the list. rr2: the comparison probe's changed doc holds no section, so its
/// outline is empty; the review rows probe fills the outline rows. ck8: a case of a check that
/// reads no linked checkout holds no code, and an agent check is in no stage (`rdy_schema` lists
/// its stages as an empty array).
/// ck9: the command line's run and request hold no code for the same reason, and the held
/// version's card fills `cli/pending/stdout/not_ready`, which leaves the list. nb8: a neighbor
/// entry fills `mcp/rdy_propose/ok/consequences`, which leaves the list. TASK-1067: every
/// neighbor row carries `values` (`[]` for a created or deleted cause), so the neighbor rows'
/// member is not optional, and the probes' neighbor causes state no literal, so it is empty;
/// `rdy_write`'s rows also hold other kinds without it (D-CFC6V), so its `values?` stays.
/// ab1 (FW-AB1): `rdy_schema` lists the content fields `planned` (bool) and `since` (str), which
/// have no enum values, so their `values` are empty.
/// ain4/ain5: the unknown load refusal states no issue rows. agi6: the instruction probes run
/// with a home of their own and a project with no instruction set, so every row and menu entry
/// is built in, and those store no reason and name no selector; setup in a clean home warns of
/// nothing. m4a3: setup with hook options runs in the same clean home, so its own warnings stay
/// empty; the warnings of its hooks are in `hooks`. m4bc5: the Markdown import's reply holds the
/// same empty write-report arrays as the format-3 import's, and its refusal states no issue rows.
/// hfp5: a fork at a tag reads a project, not a dump file, so `chain` lists no input and
/// `stopped_at` is null. It writes into a new directory, so `files_kept` is empty. The load
/// summary keeps both fields as they are.
/// drv6: the old publication probes' docs hold no section and no decision, and their profiles
/// cite no decision outside the selection, so the review's outline, decision titles, decision
/// rows and dropped decisions are empty there; the review rows probe fills each of them.
/// hpt5: a port of one change into a view with no other work adds no dependency, removes and
/// cascades nothing (a replay never does), runs no check and resolves no tension, and its view
/// holds no conflict; the neighbor rows' `values` are empty as above.
/// vxs4: the Markdown import creates content blocks, so its reply lists vector rows; its blocks
/// link to nothing, so those rows share no link (the `rdy_write` rows show the links).
/// vxs6: a search refusal has no issues. vxs7: nor has a like-mode refusal.
/// Task 8 (0.61.0): `rdy_decide` and `rdy_supersede` list the content blocks near the decision
/// they create; those blocks have no link to it, so the rows share no link.
/// ae3 (0.72.0): `rdy_session` returns the overview, so its shape holds the three empty arrays
/// that `rdy_overview`'s holds, in this fixture's project: no coverage kind, no similar kind and
/// no quarantined frame.
const EMPTY_IN_FIXTURE: &[&str] = &[
    "cli/approve/stdout/consequences[]/because/values",
    "cli/approve/stdout/signatures",
    "cli/approve/stdout/warnings",
    "cli/brief/stdout/inflight/intents",
    "cli/brief/stdout/inflight/proposals",
    "cli/brief/stdout/inflight/tensions",
    "cli/brief/stdout/inflight/views",
    "cli/brief/stdout/lineage",
    "cli/brief/stdout/suspects",
    "cli/brief/stdout/will_go_stale[]/states",
    "cli/clone at/stdout/chain",
    "cli/clone at/stdout/files_kept",
    "cli/compact/stdout/notes",
    "cli/coverage/stdout/kinds",
    "cli/coverage/stdout/similar_kinds",
    "cli/diff/stdout/entries[]/fields",
    "cli/diff/stdout/entries[]/links",
    "cli/diff/stdout/entries[]/repinned",
    "cli/export/stdout/warnings",
    "cli/fsck/stdout/open_report/quarantined",
    "cli/fsck/stdout/quarantine",
    "cli/import md/stdout/consequences",
    "cli/import md/stdout/on_change/checks",
    "cli/import md/stdout/on_change/resolved",
    "cli/import md/stdout/on_change/tensions",
    "cli/import md/stdout/suggestions",
    "cli/inbox/stdout/entries",
    "cli/instructions full/stdout/instructions[]/reason",
    "cli/instructions full/stdout/menu[]/hints",
    "cli/instructions/stdout/instructions[]/reason",
    "cli/instructions/stdout/menu[]/hints",
    "cli/log/stdout[]/dispute/disputes",
    "cli/log/stdout[]/rebased_from",
    "cli/new doc/stdout/consequences",
    "cli/new doc/stdout/on_change/checks",
    "cli/new doc/stdout/on_change/resolved",
    "cli/new doc/stdout/on_change/tensions",
    "cli/new doc/stdout/suggestions",
    "cli/new doc/stdout/warnings",
    "cli/new folder/stdout/consequences",
    "cli/new folder/stdout/coverage/pages",
    "cli/new folder/stdout/on_change/checks",
    "cli/new folder/stdout/on_change/resolved",
    "cli/new folder/stdout/on_change/tensions",
    "cli/new folder/stdout/suggestions",
    "cli/new folder/stdout/warnings",
    "cli/plan/stdout/notes",
    "cli/propose/stdout/blocking",
    "cli/propose/stdout/conflicts",
    "cli/propose/stdout/consequences",
    "cli/propose/stdout/issues",
    "cli/propose/stdout/plan/items",
    "cli/propose/stdout/tensions",
    "cli/propose/stdout/warnings",
    "cli/publication check against/stdout/disclosure/added_docs",
    "cli/publication check against/stdout/disclosure/changed_docs[]/decisions",
    "cli/publication check against/stdout/disclosure/changed_docs[]/outline",
    "cli/publication check against/stdout/disclosure/changed_folders",
    "cli/publication check against/stdout/disclosure/changed_outside_docs",
    "cli/publication check against/stdout/disclosure/new_references",
    "cli/publication check against/stdout/disclosure/redactions",
    "cli/publication check against/stdout/references/dropped_decisions/rows",
    "cli/publication check against/stdout/references/links_outside/rows",
    "cli/publication check against/stdout/references/rows",
    "cli/publication check against/stdout/warnings",
    "cli/publication check first/stdout/included/rows[]/decision_titles",
    "cli/publication check first/stdout/included/rows[]/outline",
    "cli/publication check first/stdout/references/dropped_decisions/rows",
    "cli/publication check first/stdout/references/links_outside/rows",
    "cli/publication check first/stdout/references/rows",
    "cli/publication check first/stdout/warnings",
    "cli/remote list/stdout/remotes",
    "cli/remote list/stdout/warnings",
    "cli/review request/stdout/case/code",
    "cli/review request/stdout/requests[]/case/code",
    "cli/review run/stdout/case/code",
    "cli/review run/stdout/requests[]/case/code",
    "cli/rule add card/stdout/card/exceptions",
    "cli/rule add card/stdout/cards",
    "cli/rule add person/stdout/landing/consequences",
    "cli/rule add person/stdout/landing/signatures",
    "cli/rule add person/stdout/landing/warnings",
    "cli/rule add/stdout/landing?/consequences",
    "cli/rule add/stdout/landing?/signatures",
    "cli/rule add/stdout/landing?/warnings",
    "cli/rule answer/stdout/landing?/consequences",
    "cli/rule answer/stdout/landing?/signatures",
    "cli/rule answer/stdout/landing?/warnings",
    "cli/rule answer/stdout/remaining_cards?[]/card/members",
    "cli/rule edit card/stdout/card/members",
    "cli/rule edit card/stdout/cards[]/card/members",
    "cli/rule edit/stdout/landing/consequences",
    "cli/rule edit/stdout/landing/signatures",
    "cli/rule edit/stdout/landing/warnings",
    "cli/rule remove/stdout/landing/consequences",
    "cli/rule remove/stdout/landing/signatures",
    "cli/rule remove/stdout/landing/warnings",
    "cli/setup hooks/stdout/warnings",
    "cli/setup/stdout/warnings",
    "cli/show landing/stdout/diff/entries[]/fields",
    "cli/show landing/stdout/diff/entries[]/links",
    "cli/show landing/stdout/diff/entries[]/repinned",
    "cli/show landing/stdout/landing/dispute/disputes",
    "cli/show landing/stdout/landing/rebased_from",
    "cli/show/stdout/suspects",
    "cli/status/stdout/coverage/kinds",
    "cli/status/stdout/coverage/similar_kinds",
    "cli/status/stdout/open_report/quarantined",
    "cli/status/stdout/quarantine",
    "cli/status/stdout/warnings",
    "cli/tag/stdout/signatures",
    "cli/trace/stdout/decisions[]/accepted_in/dispute/disputes",
    "cli/trace/stdout/edges",
    "cli/trace/stdout/frontier",
    "cli/trace/stdout/introduced/dispute/disputes",
    "cli/trace/stdout/premises",
    "cli/trace/stdout/questions",
    "cli/trace/stdout/sources",
    "cli/undo/stdout/cascaded",
    "cli/undo/stdout/conflicts",
    "cli/undo/stdout/consequences",
    "cli/undo/stdout/included",
    "cli/undo/stdout/on_change/checks",
    "cli/undo/stdout/on_change/resolved",
    "cli/undo/stdout/on_change/tensions",
    "cli/upgrade/stdout/steps",
    "cli/view replay port/stdout/added_deps",
    "cli/view replay port/stdout/cascaded",
    "cli/view replay port/stdout/conflicts",
    "cli/view replay port/stdout/consequences[]/because/values",
    "cli/view replay port/stdout/on_change/checks",
    "cli/view replay port/stdout/on_change/resolved",
    "cli/view replay port/stdout/on_change/tensions",
    "cli/view replay port/stdout/removed",
    "cli/view show port/stdout/conflicts",
    "cli/view show/stdout/conflicts",
    "mcp/rdy_alternatives list/ok/sets",
    "mcp/rdy_answer elicit mixed/refused/issues",
    "mcp/rdy_answer elicit unavailable/refused/issues",
    "mcp/rdy_answer/ok/landing/|null/consequences[]/because/values",
    "mcp/rdy_answer/ok/landing/|null/warnings",
    "mcp/rdy_answer/ok/signatures?",
    "mcp/rdy_answer/refused/issues",
    "mcp/rdy_brief/ok/inflight/intents",
    "mcp/rdy_brief/ok/inflight/proposals",
    "mcp/rdy_brief/ok/inflight/tensions",
    "mcp/rdy_brief/ok/inflight/views",
    "mcp/rdy_brief/ok/lineage",
    "mcp/rdy_brief/ok/suspects",
    "mcp/rdy_brief/ok/will_go_stale[]/states",
    "mcp/rdy_clone/ok/chain",
    "mcp/rdy_clone/ok/files_kept",
    "mcp/rdy_compact/ok/notes",
    "mcp/rdy_context/ok/children",
    "mcp/rdy_context/ok/suspects",
    "mcp/rdy_context/refused/issues",
    "mcp/rdy_coverage/ok/kinds",
    "mcp/rdy_coverage/ok/similar_kinds",
    "mcp/rdy_decide/ok/consequences",
    "mcp/rdy_decide/ok/on_change/checks",
    "mcp/rdy_decide/ok/on_change/resolved",
    "mcp/rdy_decide/ok/on_change/tensions",
    "mcp/rdy_decide/ok/related_decisions",
    "mcp/rdy_decide/ok/suggestions",
    "mcp/rdy_decide/ok/vector_neighbors[]/links",
    "mcp/rdy_decide/ok/warnings",
    "mcp/rdy_diff/ok/entries[]/fields",
    "mcp/rdy_diff/ok/entries[]/links",
    "mcp/rdy_diff/ok/entries[]/repinned",
    "mcp/rdy_export single/refused/issues",
    "mcp/rdy_export/ok/warnings",
    "mcp/rdy_hook check/refused/issues",
    "mcp/rdy_hook install/refused/issues",
    "mcp/rdy_import md without flag/refused/issues",
    "mcp/rdy_import md/ok/consequences",
    "mcp/rdy_import md/ok/on_change/checks",
    "mcp/rdy_import md/ok/on_change/resolved",
    "mcp/rdy_import md/ok/on_change/tensions",
    "mcp/rdy_import md/ok/suggestions",
    "mcp/rdy_import md/ok/vector_neighbors[]/links",
    "mcp/rdy_import reader/refused/issues",
    "mcp/rdy_import unknown key/refused/issues",
    "mcp/rdy_import/ok/consequences",
    "mcp/rdy_import/ok/on_change/checks",
    "mcp/rdy_import/ok/on_change/resolved",
    "mcp/rdy_import/ok/on_change/tensions",
    "mcp/rdy_import/ok/related_decisions",
    "mcp/rdy_import/ok/suggestions",
    "mcp/rdy_instructions full/ok/instructions[]/reason",
    "mcp/rdy_instructions full/ok/menu[]/hints",
    "mcp/rdy_instructions unknown load/refused/issues",
    "mcp/rdy_instructions/ok/instructions[]/reason",
    "mcp/rdy_instructions/ok/menu[]/hints",
    "mcp/rdy_log landing/ok/diff/entries[]/fields",
    "mcp/rdy_log landing/ok/diff/entries[]/links",
    "mcp/rdy_log landing/ok/diff/entries[]/repinned",
    "mcp/rdy_log landing/ok/landing/dispute/disputes",
    "mcp/rdy_log landing/ok/landing/rebased_from",
    "mcp/rdy_log/ok[]/dispute/disputes",
    "mcp/rdy_log/ok[]/rebased_from",
    "mcp/rdy_overview/ok/coverage/kinds",
    "mcp/rdy_overview/ok/coverage/similar_kinds",
    "mcp/rdy_overview/ok/open_report/quarantined",
    "mcp/rdy_pending/ok/not_ready",
    "mcp/rdy_plan/ok/notes",
    "mcp/rdy_propose/ok/blocking",
    "mcp/rdy_propose/ok/conflicts",
    "mcp/rdy_propose/ok/consequences[]/because/values",
    "mcp/rdy_propose/ok/issues",
    "mcp/rdy_publication_check against/ok/disclosure/added_docs",
    "mcp/rdy_publication_check against/ok/disclosure/changed_docs[]/decisions",
    "mcp/rdy_publication_check against/ok/disclosure/changed_docs[]/outline",
    "mcp/rdy_publication_check against/ok/disclosure/changed_folders",
    "mcp/rdy_publication_check against/ok/disclosure/changed_outside_docs",
    "mcp/rdy_publication_check against/ok/disclosure/new_references",
    "mcp/rdy_publication_check against/ok/disclosure/redactions",
    "mcp/rdy_publication_check against/ok/references/dropped_decisions/rows",
    "mcp/rdy_publication_check against/ok/references/links_outside/rows",
    "mcp/rdy_publication_check against/ok/references/rows",
    "mcp/rdy_publication_check against/ok/warnings",
    "mcp/rdy_publication_check first/ok/included/rows[]/decision_titles",
    "mcp/rdy_publication_check first/ok/included/rows[]/outline",
    "mcp/rdy_publication_check first/ok/references/dropped_decisions/rows",
    "mcp/rdy_publication_check first/ok/references/links_outside/rows",
    "mcp/rdy_publication_check first/ok/references/rows",
    "mcp/rdy_publication_check first/ok/warnings",
    // Query refusals deliberately carry no validation issues.
    "mcp/rdy_query cursor refused/refused/issues",
    "mcp/rdy_query cursor stale/refused/issues",
    "mcp/rdy_query empty/ok/rows",
    "mcp/rdy_query source and syntax refused/refused/issues",
    "mcp/rdy_query source refused/refused/issues",
    "mcp/rdy_query syntax refused/refused/issues",
    "mcp/rdy_query token cap refused/refused/issues",
    "mcp/rdy_review request/ok/case/code",
    "mcp/rdy_review request/ok/requests[]/case/code",
    "mcp/rdy_review run/ok/case/code",
    "mcp/rdy_review run/ok/requests[]/case/code",
    "mcp/rdy_review_next decision_review/ok/case/code",
    "mcp/rdy_review_next/ok/case/entities",
    "mcp/rdy_review_next/refused/issues",
    "mcp/rdy_review_submit/refused/issues",
    "mcp/rdy_revoke/ok/consequences",
    "mcp/rdy_revoke/ok/on_change/checks",
    "mcp/rdy_revoke/ok/on_change/resolved",
    "mcp/rdy_revoke/ok/on_change/tensions",
    "mcp/rdy_revoke/ok/suggestions",
    "mcp/rdy_rule add person/ok/landing/consequences",
    "mcp/rdy_rule add person/ok/landing/signatures",
    "mcp/rdy_rule add person/ok/landing/warnings",
    "mcp/rdy_rule add/ok/landing?/consequences",
    "mcp/rdy_rule add/ok/landing?/signatures",
    "mcp/rdy_rule add/ok/landing?/warnings",
    "mcp/rdy_rule add/refused/issues",
    "mcp/rdy_rule answer/ok/landing?/consequences",
    "mcp/rdy_rule answer/ok/landing?/signatures",
    "mcp/rdy_rule answer/ok/landing?/warnings",
    "mcp/rdy_rule answer/ok/remaining_cards?[]/card/members",
    "mcp/rdy_rule answer/refused/issues",
    "mcp/rdy_rule card/ok/cards[]/card/members",
    "mcp/rdy_rule edit/ok/landing/consequences",
    "mcp/rdy_rule edit/ok/landing/signatures",
    "mcp/rdy_rule edit/ok/landing/warnings",
    "mcp/rdy_rule remove/ok/landing/consequences",
    "mcp/rdy_rule remove/ok/landing/signatures",
    "mcp/rdy_rule remove/ok/landing/warnings",
    "mcp/rdy_rule remove/refused/issues",
    "mcp/rdy_schema/ok/checks?/agent[]/stages",
    "mcp/rdy_schema/ok/children?",
    "mcp/rdy_schema/ok/fields?/planned/values",
    "mcp/rdy_schema/ok/fields?/since/values",
    "mcp/rdy_search like refused/refused/issues",
    "mcp/rdy_search refused/refused/issues",
    "mcp/rdy_session/ok/overview/coverage/kinds",
    "mcp/rdy_session/ok/overview/coverage/similar_kinds",
    "mcp/rdy_session/ok/overview/open_report/quarantined",
    "mcp/rdy_supersede/ok/consequences",
    "mcp/rdy_supersede/ok/on_change/checks",
    "mcp/rdy_supersede/ok/on_change/resolved",
    "mcp/rdy_supersede/ok/on_change/tensions",
    "mcp/rdy_supersede/ok/suggestions",
    "mcp/rdy_supersede/ok/vector_neighbors[]/links",
    "mcp/rdy_supersede/ok/warnings",
    "mcp/rdy_tag/ok/signatures",
    "mcp/rdy_trace/ok/decisions[]/accepted_in?/dispute/disputes",
    "mcp/rdy_trace/ok/frontier",
    "mcp/rdy_trace/ok/introduced/dispute/disputes",
    "mcp/rdy_trace/ok/premises",
    "mcp/rdy_trace/ok/questions",
    "mcp/rdy_trace/ok/sources",
    "mcp/rdy_upgrade/ok/steps",
    "mcp/rdy_view compare/ok/added[]/fields",
    "mcp/rdy_view compare/ok/conflicted",
    "mcp/rdy_view compare/ok/deleted",
    "mcp/rdy_view compare/ok/moved",
    "mcp/rdy_view replay port/ok/added_deps",
    "mcp/rdy_view replay port/ok/cascaded",
    "mcp/rdy_view replay port/ok/conflicts",
    "mcp/rdy_view replay port/ok/consequences[]/because/values",
    "mcp/rdy_view replay port/ok/on_change/checks",
    "mcp/rdy_view replay port/ok/on_change/resolved",
    "mcp/rdy_view replay port/ok/on_change/tensions",
    "mcp/rdy_view replay port/ok/removed",
    "mcp/rdy_view show port/ok/conflicts",
    "mcp/rdy_view show/ok/conflicts",
    "mcp/rdy_view undo/refused/issues",
    "mcp/rdy_write/ok/consequences[]/because/values?",
    "mcp/rdy_write/ok/on_change/resolved",
    "mcp/rdy_write/ok/suggestions",
];

#[test]
fn ok14_probes_see_populated_replies() {
    let fixture = read_fixture();
    let mut empty = vec![];
    empty_arrays("cli", &fixture["cli"]["runtime"]["probes"], &mut empty);
    empty_arrays("mcp", &fixture["mcp"]["result_fields"], &mut empty);
    empty.sort();
    empty.dedup();
    let allowed: Vec<String> = EMPTY_IN_FIXTURE.iter().map(|s| (*s).to_string()).collect();
    assert_eq!(
        empty, allowed,
        "empty arrays in the probe shapes hide the fields of their elements"
    );
    // the tension, suspect, pending item and tag the brief names are in the shapes
    let mcp = &fixture["mcp"]["result_fields"];
    assert!(mcp["rdy_tensions"]["ok"]["tensions"][0]["sides"][0]["actor"].is_string());
    assert!(mcp["rdy_suspects"]["ok"]["items"][0]["target"].is_string());
    assert!(mcp["rdy_pending"]["ok"]["items"][0]["card_hash"].is_string());
    assert!(mcp["rdy_tags"]["ok"]["versions"][0]["name"].is_string());
    let cli = &fixture["cli"]["runtime"]["probes"];
    assert!(cli["tensions"]["stdout"]["tensions"][0]["id"].is_string());
    assert!(cli["suspects"]["stdout"]["items"][0]["target"].is_string());
    assert!(cli["pending"]["stdout"]["items"][0]["card_hash"].is_string());
    assert!(cli["tags"]["stdout"]["versions"][0]["name"].is_string());
    // agi6: the instruction replies hold rows and a menu, with their fields in the shape
    for reply in [
        &mcp["rdy_instructions"]["ok"],
        &mcp["rdy_instructions full"]["ok"],
        &cli["instructions"]["stdout"],
        &cli["instructions full"]["stdout"],
    ] {
        assert_eq!(
            shape_keys(&reply["instructions"][0]),
            ["id", "layer", "locked", "reason", "ruleset", "text"],
            "{reply}"
        );
        assert_eq!(
            shape_keys(&reply["menu"][0]),
            ["hints", "id", "layer", "name", "required", "tokens", "when"],
            "{reply}"
        );
    }
    // the writer, answer and review tools were called and answered
    for tool in [
        "rdy_write",
        "rdy_decide",
        "rdy_supersede",
        "rdy_revoke",
        "rdy_propose",
        "rdy_answer",
        "rdy_tag",
        "rdy_resolve",
        "rdy_review_next",
        "rdy_review_submit",
        "rdy_view create",
        "rdy_intent post",
    ] {
        assert!(mcp[tool]["ok"].is_object(), "{tool} has no recorded result");
    }
    for refusal in ["rdy_answer", "rdy_review_submit"] {
        assert!(
            mcp[refusal]["refusal_codes"]
                .as_array()
                .is_some_and(|c| !c.is_empty()),
            "{refusal} has no recorded refusal"
        );
    }
    for cmd in [
        "answer",
        "approve",
        "tag",
        "propose",
        "new doc",
        "new folder",
        "view new",
        "intent post",
    ] {
        assert!(
            cli[cmd]["stdout"].is_object(),
            "{cmd} has no recorded result"
        );
    }
}

#[test]
fn ok14_probes_account_for_every_command() {
    let fixture = read_fixture();
    let probed: Vec<&String> = fixture["cli"]["runtime"]["probes"]
        .as_object()
        .expect("probes")
        .keys()
        .collect();
    let listed = fixture["cli"]["runtime"]["not_probed_commands"]
        .as_object()
        .expect("the commands that are not probed");
    let covered = |path: &str| {
        probed
            .iter()
            .any(|l| *l == path || l.starts_with(&format!("{path} ")))
            || listed.contains_key(path)
    };
    let mut paths = vec![];
    for top in fixture["cli"]["tree"]["subcommands"]
        .as_array()
        .expect("commands")
    {
        let name = top["name"].as_str().expect("name");
        paths.push(name.to_string());
        for sub in top["subcommands"].as_array().into_iter().flatten() {
            paths.push(format!("{name} {}", sub["name"].as_str().expect("name")));
        }
    }
    for path in &paths {
        let parent = path.split(' ').next().unwrap_or_default();
        let probed_here = probed
            .iter()
            .any(|l| *l == path || l.starts_with(&format!("{path} ")));
        let ok = if path.contains(' ') {
            covered(path) || listed.contains_key(parent)
        } else {
            // a command with subcommands is covered when each of them is, or when it is listed
            let has_subs = paths.iter().any(|p| p.starts_with(&format!("{path} ")));
            covered(path) || (has_subs && probed_here)
        };
        assert!(
            ok,
            "the command `{path}` is neither probed nor listed in CLI_NOT_CAPTURED"
        );
    }
    for path in listed.keys() {
        assert!(
            paths.contains(path),
            "`{path}` is listed but is not a command"
        );
        assert!(
            !probed.contains(&path),
            "`{path}` is probed and listed as not probed"
        );
    }
    // every tool is probed or listed, and each unprobed operation is one the tool takes
    let mcp = &fixture["mcp"];
    let results = mcp["result_fields"].as_object().expect("results");
    let skipped = mcp["result_fields_not_captured"]
        .as_object()
        .expect("not captured");
    for name in mcp["tool_names"].as_array().expect("tools") {
        let name = name.as_str().expect("name");
        assert!(
            results
                .keys()
                .any(|k| k == name || k.starts_with(&format!("{name} ")))
                || skipped.contains_key(name),
            "{name} is neither probed nor listed"
        );
    }
    for op in mcp["ops_not_probed"].as_object().expect("ops").keys() {
        let (tool, verb) = op.split_once(' ').expect("`tool op`");
        let text = mcp["tools"][tool]["input_schema"]["properties"]["op"]["description"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains(verb),
            "{tool} has no operation {verb}: {text}"
        );
        assert!(!results.contains_key(op), "{op} is probed and listed");
    }
}

#[test]
fn ok14_probe_shapes_merge_every_array_element() {
    let v = json!({"items": [{"a": 1, "keep": {"x": 1}}, {"a": 2, "b": "text"}, {"a": null, "keep": {"y": true}}], "empty": []});
    assert_eq!(
        shape(&v),
        json!({
            "items": [{"a": "null|number", "b?": "string", "keep?": {"x?": "number", "y?": "bool"}}],
            "empty": [],
        })
    );
    // a member named by an id is one entry whatever the id
    assert_eq!(
        shape(&json!({"d-AAAAA": 1, "d-BBBBB": 2, "name": 3})),
        json!({"<id>": "number", "name": "number"})
    );
    // an empty array adds nothing to a merge, and a value after a null keeps its shape
    assert_eq!(
        shape(&json!([[], [{"k": 1}], null])),
        json!([{"|null": [{"k": "number"}]}])
    );
}

/// mh7 (D-4YRQ4, D-KQ4CA): the compact change adds exactly one tool, one CLI command and the byte
/// keys, and takes nothing away. The tool takes `dry_run` and nothing else; the report has six
/// keys, and a row of `by_kind` four; `rdy status --json` and `rdy fsck` gain `log_bytes`,
/// `removed_bytes` and `by_kind`. The daemon op is pinned by `ctl2_ops_are_named_and_an_unknown_op_names_them`
/// alone, since this fixture has no daemon op member.
#[test]
fn mh7_new_surfaces_preserve_the_release_contract() {
    let fixture = read_released();
    let mcp = &fixture["mcp"];
    // 57 tools before; one more (and ain4's rdy_instructions and rtc5's rdy_rule), and the earlier ones stay
    let names: Vec<&str> = mcp["tool_names"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_str().unwrap())
        .collect();
    // rtc5 adds `rdy_rule`
    assert_eq!(names.len(), 60);
    assert!(names.contains(&"rdy_rule"));
    assert!(names.contains(&"rdy_compact"));
    for kept in [
        "rdy_upgrade",
        "rdy_dump",
        "rdy_load",
        "rdy_clone",
        "rdy_stream_check",
    ] {
        assert!(names.contains(&kept), "{kept}");
    }
    let schema = &mcp["tools"]["rdy_compact"]["input_schema"];
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(
        shape_keys(&schema["properties"]),
        ["dry_run"],
        "one property"
    );
    assert_eq!(
        schema["properties"]["dry_run"]["description"],
        "true: report bytes without punching holes. Default false."
    );
    // the report: six keys, and four in a row (sorted here; the report serializes them in the
    // order the decision lists: log, removed, punched, on-disk, by kind, notes)
    let report = &mcp["result_fields"]["rdy_compact"]["ok"];
    assert_eq!(
        shape_keys(report),
        [
            "by_kind",
            "log_bytes",
            "notes",
            "on_disk_bytes",
            "punched_bytes",
            "removed_bytes"
        ]
    );
    assert_eq!(
        shape_keys(&report["by_kind"][0]),
        ["bytes", "kind", "name", "removed_bytes"]
    );
    // the command: one flag of its own, and the earlier ones stay
    let tree = &fixture["cli"]["tree"];
    let top: Vec<&str> = tree["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        top.len(),
        COMMANDS_BEFORE_CK9.len() + 5,
        "review, compact, ain5's instructions and setup, and rtc6's rule"
    );
    for kept in COMMANDS_BEFORE_CK9 {
        assert!(top.contains(&kept), "{kept}");
    }
    let compact = tree["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "compact")
        .expect("the compact command");
    assert_eq!(own_args(compact), ["dry_run"]);
    assert_eq!(compact["subcommands"], json!([]));
    // status and fsck gain the byte keys and keep the keys they had
    let runtime = &fixture["cli"]["runtime"]["probes"];
    for (label, kept) in [
        ("status", ["landings", "open_report", "quarantine", "seq"]),
        ("fsck", ["frames", "landings", "open_report", "quarantine"]),
    ] {
        let stdout = &runtime[label]["stdout"];
        let keys = shape_keys(stdout);
        for key in ["log_bytes", "removed_bytes", "by_kind"]
            .iter()
            .chain(&kept)
        {
            assert!(
                keys.iter().any(|k| k == key),
                "{label} lacks {key}: {keys:?}"
            );
        }
        assert_eq!(
            shape_keys(&stdout["by_kind"][0]),
            ["bytes", "kind", "name", "removed_bytes"],
            "{label}"
        );
    }
    // the compact command's own probe
    assert_eq!(
        shape_keys(&runtime["compact"]["stdout"]),
        shape_keys(report)
    );
}

/// The default person place of an isolated home, with a store that must never be read.
struct NoStoreHost(PathBuf);

impl PersonHost for NoStoreHost {
    fn locate(&self) -> Result<PersonSource, RdyError> {
        Ok(PersonSource {
            path: PersonPath::Default(self.0.clone()),
            origin: None,
            warnings: vec![],
            config_file: None,
        })
    }

    fn fetch(
        &self,
        _meta: &Path,
        _load: &LoadRequest,
        _caller: &Caller,
    ) -> Result<Contribution, RdyError> {
        panic!("a missing rules project is not read");
    }
}

/// Whether every value `v` states is a session value: none is the base's static digest that
/// `rows` (the bundle's expectation) states for the same row.
fn session_valued(v: &Value, rows: &Value) {
    let re = Regex::new(r"kf-[0-9a-f]{8}").expect("the value pattern");
    let fixed: std::collections::BTreeSet<String> = re
        .find_iter(&rows.to_string())
        .map(|m| m.as_str().to_string())
        .collect();
    let live: Vec<String> = re
        .find_iter(&v.to_string())
        .map(|m| m.as_str().to_string())
        .collect();
    assert_eq!(live.len(), fixed.len(), "one value for each owner: {v}");
    assert!(
        live.iter().all(|x| !fixed.contains(x)),
        "a static value: {v}"
    );
}

/// The rows and menu that the committed guide bundle and tool table say a full reply holds. The
/// final row of a ruleset that owns tools carries its value's line (D-Y18E1); the value hashes the
/// bundle's source rows. Computed here and not by the code under test.
fn bundle_reply(bundle: &Value, table: &Value) -> (Value, Value) {
    let (mut rows, mut menu) = (vec![], vec![]);
    for set in bundle["rulesets"].as_array().expect("rulesets") {
        let handle = format!("rdy:{}", set["name"].as_str().expect("a name"));
        let tools: Vec<&str> = table
            .as_array()
            .expect("the table's rows")
            .iter()
            .filter(|row| row["ruleset"] == handle.as_str())
            .map(|row| row["tool"].as_str().expect("a tool"))
            .collect();
        let source_rows = set["rows"].as_array().expect("rows");
        let source: String = source_rows
            .iter()
            .map(|row| row["text"].as_str().expect("a text"))
            .collect();
        let digest: String = Sha256::digest(source.as_bytes())
            .iter()
            .take(4)
            .map(|b| format!("{b:02x}"))
            .collect();
        let mut bytes = 0usize;
        for (index, row) in source_rows.iter().enumerate() {
            let mut text = row["text"].as_str().expect("a text").to_string();
            if !tools.is_empty() && index + 1 == source_rows.len() {
                if !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&format!(
                    "On every call to a tool in this ruleset, pass kungfu: \"kf-{digest}\". Tools: {}.\n",
                    tools.join(", ")
                ));
            }
            bytes += text.len();
            rows.push(json!({
                "id": row["id"], "ruleset": handle, "text": text, "layer": "rdy",
                "locked": row["locked"], "reason": [],
            }));
        }
        menu.push(json!({
            "id": handle, "name": set["title"], "when": set["when"], "layer": "rdy",
            "required": set["required"], "tokens": bytes.div_ceil(4), "hints": [],
        }));
    }
    (Value::Array(rows), Value::Array(menu))
}

/// agi6 (D-GEKKY): in an isolated home the CLI, MCP and the engine deliver the same built-in rows
/// and menu, and those are the committed bundle's; the release's own checker accepts this binary.
#[test]
fn agi6_release_surface_exposes_full_and_builtin_rows() {
    let world = rdy_qa::instructions::World::new();
    let bundle_path = workspace_root().join("release/agent-guide.json");
    let bundle: Value =
        serde_json::from_slice(&std::fs::read(&bundle_path).expect("the bundle")).expect("JSON");
    let table_path = workspace_root().join("crates/rdy-engine/kungfu-tools.json");
    let table: Value =
        serde_json::from_slice(&std::fs::read(&table_path).expect("the table")).expect("JSON");
    let (rows, menu) = bundle_reply(&bundle, &table);
    assert_eq!(rows.as_array().unwrap().len(), 14);
    let lines = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["text"].as_str().unwrap().contains("pass kungfu: \"kf-"))
        .count();
    assert_eq!(lines, 9, "one line for each ruleset that owns tools");
    assert_eq!(menu.as_array().unwrap().len(), 12);
    let required: Vec<&Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["ruleset"] == "rdy:bootstrap")
        .collect();
    assert_eq!(required.len(), 3);

    // the engine, with no project
    let load = LoadRequest::parse(&[]).expect("no load");
    let caller = Caller {
        actor: "agent:qa".into(),
        run: None,
    };
    let host = NoStoreHost(world.default_meta());
    let values = rdy_engine::kungfu_session::SessionValues::ephemeral().expect("a secret");
    let engine = |load: &LoadRequest| {
        serde_json::to_value(
            deliver_valued(None, load, &caller, Some(&host), &values)
                .expect("deliver")
                .reply,
        )
        .expect("a reply")
    };
    let full = engine(&load.clone().with_full(true));
    assert_eq!(unvalued(&full["instructions"]), unvalued(&rows));
    session_valued(&full["instructions"], &rows);
    assert_eq!(full["menu"], menu);
    let base = engine(&load);
    assert_eq!(
        unvalued(&base["instructions"]),
        unvalued(&Value::Array(
            required.iter().map(|r| (*r).clone()).collect()
        )),
        "the bootstrap alone arrives without full"
    );
    assert_eq!(base["menu"], menu, "the menu is the same either way");

    // the CLI and both shapes of MCP, in a project and with no project
    let dir = world.project();
    let (ok, cli) = world.json(dir.path(), &["instructions", "--full"]);
    assert!(ok, "{cli}");
    assert_eq!(unvalued(&cli["instructions"]), unvalued(&rows));
    session_valued(&cli["instructions"], &rows);
    assert_eq!(cli["menu"], menu);
    let (ok, cli_base) = world.json(dir.path(), &["instructions"]);
    assert!(ok, "{cli_base}");
    assert_eq!(
        unvalued(&cli_base["instructions"]),
        unvalued(&base["instructions"])
    );
    assert_eq!(cli_base["menu"], menu);
    let mut c = world.mcp(dir.path());
    assert!(
        c.call(
            "rdy_session",
            json!({"actor": "agent:qa", "run": "agi6", "role": "reader"})
        )
        .is_ok()
    );
    let mcp = c.call("rdy_instructions", json!({"full": true})).ok();
    assert_eq!(
        unvalued(&mcp),
        unvalued(&cli),
        "the same JSON from MCP and the CLI, each with its caller's values"
    );
    let mcp_base = c.call("rdy_instructions", json!({})).ok();
    assert_eq!(unvalued(&mcp_base), unvalued(&cli_base));
    drop(c);
    let elsewhere = tempfile::tempdir().expect("a folder with no project");
    let mut outside = rdy_qa::fixtures::rdy_command();
    outside
        .args(["--json", "instructions", "--full"])
        .envs(world.env())
        .env_remove("RDY_ACTOR")
        .env_remove("RDY_RUN")
        .current_dir(elsewhere.path());
    let out = output_within(&mut outside, Duration::from_secs(120)).expect("run rdy");
    assert!(out.status.success(), "{out:?}");
    let reply: Value = serde_json::from_slice(&out.stdout).expect("JSON");
    assert_eq!(unvalued(&reply["instructions"]), unvalued(&rows));
    session_valued(&reply["instructions"], &rows);
    assert_eq!(reply["menu"], menu);

    // the input and the flag are in the public surface
    let fixture = read_fixture();
    let schema = &fixture["mcp"]["tools"]["rdy_instructions"]["input_schema"]["properties"];
    assert_eq!(shape_keys(schema), ["full", "kungfu", "load"]);
    let command = fixture["cli"]["tree"]["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "instructions")
        .expect("the instructions command");
    assert_eq!(own_args(command), ["load", "profile", "full"]);

    // the check that the release runs on the packaged binary accepts this binary as it stands
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output();
    if !python.is_ok_and(|o| o.status.success()) {
        skip::skip(
            &rdy_qa::test_name!("agi6_release_surface_exposes_full_and_builtin_rows"),
            Why::Prerequisite,
            "python3 is not on PATH",
        );
        return;
    }
    let checked = std::process::Command::new("python3")
        .args(["-I", "-B"])
        .arg(workspace_root().join("scripts/release/guide.py"))
        .arg("check-binary")
        .arg("--binary")
        .arg(rdy_qa::fixtures::rdy_bin())
        .arg("--bundle")
        .arg(&bundle_path)
        .arg("--sidecar")
        .arg(workspace_root().join("release/agent-guide.sha256"))
        .arg("--table")
        .arg(&table_path)
        .output()
        .expect("run the checker");
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
}

/// kfu6 (D-Y18E1, D-EQ96Q): the released surface kept the argument undisclosed. In the frozen
/// 0.72.0 fixture every tool's input schema stays closed and holds no word of it; the current
/// fixture and the live listing name it on every tool but the session's, with no value; the errors reference names only the code `W_KUNGFU`,
/// with no parameter, no way to send a value and no value. The other mentions name the private
/// secret and its file, in the two pinned texts of the refusal when it cannot be read.
#[test]
fn kfu6_release_surface_keeps_argument_undisclosed() {
    let fixture = read_fixture();
    let released: Value = serde_json::from_slice(
        &std::fs::read(
            qa_root()
                .join("fixtures/contracts")
                .join(crate::release_0740_contract::PREDECESSOR),
        )
        .expect("the frozen fixture"),
    )
    .expect("JSON");
    let tools = released["mcp"]["tools"].as_object().expect("the tools");
    assert!(tools.len() > 20, "the tools are in the fixture");
    for (name, tool) in tools {
        let schema = &tool["input_schema"];
        assert_eq!(
            schema["additionalProperties"],
            json!(false),
            "{name} is closed"
        );
        let text = schema.to_string().to_lowercase();
        assert!(
            !text.contains("kungfu") && !text.contains("kf-"),
            "{name}: {text}"
        );
        assert!(
            schema["properties"].get("kungfu").is_none(),
            "{name} lists the argument"
        );
    }
    // D-EQ96Q: the current fixture and the live listing name the argument on every tool but the
    // session's, with no value
    for (name, tool) in fixture["mcp"]["tools"].as_object().expect("the tools") {
        let schema = &tool["input_schema"];
        assert!(!schema.to_string().contains("kf-"), "{name}");
        assert_eq!(
            schema["properties"].get("kungfu").is_some(),
            name != "rdy_session",
            "{name}"
        );
        assert_eq!(schema["additionalProperties"], json!(false), "{name}");
    }
    let (d, r) = rdy_qa::fixtures::project();
    drop(r);
    let mut c = isolated_mcp(d.path());
    for t in c.tools() {
        let name = t["name"].as_str().expect("a name");
        let text = t["inputSchema"].to_string().to_lowercase();
        assert!(!text.contains("kf-"), "{name}");
        assert_eq!(
            t["inputSchema"]["properties"].get("kungfu").is_some(),
            name != "rdy_session",
            "{name}"
        );
        assert_eq!(
            t["inputSchema"]["additionalProperties"],
            json!(false),
            "{name}"
        );
    }
    drop(c);

    // the code row: the code name, the reference text, and nothing of the argument
    let rows = fixture["errors_warnings"]["error_rows"]
        .as_array()
        .expect("error rows");
    let row = rows
        .iter()
        .find(|r| r[0] == "W_KUNGFU")
        .expect("a W_KUNGFU row");
    assert_eq!(
        row,
        &json!([
            "W_KUNGFU",
            "A call or an instructions reply lacks the current value of a ruleset, or a ruleset that covers the call is not loaded. The call still runs. The warning names the ruleset to load again.",
            "Call rdy_instructions and load the ruleset named by the warning."
        ])
    );
    // the refusal when the private secret cannot be read names the secret's file, and the fix
    // of a reload's warning names the value the reply below it states (D-FPHWP); neither names a
    // parameter, a way to send a value or a value: their three texts are pinned here and left
    // out of the count
    let mut surface = fixture["errors_warnings"].clone();
    let templates = surface["templates"].as_object_mut().expect("the templates");
    for (name, text) in [
        ("SECRET_MESSAGE", "cannot read the private kungfu secret"),
        (
            "SECRET_FIX",
            "repair .rdy/run/kungfu-secret, then load the ruleset again",
        ),
        (
            "RELOAD_FIX",
            "Read the ruleset below and keep its kungfu value.",
        ),
    ] {
        assert_eq!(
            templates.remove(name),
            Some(json!(format!("\"{text}\""))),
            "{name} is a pinned text"
        );
    }
    let errors = surface.to_string();
    assert_eq!(
        errors.matches("W_KUNGFU").count(),
        errors.to_lowercase().matches("kungfu").count(),
        "the code name is the only mention of the word in the errors surface"
    );
    let all = fixture["errors_warnings"].to_string();
    assert!(!all.contains("kf-"), "no value in the errors surface");
    assert!(
        fixture["errors_warnings"]["codes"]["W_KUNGFU"].is_string(),
        "the code constant is listed"
    );
    let refusal_rows = fixture["mcp"]["refusal_error_rows"]
        .as_array()
        .expect("rows");
    assert_eq!(
        refusal_rows.iter().filter(|c| *c == "W_KUNGFU").count(),
        1,
        "listed once, before the plan rows"
    );
    let at = refusal_rows.iter().position(|c| c == "W_KUNGFU").unwrap();
    assert_eq!(refusal_rows[at + 1], "E_PLAN_ITEM");
}

/// kfu6 (D-Y18E1): the packaged binary delivers, through the CLI and both MCP servers (in the
/// process and through the daemon proxy), the checked source rows plus exact suffixes. The
/// expectation is computed here from the committed bundle and tool table, byte by byte: the source
/// stays an exact prefix of each final row, the suffix is the one generated line, and every other
/// row is the source unchanged.
#[test]
fn kfu6_packaged_delivery_matches_checked_source_plus_suffix() {
    let world = rdy_qa::instructions::World::new();
    let bundle: Value = serde_json::from_slice(
        &std::fs::read(workspace_root().join("release/agent-guide.json")).expect("the bundle"),
    )
    .expect("JSON");
    let table: Value = serde_json::from_slice(
        &std::fs::read(workspace_root().join("crates/rdy-engine/kungfu-tools.json"))
            .expect("the table"),
    )
    .expect("JSON");
    let (rows, menu) = bundle_reply(&bundle, &table);
    // the suffix rules, apart from the expectation: source prefix, one line, LF ending
    let mut sources = vec![];
    for set in bundle["rulesets"].as_array().expect("rulesets") {
        sources.extend(set["rows"].as_array().expect("rows").iter().cloned());
    }
    assert_eq!(sources.len(), rows.as_array().unwrap().len());
    let mut suffixed = 0;
    for (source, row) in sources.iter().zip(rows.as_array().unwrap()) {
        let (raw, text) = (
            source["text"].as_str().unwrap(),
            row["text"].as_str().unwrap(),
        );
        assert!(text.starts_with(raw) || text.starts_with(&format!("{raw}\n")));
        if text == raw {
            continue;
        }
        suffixed += 1;
        let tail = text.strip_prefix(raw).unwrap();
        let tail = if raw.ends_with('\n') {
            tail
        } else {
            tail.strip_prefix('\n').expect("one LF")
        };
        assert!(
            tail.starts_with("On every call to a tool in this ruleset, pass kungfu: \"kf-")
                && tail.ends_with(".\n")
                && tail.matches('\n').count() == 1
                && !tail.contains('`'),
            "{tail:?}"
        );
    }
    assert_eq!(suffixed, 9, "nine owning rulesets, no other row");

    // CLI
    let dir = world.project();
    let (ok, cli) = world.json(dir.path(), &["instructions", "--full"]);
    assert!(ok, "{cli}");
    assert_eq!(unvalued(&cli["instructions"]), unvalued(&rows));
    session_valued(&cli["instructions"], &rows);
    assert_eq!(cli["menu"], menu);
    // MCP in the process
    let mut c = world.mcp(dir.path());
    assert!(
        c.call(
            "rdy_session",
            json!({"actor": "agent:qa", "run": "kfu6", "role": "reader"})
        )
        .is_ok()
    );
    let direct = c.call("rdy_instructions", json!({"full": true})).ok();
    assert_eq!(unvalued(&direct["instructions"]), unvalued(&rows));
    session_valued(&direct["instructions"], &rows);
    assert_eq!(direct["menu"], menu);
    drop(c);
    // MCP through the daemon proxy
    let served = rdy_qa::daemon::Served::new();
    let mut p = rdy_qa::mcp::McpClient::start_proxy(&served);
    assert!(
        p.call(
            "rdy_session",
            json!({"actor": "agent:qa", "run": "kfu6p", "role": "reader"})
        )
        .is_ok()
    );
    let proxied = p.call("rdy_instructions", json!({"full": true})).ok();
    assert_eq!(unvalued(&proxied["instructions"]), unvalued(&rows));
    session_valued(&proxied["instructions"], &rows);
    assert_eq!(proxied["menu"], menu);
}

/// kfu6 (D-Y18E1): the contract holds a deterministic nonzero capture. Status carries the summary
/// and every field of every retained row, in order, with the days named from today; the overview
/// carries the same summary and no rows.
#[test]
fn kfu6_positive_count_rows_are_in_the_contract() {
    let fixture = read_fixture();
    let k = &fixture["mcp"]["kungfu_counts"];
    let line = "kungfu: 4 not loaded, 3 lost, 1 wrong, in 3 sessions.";
    assert_eq!(
        k["template"],
        "kungfu: <not_loaded> not loaded, <lost> lost, <wrong> wrong, in <sessions> sessions."
    );
    assert_eq!(k["zero_omits"], json!(["kungfu", "kungfu_counts"]));
    assert_eq!(k["status"]["kungfu"], line);
    assert_eq!(k["status"]["text_lines"], 1);
    assert_eq!(
        k["status"]["row_members"],
        json!([
            "actor",
            "day",
            "lost",
            "not_loaded",
            "ruleset",
            "run",
            "wrong"
        ])
    );
    assert_eq!(
        k["status"]["kungfu_counts"],
        json!([
            {"day": "today-5", "actor": "agent:a3", "run": "r9", "ruleset": "approvals",
             "not_loaded": 1, "lost": 0, "wrong": 0},
            {"day": "today", "actor": "agent:a1", "run": "r1", "ruleset": "read",
             "not_loaded": 1, "lost": 0, "wrong": 0},
            {"day": "today", "actor": "agent:a1", "run": "r1", "ruleset": "write",
             "not_loaded": 2, "lost": 1, "wrong": 0},
            {"day": "today", "actor": "agent:a2", "run": null, "ruleset": "bootstrap",
             "not_loaded": 0, "lost": 2, "wrong": 1},
        ])
    );
    assert_eq!(
        k["overview"],
        json!({"kungfu": line, "kungfu_counts": null})
    );
    // the capture is live: the generation made now equals it
    assert_eq!(rows()["mcp"]["kungfu_counts"], *k);
}

/// kfu6 (D-Y18E1): the combined diff of the contract is the explained sections alone. The code
/// row (`errors_warnings`: the code constant, its reference row, its schema shape, and `mcp`: its
/// place in the refusal rows) and the positive-count capture (`mcp.kungfu_counts`) are the only
/// movement. The store, dump, sync, signing and export sections keep their bytes: their digests
/// are pinned here from the baseline before this change.
#[test]
fn kfu6_release_contract_keeps_unrelated_bytes() {
    // the released sections' bytes: the frozen baseline, not the current fixture
    let fixture = read_released();
    let digest = |v: &Value| -> String {
        Sha256::digest(serde_json::to_vec(v).expect("encode"))
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    let pinned: [(&str, &str); 6] = PINNED_SECTIONS;
    for (name, want) in pinned {
        assert_eq!(digest(&fixture[name]), want, "section {name} moved");
    }
    // the explained members are there
    assert!(fixture["errors_warnings"]["codes"]["W_KUNGFU"].is_string());
    assert!(fixture["mcp"]["kungfu_counts"].is_object());
}

/// The digests of the sections that the kungfu change leaves alone.
/// Release 1 (TASK-1830) moves `store` once: `native_fixture` records the published, frozen
/// `feature-1/expect.json`; the rest of the section keeps its bytes.
const PINNED_SECTIONS: [(&str, &str); 6] = [
    (
        "store",
        "486b25913de3831beb7d8b30d3c738e5c70ff11b639d17fa2b361ecbd688f703",
    ),
    (
        "dump_load",
        "000ea7a593a8e2f4fb0df14e53c463bb9651cc4ceee54d4578c428a1117107e6",
    ),
    (
        "sync",
        "e48c8c397ebd123751f4fea45216dc5c16e1a501efc86b67492d3df3101ec480",
    ),
    (
        "signatures",
        "ae9a90f479e7d64e2eb2156c26d81df4de75524c731cfed245d8e1b82eb07509",
    ),
    (
        "markdown_exports",
        "218ea793688320c47ee1b3c7e032d9c4bbac52c6404926993148f82e11ce4644",
    ),
    (
        "site_urls",
        "2d4c1e7028375201fa9569f76ebeef713997a72dde29d93487b3cb203affd78f",
    ),
];

/// The SHA-256 of `v`'s compact encoding. Objects have sorted keys, so the bytes are the same on
/// every run.
fn digest_of(v: &Value) -> String {
    Sha256::digest(serde_json::to_vec(v).expect("encode"))
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// rtc7 (D-ZSRBN): the release contract holds every stop of `rdy_rule`. A guard: Tasks 1, 5 and 6
/// captured the rows, and this pins them together. The input has two closed forms and one tool
/// list; the policy field has two values; the command line has four commands with every flag;
/// and the success, the card, the not-ready stop and the refusals each hold a populated reply, so
/// no stop is pinned by an empty array alone.
#[test]
fn rtc7_release_contract_covers_every_rule_stop() {
    let fixture = read_released();
    let mcp = &fixture["mcp"];

    // the tool list and the input: eleven keys, one closed object, `scope` alone required
    let names = mcp["tool_names"].as_array().expect("names");
    assert_eq!(names.len(), 60);
    assert_eq!(names.iter().filter(|n| *n == "rdy_rule").count(), 1);
    let schema = &mcp["tools"]["rdy_rule"]["input_schema"];
    assert_eq!(schema["additionalProperties"], json!(false));
    assert_eq!(schema["required"], json!(["scope"]));
    assert_eq!(
        shape_keys(&schema["properties"]),
        [
            "answer",
            "applies_to",
            "evidence",
            "id",
            "op",
            "question",
            "ruleset",
            "scope",
            "session_ref",
            "text",
            "why"
        ]
    );
    let answer = &schema["$defs"]["RuleAnswerArgs"];
    assert_eq!(answer["additionalProperties"], json!(false));
    assert_eq!(
        answer["required"],
        json!(["card_hash", "evidence", "option", "ref"])
    );
    assert_eq!(
        shape_keys(&answer["properties"]),
        ["card_hash", "evidence", "option", "question", "ref"]
    );
    assert_eq!(answer["properties"]["card_hash"]["minLength"], json!(64));
    assert_eq!(answer["properties"]["card_hash"]["maxLength"], json!(64));

    // success: add, edit and remove carry the rule, the decision and a landing
    let results = &mcp["result_fields"];
    for label in [
        "rdy_rule add",
        "rdy_rule add person",
        "rdy_rule edit",
        "rdy_rule remove",
    ] {
        let ok = &results[label]["ok"];
        assert_eq!(
            shape_keys(&ok["rule"]),
            ["id", "retired", "ruleset", "text"],
            "{label}"
        );
        assert_eq!(shape_keys(&ok["project"]), ["name", "repo_id"], "{label}");
        for key in ["decision", "scope"] {
            assert!(ok[key].is_string(), "{label} lacks {key}");
        }
        let landing = if ok["landing"].is_object() {
            &ok["landing"]
        } else {
            &ok["landing?"]
        };
        assert!(landing["landing"].is_string(), "{label}: {ok}");
        assert_eq!(landing["relayed_by"]["actor"], "string", "{label}");
    }

    // the not-ready stop: a ref and issues that hold a row, with the fields of a row
    let stop = &results["rdy_rule add"]["ok"];
    assert!(stop["ref?"].is_string(), "{stop}");
    assert!(stop["view?"].is_string(), "{stop}");
    assert!(stop["state?"].is_string(), "{stop}");
    assert_eq!(
        shape_keys(&stop["issues?"][0]),
        ["block", "code", "fix", "message", "severity"],
        "a populated issue row"
    );

    // the card stop: the card, its hash, and the attached cards in a row of their own
    let card = &results["rdy_rule card"]["ok"];
    for key in ["card_hash", "proposal_ref", "ref", "state", "view"] {
        assert!(card[key].is_string(), "{key} in {card}");
    }
    assert!(card["card"]["card_hash"].is_string());
    assert!(
        card["card"]["options"][0]["id"].is_string(),
        "a card with options"
    );
    assert_eq!(
        shape_keys(&card["cards"][0]),
        ["card", "card_hash", "ref"],
        "an attached card"
    );
    assert!(card["cards"][0]["card"]["options"][0]["id"].is_string());
    // a rule card carries no card-words warning, so its reply has no warnings member
    assert!(card.get("warnings").is_none(), "{card}");

    // the answer: a landing or the remaining cards, and its answer record
    let answered = &results["rdy_rule answer"]["ok"];
    assert_eq!(
        shape_keys(&answered["answer?"]),
        [
            "act",
            "answer",
            "assurance",
            "label",
            "landing",
            "next",
            "option",
            "ref",
            "relayed_by"
        ]
    );
    assert_eq!(
        shape_keys(&answered["remaining_cards?"][0]),
        ["card", "card_hash", "ref"]
    );
    assert!(answered["landing?"]["landing"].is_string());

    // the refusals: each probed tool names its codes, and the envelope has its four members
    for (label, code) in [
        ("rdy_rule add", "E_BAD_INPUT"),
        ("rdy_rule add", "E_PERMISSION"),
        ("rdy_rule answer", "E_BAD_INPUT"),
        ("rdy_rule remove", "E_NOT_FOUND"),
    ] {
        let codes = results[label]["refusal_codes"].as_array().expect("codes");
        assert!(codes.iter().any(|c| c == code), "{label}: {code}");
        assert_eq!(
            shape_keys(&results[label]["refused"]),
            ["code", "fix", "issues", "message"],
            "{label}"
        );
    }

    // the policy: an optional enum field with the two values, and a probe for each reading
    let policy = &fixture["schema_packs"]["rdy_standard"]["block_types"]["authority_policy"]["fields"]
        ["rules_from_chat"];
    assert_eq!(
        policy,
        &json!({"kind": "enum", "required": false, "values": ["land", "card"]})
    );
    let validation = &fixture["schema_packs"]["validation"];
    for probe in [
        "policy_rules_from_chat_default",
        "policy_rules_from_chat_land",
        "policy_rules_from_chat_card",
        "policy_rules_from_chat_bad_kind",
        "policy_rules_from_chat_bad_value",
    ] {
        assert!(!validation[probe].is_null(), "{probe}");
    }

    // the command line: four commands, in this order, with every flag and positional
    let tree = &fixture["cli"]["tree"]["subcommands"];
    let rule = tree
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "rule")
        .expect("the rule command");
    assert_eq!(rule["subcommand_required"], json!(true));
    let commands: Vec<&str> = rule["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(commands, ["add", "edit", "remove", "answer"]);
    let words = ["why", "evidence", "relayed_by", "question", "session_ref"];
    let content = ["scope", "text", "ruleset", "applies_to"];
    let flags = |name: &str| -> Vec<String> {
        let c = rule["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap();
        let mut got = own_args(c);
        got.sort();
        got
    };
    let sorted = |mut v: Vec<&str>| -> Vec<String> {
        v.sort();
        v.into_iter().map(String::from).collect()
    };
    assert_eq!(flags("add"), sorted([&content[..], &words[..]].concat()));
    assert_eq!(
        flags("edit"),
        sorted([&["id"][..], &content[..], &words[..]].concat())
    );
    assert_eq!(
        flags("remove"),
        sorted(vec![
            "id",
            "scope",
            "why",
            "evidence",
            "relayed_by",
            "question",
            "session_ref"
        ])
    );
    assert_eq!(
        flags("answer"),
        sorted(vec![
            "ref",
            "option",
            "scope",
            "card",
            "evidence",
            "relayed_by",
            "question"
        ])
    );
    // the commands that need an agent's words require them, and the rest are optional
    for command in rule["subcommands"].as_array().unwrap() {
        for arg in command["args"].as_array().unwrap() {
            let id = arg["id"].as_str().unwrap();
            if matches!(id, "evidence" | "relayed_by" | "scope") {
                assert_eq!(arg["required"], json!(true), "{} {id}", command["name"]);
            }
            if matches!(id, "question" | "session_ref" | "ruleset" | "applies_to") {
                assert_ne!(arg["required"], json!(true), "{} {id}", command["name"]);
            }
        }
    }

    // the command line's replies, run by the release binary: each stop has a populated probe
    let probes = &fixture["cli"]["runtime"]["probes"];
    for label in [
        "rule add",
        "rule add card",
        "rule add person",
        "rule edit",
        "rule edit card",
        "rule remove",
        "rule answer",
    ] {
        assert!(probes[label]["stdout"].is_object(), "{label}");
    }
    assert_eq!(probes["rule answer"]["exits"], json!([0, 1]));
    assert_eq!(probes["rule remove"]["exits"], json!([0, 1]));
    assert!(
        probes["rule answer"]["stderr"]["code"].is_string(),
        "an answer that refuses names its code"
    );
    assert_eq!(
        shape_keys(&probes["rule add"]["stdout"]["issues?"][0]),
        ["block", "code", "fix", "message", "severity"]
    );
    assert!(probes["rule add card"]["stdout"]["card"]["options"][0]["id"].is_string());
    assert!(
        probes["rule edit card"]["stdout"]["cards"][0]["card"]["options"][0]["id"].is_string(),
        "the edit's confirm card"
    );
    assert!(probes["rule answer"]["stdout"]["remaining_cards?"][0]["ref"].is_string());

    // the probes run again give the same shapes: the live generation against the current
    // fixture (the stops above are read from the released baseline)
    let live = rows();
    let current = read_fixture();
    assert_eq!(
        live["mcp"]["result_fields"],
        current["mcp"]["result_fields"]
    );
    assert_eq!(
        live["cli"]["runtime"]["probes"],
        current["cli"]["runtime"]["probes"]
    );
}

/// rtc7 (D-ZSRBN): a guard. The packaged tools keep the card hash for every ordinary text answer.
/// `rdy_answer` refuses a relayed answer that names no card, with the same words in text and card
/// kinds, and lands nothing; the card's own hash answers it. Only `rdy_rule`'s own cards take a
/// text relay.
#[test]
fn rtc7_release_surface_keeps_other_answer_hashes() {
    use rdy_qa::fixtures::write;
    let (dir, mut r) = project();
    write(
        &mut r,
        "work",
        json!([{"op": "create", "type": "doc", "id": "$d",
                "fields": {"name": "plain", "title": "Plain", "doc_type": "page"}}]),
    )
    .expect("write the doc");
    let p = r
        .propose(
            &rdy_qa::fixtures::writer(),
            "work",
            "Add a doc",
            Some(rdy_qa::intake::TEST_SUMMARY),
        )
        .expect("propose it");
    drop(r);
    let mut c = isolated_mcp(dir.path());
    assert!(
        c.call(
            "rdy_session",
            json!({"actor": "agent:rtc7", "run": "rtc7", "role": "writer"})
        )
        .is_ok()
    );
    let queue = c.call("rdy_pending", json!({})).ok();
    let item = queue["items"]
        .as_array()
        .and_then(|items| items.iter().find(|i| i["ref"] == p.r#ref.as_str()))
        .cloned()
        .unwrap_or_else(|| panic!("the proposal is pending: {queue}"));
    let landings_before = c.call("rdy_log", json!({})).ok();
    for kind in [json!(null), json!("card"), json!("text")] {
        let mut args = json!({"ref": item["ref"], "option": item["options"][0]["id"],
            "evidence": "Yes, that is fine.", "question": "Shall I approve it?"});
        if !kind.is_null() {
            args["kind"] = kind.clone();
        }
        match c.call("rdy_answer", args) {
            rdy_qa::mcp::Reply::ToolError(e) => {
                assert_eq!(e["code"], "E_BAD_INPUT", "{kind}: {e}");
                assert_eq!(
                    e["message"], "a relayed answer names the card the person was shown",
                    "{kind}"
                );
            }
            other => panic!("{kind}: a text answer with no card hash was not refused: {other:?}"),
        }
    }
    // the rule tool's answer form needs the hash by its schema, before any call reaches a store
    match c.call(
        "rdy_rule",
        json!({"scope": "project", "answer": {"ref": item["ref"], "option": "approve",
            "evidence": "Yes."}}),
    ) {
        rdy_qa::mcp::Reply::ToolError(e) => assert_eq!(e["code"], "E_BAD_INPUT", "{e}"),
        rdy_qa::mcp::Reply::RpcError(_) => {}
        other => panic!("an answer with no card hash was not refused: {other:?}"),
    }
    assert_eq!(
        c.call("rdy_log", json!({})).ok(),
        landings_before,
        "nothing landed"
    );
    // an ordinary proposal is no rule proposal: the rule tool will not answer it
    match c.call(
        "rdy_rule",
        json!({"scope": "project", "answer": {"ref": item["ref"], "option": "approve",
            "card_hash": item["card_hash"], "evidence": "Yes."}}),
    ) {
        rdy_qa::mcp::Reply::ToolError(e) => assert_eq!(e["code"], "E_BAD_INPUT", "{e}"),
        other => panic!("another flow's proposal was routed: {other:?}"),
    }
    // the card's own hash answers it
    let done = c.call(
        "rdy_answer",
        json!({"ref": item["ref"], "option": item["options"][0]["id"],
            "card_hash": item["card_hash"], "evidence": "Yes, that is fine.",
            "question": "Shall I approve it?"}),
    );
    assert!(done.is_ok(), "{done:?}");
}

/// rtc7 (D-GEKKY, D-Y18E1): the guide keeps its source apart from the lines that the build
/// generates. The committed bundle is a development source: its edition ends in `-dev`, so no
/// release of this version can name it, and no source row holds a generated line. The delivered
/// write ruleset ends with the source plus one exact suffix, whose tool list holds `rdy_rule`
/// beside the other write tools and no other ruleset's tool.
#[test]
fn rtc7_release_guide_keeps_source_and_generated_suffix_separate() {
    let bundle: Value = serde_json::from_slice(
        &std::fs::read(workspace_root().join("release/agent-guide.json")).expect("the bundle"),
    )
    .expect("JSON");
    let table: Value = serde_json::from_slice(
        &std::fs::read(workspace_root().join("crates/rdy-engine/kungfu-tools.json"))
            .expect("the table"),
    )
    .expect("JSON");
    let sidecar = std::fs::read_to_string(workspace_root().join("release/agent-guide.sha256"))
        .expect("the sidecar");

    // development source: the edition says so and cannot equal the package version, which is
    // the check that production eligibility makes against the release it ships
    // A release commit S holds the public bundle from the frozen landing L instead: its edition
    // is the package version and it names L (checklist step 3).
    let edition = bundle["edition"].as_str().expect("an edition");
    if edition.ends_with("-dev") {
        assert_ne!(edition, env!("CARGO_PKG_VERSION"));
        assert!(
            edition
                .trim_end_matches("-dev")
                .split('.')
                .all(|n| n.parse::<u64>().is_ok()),
            "{edition}"
        );
    } else {
        assert_eq!(edition, env!("CARGO_PKG_VERSION"), "a release bundle");
        let landing = bundle["design_landing"].as_str().expect("a landing");
        assert!(
            landing.len() == 64
                && landing
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "{landing}"
        );
    }
    // the source holds no generated line and no digest of its own
    let mut sources = vec![];
    for set in bundle["rulesets"].as_array().expect("rulesets") {
        sources.extend(set["rows"].as_array().expect("rows").iter().cloned());
    }
    for row in &sources {
        let text = row["text"].as_str().expect("a text");
        assert!(
            !text.contains("pass kungfu:") && !text.contains("kf-") && !text.contains("Tools: "),
            "{}",
            row["id"]
        );
    }
    let digest: String =
        Sha256::digest(std::fs::read(workspace_root().join("release/agent-guide.json")).unwrap())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
    assert_eq!(
        sidecar,
        format!("{digest}\n"),
        "the sidecar names these bytes"
    );

    // the write ruleset's tools, from the table, in order
    let write_tools: Vec<&str> = table
        .as_array()
        .expect("rows")
        .iter()
        .filter(|row| row["ruleset"] == "rdy:write")
        .map(|row| row["tool"].as_str().unwrap())
        .collect();
    assert_eq!(
        write_tools,
        [
            "rdy_accept",
            "rdy_asset",
            "rdy_decide",
            "rdy_intent",
            "rdy_revoke",
            "rdy_rule",
            "rdy_supersede",
            "rdy_write"
        ]
    );
    // no other ruleset lists the rule tool
    assert_eq!(
        table
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["tool"] == "rdy_rule")
            .count(),
        1
    );

    // delivered: the packaged binary's write row is the source and the exact suffix
    let world = rdy_qa::instructions::World::new();
    let dir = world.project();
    let (ok, full) = world.json(dir.path(), &["instructions", "--full"]);
    assert!(ok, "{full}");
    let rows = full["instructions"].as_array().expect("rows");
    let delivered = rows
        .iter()
        .find(|r| r["id"] == "rdy:write:body")
        .expect("the write row");
    let source = sources
        .iter()
        .find(|r| r["id"] == "rdy:write:body")
        .expect("the write source");
    let raw = source["text"].as_str().unwrap();
    let text = delivered["text"].as_str().unwrap();
    let kf: String = Sha256::digest(
        bundle["rulesets"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "write")
            .unwrap()["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["text"].as_str().unwrap())
            .collect::<String>()
            .as_bytes(),
    )
    .iter()
    .take(4)
    .map(|b| format!("{b:02x}"))
    .collect();
    // the value is the caller's session value (D-FPHWP), never the one the source rows hash to
    let value = Regex::new(r#"pass kungfu: "(kf-[0-9a-f]{8})""#)
        .expect("the value pattern")
        .captures(text)
        .unwrap_or_else(|| panic!("a value line in {text}"))[1]
        .to_string();
    assert_ne!(value, format!("kf-{kf}"), "a static value");
    let suffix = format!(
        "On every call to a tool in this ruleset, pass kungfu: \"{value}\". Tools: rdy_accept, rdy_asset, rdy_decide, rdy_intent, rdy_revoke, rdy_rule, rdy_supersede, rdy_write.\n"
    );
    let joiner = if raw.ends_with('\n') { "" } else { "\n" };
    assert_eq!(text, format!("{raw}{joiner}{suffix}"));
    // the generated line is in no other row, and the rule tool is named in one suffix alone
    let named = rows
        .iter()
        .filter(|r| r["text"].as_str().unwrap().contains("rdy_rule, "))
        .count();
    assert_eq!(named, 1, "one generated list names rdy_rule");

    // the checker accepts the committed bundle and its sidecar
    let python = std::process::Command::new("python3")
        .arg("--version")
        .output();
    if !python.is_ok_and(|o| o.status.success()) {
        skip::skip(
            &rdy_qa::test_name!("rtc7_release_guide_keeps_source_and_generated_suffix_separate"),
            Why::Prerequisite,
            "python3 is not on PATH",
        );
        return;
    }
    let checked = std::process::Command::new("python3")
        .args(["-I", "-B"])
        .arg(workspace_root().join("scripts/release/guide.py"))
        .arg("check")
        .arg("--bundle")
        .arg(workspace_root().join("release/agent-guide.json"))
        .arg("--sidecar")
        .arg(workspace_root().join("release/agent-guide.sha256"))
        .output()
        .expect("run the checker");
    assert!(
        checked.status.success(),
        "{}",
        String::from_utf8_lossy(&checked.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&checked.stdout).trim(), digest);
}

/// rtc7 (D-ZSRBN): the contract moves for the rules and for nothing else of this plan. A guard:
/// the sections that hold the store's encodings, the dump promise, the stream and the signing
/// contracts keep their bytes, and so does every tool, command and probe except the rule's own.
/// The digests are of the baseline before the rules, taken from the contract at the plan's base
/// (the kungfu change moved only `W_KUNGFU` and `mcp.kungfu_counts`, and those are left out of the
/// error rows and the schema reply).
#[test]
fn rtc7_contract_diff_is_limited_to_rules() {
    // the released sections' bytes: the frozen baseline, not the current fixture
    let fixture = read_released();
    // the frozen sections
    for (name, want) in PINNED_SECTIONS {
        assert_eq!(digest_of(&fixture[name]), want, "section {name} moved");
    }
    assert_eq!(
        digest_of(&fixture["working_copy"]),
        "d9d194b59f3670ba311f7b60e9a28550add6f14b8095e948158d17bea3f09a6a",
        "section working_copy moved"
    );
    // relc5 added `config.listing`; the section's earlier digest is of the rest
    let mut config = fixture["config"].clone();
    config
        .as_object_mut()
        .expect("config")
        .remove("listing")
        .expect("relc5 added the listing");
    assert_eq!(
        digest_of(&config),
        "783d69c310443d48ebc9c8a943f04fabac67166adf18f5e5f7caa36e5f2f0d9d",
        "section config moved"
    );
    // the tools: every tool but the rule's, the names but its own, the results but its own
    // (and `rdy_schema`, which only the kungfu change moved)
    let mcp = fixture["mcp"].as_object().expect("mcp");
    let without = |v: &Value, keep: &dyn Fn(&str) -> bool| -> Value {
        Value::Object(
            v.as_object()
                .expect("an object")
                .iter()
                .filter(|(k, _)| keep(k))
                .map(|(k, x)| (k.clone(), x.clone()))
                .collect::<Map<String, Value>>(),
        )
    };
    assert_eq!(
        digest_of(&without(&mcp["tools"], &|k| k != "rdy_rule")),
        "63407687adbe2695ceeaef2447414197f3a1a5ff1a170dc8c6cb9e2a1c4d5fa9"
    );
    let names: Vec<&Value> = mcp["tool_names"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| *n != "rdy_rule")
        .collect();
    assert_eq!(
        digest_of(&json!(names)),
        "4d8cdbccd36dafb6e37c9bb020e103aa7c3d288d183ae0bcd53afccb59ffdf46"
    );
    assert_eq!(
        digest_of(&without(&mcp["result_fields"], &|k| {
            !k.starts_with("rdy_rule")
                && k != "rdy_schema"
                && !k.starts_with("rdy_publication_check")
        })),
        "854e7292a55cd4ab9ed0bda185267e218ce9aecb77e2c27223592cd974a2b565"
    );
    for key in [
        "carried_value_refusals",
        "ops_not_probed",
        "refusal_envelope",
        "result_fields_not_captured",
    ] {
        assert!(mcp.contains_key(key), "{key}");
    }
    // the error codes: no code but the kungfu one is new, and no row is
    let errors = &fixture["errors_warnings"];
    let codes: Map<String, Value> = errors["codes"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(k, _)| *k != "W_KUNGFU")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(
        digest_of(&Value::Object(codes)),
        "f614f31ede7a20703bfe3acf7a2e2605f4713a94a2c2f98e50a5d82a355b716e"
    );
    let rows: Vec<&Value> = errors["error_rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r[0] != "W_KUNGFU")
        .collect();
    assert_eq!(
        digest_of(&json!(rows)),
        "2a6eb32dd02c3ff7bbad7fd1832939658b99c819b18a0018ef1022ccacf12ff4"
    );
    // the command line: every command but `rule`, every probe but the rule's, and the rest
    let cli = &fixture["cli"];
    let others: Vec<&Value> = cli["tree"]["subcommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["name"] != "rule")
        .collect();
    assert_eq!(
        digest_of(&json!(others)),
        "91020aeffb2e3b0d48b86c76abba05c5348f95be31f69f3ce699abee373668e6"
    );
    // relc5 gave the config probe its `levels` and unset rows; the historical digest is of the
    // probe before them
    let mut probes = without(&cli["runtime"]["probes"], &|k| {
        !k.starts_with("rule ") && !k.starts_with("publication check")
    });
    probes["config"] = json!({
        "exits": [0],
        "stdout": [{
            "file": "null|string",
            "key": "string",
            "level": "string",
            "value": "bool|number|string"
        }]
    });
    assert_eq!(
        digest_of(&probes),
        "31041518cd31060f84815d85a99fa6193f25b0d807d8d53fd0a1651c842a9c85"
    );
    // relc4 probes `publication check`, so its exclusion row left `not_probed_commands`; the
    // historical digest is of the runtime with that one row back
    let mut runtime = without(&cli["runtime"], &|k| k != "probes");
    runtime["not_probed_commands"]["publication"] = json!("needs a publication profile");
    // relc1 (Release 1) made the human version text plain, `$.cli.runtime.version_text.text`; the
    // historical digest is of the runtime with that one value in its preview form
    assert_eq!(
        runtime["version_text"]["text"],
        json!("rdy <version>"),
        "the one changed value"
    );
    runtime["version_text"]["text"] = json!("rdy <version> (preview)");
    assert_eq!(
        digest_of(&runtime),
        "8d518aab09e1206edfb24fd47a7dca339e54af78df76cf6d029e5626435f59be"
    );
}

/// relc4 (D-B2AC3): the contract probes the publication check, once as a first publication and
/// once against a baseline, for a profile that hides planned blocks and one that hides none. The
/// shapes hold the hidden lists with their row members, on both surfaces, and the exclusions
/// that said the check could not be probed are gone.
#[test]
fn relc4_contract_probes_populate_hidden_reports() {
    let fixture = read_fixture();
    let row = ["doc", "doc_hidden", "hidden_blocks", "redacted", "title"];
    let list = ["blocks", "docs", "omitted_rows", "rows"];
    let cli = &fixture["cli"]["runtime"]["probes"];
    let mcp = &fixture["mcp"]["result_fields"];
    for (reply, newly) in [
        (&cli["publication check first"]["stdout"], None),
        (
            &cli["publication check against"]["stdout"],
            Some(&cli["publication check against"]["stdout"]["disclosure"]),
        ),
        (&mcp["rdy_publication_check first"]["ok"], None),
        (
            &mcp["rdy_publication_check against"]["ok"],
            Some(&mcp["rdy_publication_check against"]["ok"]["disclosure"]),
        ),
    ] {
        assert_eq!(shape_keys(&reply["hidden_planned"]), list, "{reply}");
        assert_eq!(
            shape_keys(&reply["hidden_planned"]["rows"][0]),
            row,
            "a populated row"
        );
        if let Some(d) = newly {
            let n = &d["newly_hidden_planned"];
            assert_eq!(shape_keys(n), list, "{d}");
            assert_eq!(shape_keys(&n["rows"][0]), row, "a populated row");
        }
    }
    // the first publication has no comparison, and the comparison is an object
    assert_eq!(
        cli["publication check first"]["stdout"]["disclosure"],
        json!("null")
    );
    assert!(cli["publication check against"]["stdout"]["disclosure"].is_object());
    // both surfaces answer with one shape
    assert_eq!(
        cli["publication check first"]["stdout"],
        mcp["rdy_publication_check first"]["ok"]
    );
    assert_eq!(
        cli["publication check against"]["stdout"],
        mcp["rdy_publication_check against"]["ok"]
    );
    // the check is probed, so neither exclusion list holds it
    assert!(
        fixture["cli"]["runtime"]["not_probed_commands"]
            .get("publication")
            .is_none()
    );
    assert!(
        fixture["mcp"]["result_fields_not_captured"]
            .get("rdy_publication_check")
            .is_none()
    );
    // the tools, the tool names and the unprobed operations did not move
    assert!(
        fixture["mcp"]["tool_names"]
            .as_array()
            .unwrap()
            .contains(&json!("rdy_publication_check"))
    );
}

/// relc5 (D-C5955): the contract captures the complete config listing. The config probe holds
/// the allowed levels, and nullable `level`, `file` and `value` from populated and unset rows.
/// The listing holds the defaults and a configured project as text and JSON, with and without
/// origins, with an empty and a populated per-entry group.
#[test]
fn relc5_contract_captures_complete_config_listing() {
    let fixture = read_fixture();
    // $.cli.runtime.probes.config.stdout
    let probe = &fixture["cli"]["runtime"]["probes"]["config"]["stdout"];
    let row = &probe[0];
    assert_eq!(
        shape_keys(row),
        ["file", "key", "level", "levels", "value"],
        "{row}"
    );
    for member in ["file", "level", "value"] {
        let shape = row[member].as_str().unwrap();
        assert!(shape.split('|').any(|s| s == "null"), "{member}: {shape}");
        assert!(shape.split('|').any(|s| s != "null"), "{member}: {shape}");
    }
    assert_eq!(row["levels"], json!(["string"]));
    // $.config.listing
    let listing = &fixture["config"]["listing"];
    let table: Vec<&str> = fixture["config"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| k["key"].as_str().unwrap())
        .collect();
    for (scenario, entries) in [("defaults", false), ("configured", true)] {
        let cap = &listing[scenario];
        for member in ["text", "text_show_origin", "json", "json_show_origin"] {
            assert!(!cap[member].is_null(), "{scenario}.{member}");
        }
        // the origin flag changes the text and not the rows
        assert_eq!(cap["json"], cap["json_show_origin"], "{scenario}");
        let rows = cap["json"].as_array().unwrap();
        // every table key has a row, in table order; an entry row sits in its group's slot
        let slot = |key: &str| {
            table
                .iter()
                .position(|t| {
                    key == *t
                        || (["code_paths", "remotes", "hub.installs"].contains(t)
                            && key.starts_with(&format!("{t}.")))
                })
                .unwrap_or_else(|| panic!("{key}"))
        };
        let slots: Vec<usize> = rows
            .iter()
            .map(|r| slot(r["key"].as_str().unwrap()))
            .collect();
        assert!(
            slots.windows(2).all(|w| w[0] <= w[1]),
            "{scenario}: {slots:?}"
        );
        assert!((0..table.len()).all(|i| slots.contains(&i)), "{scenario}");
        for r in rows {
            let want =
                fixture["config"]["keys"][slot(r["key"].as_str().unwrap())]["levels"].clone();
            assert_eq!(r["levels"], want, "{r}");
        }
        // an unset row has null value, level and file; a populated one has a level
        let unset = rows.iter().filter(|r| r["level"].is_null()).count();
        assert!(unset > 0, "{scenario} has unset rows");
        assert!(
            rows.iter()
                .any(|r| r["level"] == "default" && r["file"].is_null()),
            "{scenario} has default rows"
        );
        assert!(
            rows.iter()
                .any(|r| r["level"] == "project" && r["file"].is_string()),
            "{scenario} has configured rows"
        );
        for r in rows.iter().filter(|r| r["level"].is_null()) {
            assert!(r["value"].is_null() && r["file"].is_null(), "{r}");
        }
        let group = |k: &str| {
            rows.iter()
                .filter(|r| r["key"].as_str().unwrap().starts_with(k))
                .count()
        };
        assert_eq!(group("hub.installs"), 1, "an empty group is one unset row");
        assert_eq!(group("code_paths"), 1, "an empty group is one unset row");
        let origin_text = cap["text_show_origin"].as_str().unwrap();
        let text = cap["text"].as_str().unwrap();
        assert!(
            text.contains("hub.installs = unset  # set at: local, user"),
            "{text}"
        );
        assert!(
            origin_text.contains("hub.installs = unset  # unset  # set at: local, user"),
            "{origin_text}"
        );
        assert_eq!(text.lines().count(), rows.len(), "{scenario}");
        // a populated group lists its entry beside no aggregate row
        let remotes = group("remotes");
        if entries {
            assert_eq!(remotes, 1, "one remote");
            assert!(
                rows.iter().any(|r| r["key"] == "remotes.origin"),
                "{rows:?}"
            );
            assert!(
                !rows.iter().any(|r| r["key"] == "remotes"),
                "no aggregate row"
            );
        } else {
            assert!(
                rows.iter()
                    .any(|r| r["key"] == "remotes" && r["level"].is_null())
            );
        }
    }
}

/// m4a5: the members of `m4a-v1.json` that differ from its predecessor `mcp-http-v1.json`, as
/// `added|removed|changed <path>`, each with the task that owns it. Closed: a member that is not
/// here is byte-identical. The fixtures' lists of identified entries are compared by identity.
const M4A_CHANGES: &[(&str, &str)] = &[
    // m4a3: the `rdy hook` command family and the two setup options
    ("added /cli/runtime/probes/hook check", "m4a3"),
    ("added /cli/runtime/probes/hook install", "m4a3"),
    ("added /cli/runtime/probes/hook remove", "m4a3"),
    ("added /cli/runtime/probes/hook run-code", "m4a3"),
    ("added /cli/runtime/probes/hook run-edit", "m4a3"),
    ("added /cli/runtime/probes/setup hooks", "m4a3"),
    ("added /cli/tree/subcommands/name=hook", "m4a3"),
    (
        "added /cli/tree/subcommands/name=setup/args/id=code_hook",
        "m4a3",
    ),
    (
        "added /cli/tree/subcommands/name=setup/args/id=edit_hook",
        "m4a3",
    ),
    ("added /cli/tree/subcommands/name=setup/groups", "m4a3"),
    // m4a1: the four warnings and the texts of the hook forms
    ("added /errors_warnings/codes/W_HOOK_CONFLICT", "m4a1"),
    ("added /errors_warnings/codes/W_HOOK_DIRECT_EDIT", "m4a1"),
    ("added /errors_warnings/codes/W_HOOK_NO_CITATION", "m4a1"),
    ("added /errors_warnings/codes/W_HOOK_UNAVAILABLE", "m4a1"),
    ("added /errors_warnings/templates/HOOK_CONFLICT_FIX", "m4a1"),
    (
        "added /errors_warnings/templates/HOOK_CONFLICT_MESSAGE",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_DIRECT_EDIT_FIX",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_DIRECT_EDIT_MESSAGE",
        "m4a1",
    ),
    ("added /errors_warnings/templates/HOOK_FORM_FIX", "m4a1"),
    ("added /errors_warnings/templates/HOOK_FORM_MESSAGE", "m4a1"),
    (
        "added /errors_warnings/templates/HOOK_HOST_ABSENT_FIX",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_HOST_ABSENT_MESSAGE",
        "m4a1",
    ),
    ("added /errors_warnings/templates/HOOK_LIMIT_FIX", "m4a1"),
    (
        "added /errors_warnings/templates/HOOK_LIMIT_MESSAGE",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_NO_CITATION_FIX",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_NO_CITATION_MESSAGE",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_UNAVAILABLE_FIX",
        "m4a1",
    ),
    (
        "added /errors_warnings/templates/HOOK_UNAVAILABLE_MESSAGE",
        "m4a1",
    ),
    // m4a4: the tool, its results, and the rows that say which tool refuses with which code
    (
        "added /errors_warnings/error_rows/row=W_HOOK_CONFLICT",
        "m4a4",
    ),
    (
        "added /errors_warnings/error_rows/row=W_HOOK_DIRECT_EDIT",
        "m4a4",
    ),
    (
        "added /errors_warnings/error_rows/row=W_HOOK_NO_CITATION",
        "m4a4",
    ),
    (
        "added /errors_warnings/error_rows/row=W_HOOK_UNAVAILABLE",
        "m4a4",
    ),
    ("changed /mcp/refusal_error_rows", "m4a4"),
    ("added /mcp/result_fields/rdy_hook check", "m4a4"),
    ("added /mcp/result_fields/rdy_hook install", "m4a4"),
    ("added /mcp/result_fields/rdy_hook remove", "m4a4"),
    (
        "added /mcp/result_fields/rdy_schema/ok/errors?/W_HOOK_CONFLICT",
        "m4a4",
    ),
    (
        "added /mcp/result_fields/rdy_schema/ok/errors?/W_HOOK_DIRECT_EDIT",
        "m4a4",
    ),
    (
        "added /mcp/result_fields/rdy_schema/ok/errors?/W_HOOK_NO_CITATION",
        "m4a4",
    ),
    (
        "added /mcp/result_fields/rdy_schema/ok/errors?/W_HOOK_UNAVAILABLE",
        "m4a4",
    ),
    ("changed /mcp/tool_names", "m4a4"),
    ("added /mcp/tools/rdy_hook", "m4a4"),
];

/// The sha256 of `m4a-v1.json`, frozen when M4a's last task closed its diff, and taken again at
/// the M4a end-gate fix (the four hook rows moved before `E_DUMP_CHAIN`). A later contract
/// change is a successor fixture (`m4bc-v1.json`), never an edit of this file.
const M4A_V1_SHA: &str = "49ca6b3f9cab4e97445c1de5df5a513fe97ceee3971d9ae17853307bc9922a71";

fn m4a5_fixture(name: &str) -> (Vec<u8>, Value) {
    let path = qa_root().join("fixtures/contracts").join(name);
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let value = serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
    (bytes, value)
}

/// A list of identified entries as an object keyed by identity (`key=`, `name=`, `id=` or the
/// first string of a row), so a change reads as the entry's own path. Other lists stay lists.
fn m4a5_keyed(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            Value::Object(m.iter().map(|(k, x)| (k.clone(), m4a5_keyed(x))).collect())
        }
        Value::Array(a) => {
            let identity = |e: &Value| -> Option<String> {
                for k in ["key", "name", "id"] {
                    if let Some(s) = e.get(k).and_then(Value::as_str) {
                        return Some(format!("{k}={s}"));
                    }
                }
                e.as_array()?.first()?.as_str().map(|s| format!("row={s}"))
            };
            let ids: Option<Vec<String>> = a.iter().map(identity).collect();
            match ids {
                Some(ids)
                    if !a.is_empty()
                        && ids.iter().collect::<std::collections::BTreeSet<_>>().len()
                            == ids.len() =>
                {
                    let mut m = Map::new();
                    for (id, e) in ids.into_iter().zip(a) {
                        m.insert(id, m4a5_keyed(e));
                    }
                    Value::Object(m)
                }
                _ => Value::Array(a.iter().map(m4a5_keyed).collect()),
            }
        }
        other => other.clone(),
    }
}

/// Every member where `now` differs from `was`, as `added|removed|changed <path>`.
fn m4a5_leaves(was: &Value, now: &Value, path: &str, out: &mut Vec<String>) {
    match (was, now) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            for k in keys {
                let at = format!("{path}/{k}");
                match (a.get(k), b.get(k)) {
                    (None, Some(_)) => out.push(format!("added {at}")),
                    (Some(_), None) => out.push(format!("removed {at}")),
                    (Some(x), Some(y)) => m4a5_leaves(x, y, &at, out),
                    (None, None) => unreachable!("the key is in one of the objects"),
                }
            }
        }
        _ if was != now => out.push(format!("changed {path}")),
        _ => {}
    }
}

#[test]
fn m4a5_contract_changes_only_hook_surfaces() {
    let (_, old) = m4a5_fixture("mcp-http-v1.json");
    let (new_bytes, new) = m4a5_fixture("m4a-v1.json");

    // every changed member is listed with its owner, and none else moved
    let mut found = vec![];
    m4a5_leaves(&m4a5_keyed(&old), &m4a5_keyed(&new), "", &mut found);
    let mut want: Vec<String> = M4A_CHANGES.iter().map(|(p, _)| (*p).to_string()).collect();
    found.sort();
    want.sort();
    assert_eq!(
        found, want,
        "every changed path of m4a-v1.json is listed with its task, and none else"
    );
    for (path, owner) in M4A_CHANGES {
        assert!(
            ["m4a1", "m4a3", "m4a4"].contains(owner),
            "{path}: owner {owner}"
        );
        // each owner's surface: m4a3 the CLI, m4a1 the warning codes and texts, m4a4 the tool
        let at = path.split_once(' ').map_or(*path, |(_, p)| p);
        let surface = match *owner {
            "m4a3" => at.starts_with("/cli/"),
            "m4a1" => {
                at.starts_with("/errors_warnings/codes/")
                    || at.starts_with("/errors_warnings/templates/HOOK_")
            }
            _ => {
                at.starts_with("/mcp/") || at.starts_with("/errors_warnings/error_rows/row=W_HOOK_")
            }
        };
        assert!(surface, "{path} is not a surface of {owner}");
    }
    // an addition is never a removal: nothing the predecessor records is gone
    assert!(
        found.iter().all(|f| !f.starts_with("removed ")),
        "{found:#?}"
    );

    // the storage and format vectors of the predecessor are untouched
    for member in [
        "/config",
        "/derived_identities",
        "/dump_load",
        "/inventory_version",
        "/markdown_exports",
        "/schema_packs",
        "/signatures",
        "/site_urls",
        "/store",
        "/sync",
        "/working_copy",
    ] {
        assert_eq!(new.pointer(member), old.pointer(member), "{member} moved");
    }
    assert_eq!(
        new.pointer("/errors_warnings/envelope"),
        old.pointer("/errors_warnings/envelope")
    );
    assert_eq!(
        new["cli"]["runtime"]["probes"].as_object().unwrap().len(),
        { old["cli"]["runtime"]["probes"].as_object().unwrap().len() + 6 }
    );

    // the warning inventory: four warnings, exactly
    let codes = |v: &Value| -> std::collections::BTreeSet<String> {
        v.pointer("/errors_warnings/codes")
            .and_then(Value::as_object)
            .expect("codes")
            .keys()
            .cloned()
            .collect()
    };
    let added: Vec<String> = codes(&new).difference(&codes(&old)).cloned().collect();
    assert_eq!(
        added,
        [
            "W_HOOK_CONFLICT",
            "W_HOOK_DIRECT_EDIT",
            "W_HOOK_NO_CITATION",
            "W_HOOK_UNAVAILABLE"
        ]
    );
    assert!(codes(&old).is_subset(&codes(&new)));
    // a template is stored as its own JSON text
    let template = |name: &str| -> String {
        let raw = new["errors_warnings"]["templates"][name].as_str().unwrap();
        serde_json::from_str(raw).expect("a JSON string")
    };
    assert_eq!(
        template("HOOK_NO_CITATION_MESSAGE"),
        "This commit touches code anchored to a decision and has no Implements trailer."
    );
    assert_eq!(
        template("HOOK_DIRECT_EDIT_MESSAGE"),
        "An agent edited rdy working-copy files directly."
    );
    assert_eq!(
        template("HOOK_DIRECT_EDIT_FIX"),
        "Read and write through rdy's tools. Call rdy_instructions and load rdy:write."
    );

    // the MCP inventory: one tool added, every other tool as it was
    let tools = |v: &Value| v["mcp"]["tools"].as_object().expect("tools").clone();
    let (was, now) = (tools(&old), tools(&new));
    assert_eq!(was.len(), 61);
    assert_eq!(now.len(), 62);
    let extra: Vec<&String> = now.keys().filter(|k| !was.contains_key(*k)).collect();
    assert_eq!(extra, ["rdy_hook"]);
    for (name, spec) in &was {
        assert_eq!(&now[name], spec, "{name} moved");
    }
    let names = |v: &Value| -> Vec<String> {
        v["mcp"]["tool_names"]
            .as_array()
            .unwrap()
            .iter()
            .map(|n| n.as_str().unwrap().to_string())
            .collect()
    };
    let mut expect = names(&old);
    expect.push("rdy_hook".to_string());
    expect.sort();
    let mut got = names(&new);
    got.sort();
    assert_eq!(got, expect);

    // the generated kungfu delivery: the tool has its row in the table and its ruleset's line
    let policy = rdy_engine::kungfu::policy("rdy_hook").expect("a kungfu row for rdy_hook");
    assert_eq!(policy.ruleset, Some("rdy:project-ops"));
    // the live table also holds the tools of later releases, each pinned by its own task
    assert!(rdy_engine::kungfu::TOOLS.len() >= 62);
    let owner = rdy_engine::kungfu::owner("project-ops").expect("the project-ops value");
    let line = owner.line("kf-00000000");
    assert!(
        line.contains("rdy_hook"),
        "the ruleset's delivery line names the tool: {line}"
    );

    // frozen: a later change is a successor fixture, and the predecessors keep their bytes
    let sha = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    assert_eq!(sha(&new_bytes), M4A_V1_SHA, "m4a-v1.json is frozen");
    assert_eq!(
        sha(&m4a5_fixture("mcp-http-v1.json").0),
        "13a8de668dedbbbd2591a6da4e24d65d7897de8368107ff90e9d89917e26a3de"
    );
}

/// m4bc1: the members of `m4bc-v1.json` that differ from its predecessor `m4a-v1.json`, as
/// `added|removed|changed <path>`. Closed: a member that is not here is byte-identical. The
/// fixtures' lists of identified entries are compared by identity (see [`m4a5_keyed`]); a list
/// without identities is one member.
///
/// Task 1 admits one enum value, so one schema member changes. The derived-identities scenario
/// hashes the pack into every landing id, so the ids and lines built from a landing id change with
/// it; [`m4bc1_basis_contract_changes_only_the_allowed_enum`] shows those changes are id text only.
const M4BC_CHANGES: &[(&str, &str)] = &[
    (
        "changed /schema_packs/rdy_standard/block_types/decision/fields/authority_basis/values",
        "m4bc1",
    ),
    (
        "added /derived_identities/scenario/tensions/tn-31af126dccec",
        "m4bc1",
    ),
    (
        "removed /derived_identities/scenario/tensions/tn-b193a13b5413",
        "m4bc1",
    ),
    (
        "removed /derived_identities/scenario/tensions/tn-bc2501dbc52a",
        "m4bc1",
    ),
    (
        "added /derived_identities/scenario/tensions/tn-c7804141f02d",
        "m4bc1",
    ),
    (
        "changed /derived_identities/scenario/inboxes/agent:a/a",
        "m4bc1",
    ),
    (
        "changed /derived_identities/scenario/logged_tensions",
        "m4bc1",
    ),
];

/// `v` with every run of 12 to 64 lowercase hexadecimal digits, in strings and in keys, replaced
/// by `#`: the shape of the value without its derived identifiers.
fn m4bc1_without_ids(v: &Value) -> Value {
    fn mask(s: &str) -> String {
        let mut out = String::new();
        let mut run = String::new();
        let flush = |out: &mut String, run: &mut String| {
            if (12..=64).contains(&run.len()) {
                out.push('#');
            } else {
                out.push_str(run);
            }
            run.clear();
        };
        for c in s.chars() {
            if c.is_ascii_digit() || ('a'..='f').contains(&c) {
                run.push(c);
            } else {
                flush(&mut out, &mut run);
                out.push(c);
            }
        }
        flush(&mut out, &mut run);
        out
    }
    match v {
        Value::String(s) => Value::String(mask(s)),
        Value::Array(a) => Value::Array(a.iter().map(m4bc1_without_ids).collect()),
        Value::Object(m) => Value::Object(
            m.iter()
                .map(|(k, x)| (mask(k), m4bc1_without_ids(x)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[test]
fn m4bc1_basis_contract_changes_only_the_allowed_enum() {
    let (old_bytes, old) = m4a5_fixture("m4a-v1.json");
    let (_, new) = m4a5_fixture("m4bc-v1.json");

    // every changed member is listed, and none else moved
    let mut found = vec![];
    m4a5_leaves(&m4a5_keyed(&old), &m4a5_keyed(&new), "", &mut found);
    // Task 5's import rows are listed in `M4BC5_CHANGES` and pinned by
    // `m4bc5_contract_diff_is_only_basis_and_import_additions`
    found.retain(|f| !M4BC5_CHANGES.contains(&f.as_str()));
    // the take guard's new fix text is pinned by `tcw_contract_adds_only_the_capacity_fix_text`
    found.retain(|f| !TCW_CHANGES.contains(&f.as_str()));
    let mut want: Vec<String> = M4BC_CHANGES.iter().map(|(p, _)| (*p).to_string()).collect();
    found.sort();
    want.sort();
    assert_eq!(
        found, want,
        "every changed path of m4bc-v1.json is listed, and none else"
    );

    // the one schema change: the closed list gains `reconstructed` at its end, in that one pack
    // member; the policy's own basis list and every other type are as they were
    let at = "/schema_packs/rdy_standard/block_types/decision/fields/authority_basis/values";
    let values = |v: &Value| -> Vec<String> {
        v.pointer(at)
            .and_then(Value::as_array)
            .expect("the basis values")
            .iter()
            .map(|s| s.as_str().expect("a string").to_string())
            .collect()
    };
    let mut expect = values(&old);
    assert_eq!(
        expect,
        [
            "direct_ruling",
            "recorded_ruling",
            "delegated",
            "precedent",
            "elimination",
            "none"
        ]
    );
    expect.push("reconstructed".to_string());
    assert_eq!(values(&new), expect);

    // the derived-identities change is id text only: with every derived hexadecimal identifier
    // masked, the section is as it was (counts, event names, conflict sets, wording)
    assert_eq!(
        m4bc1_without_ids(&new["derived_identities"]),
        m4bc1_without_ids(&old["derived_identities"]),
        "the scenario changed beyond its derived identifiers"
    );
    for member in [
        "conflict_id",
        "consequence_id",
        "domains",
        "pair_key",
        "scenario/conflicts",
        "scenario/events",
    ] {
        let p = format!("/derived_identities/{member}");
        assert_eq!(new.pointer(&p), old.pointer(&p), "{p} moved");
    }

    // nothing is removed from the predecessor outside the renamed tension ids, and the other
    // predecessors keep their bytes
    assert!(
        found
            .iter()
            .filter(|f| f.starts_with("removed "))
            .all(|f| f.starts_with("removed /derived_identities/scenario/tensions/tn-")),
        "{found:#?}"
    );
    for member in [
        "/config",
        "/dump_load",
        "/errors_warnings",
        "/inventory_version",
        "/markdown_exports",
        "/signatures",
        "/site_urls",
        "/store",
        "/sync",
        "/working_copy",
    ] {
        assert_eq!(
            tcw_without_capacity_fix(&new).pointer(member),
            old.pointer(member),
            "{member} moved"
        );
    }
    let sha = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    assert_eq!(sha(&old_bytes), M4A_V1_SHA, "m4a-v1.json is frozen");
}

/// m4bc5: the members of `m4bc-v1.json` that Task 5 changes after Task 1's, as
/// `added|changed <path>` in the fixtures' keyed paths (see [`m4a5_keyed`]). Closed: the import
/// tool's three options, the import command's three flags and their group, and the new probes of
/// the Markdown import. Every one is an addition but the group's argument list.
/// The publication take's holder capacity guard adds one fix text to the public contract: the
/// refusal's own words are new, and no other member moves. Pinned by
/// [`tcw_contract_adds_only_the_capacity_fix_text`].
const TCW_CHANGES: &[&str] = &["added /errors_warnings/templates/CAPACITY_FIX"];

/// `doc` without the one member [`TCW_CHANGES`] adds, for the pins that hold a section as it was.
fn tcw_without_capacity_fix(doc: &Value) -> Value {
    let mut doc = doc.clone();
    if let Some(t) = doc
        .pointer_mut("/errors_warnings/templates")
        .and_then(Value::as_object_mut)
    {
        t.remove("CAPACITY_FIX");
    }
    doc
}

/// tcw: the capacity guard's contract change is exactly one added template, and its text is the
/// guard's fix text in `rdy-store`'s holder check.
#[test]
fn tcw_contract_adds_only_the_capacity_fix_text() {
    let (_, old) = m4a5_fixture("m4a-v1.json");
    let (_, new) = m4a5_fixture("m4bc-v1.json");
    let mut found = vec![];
    m4a5_leaves(&m4a5_keyed(&old), &m4a5_keyed(&new), "", &mut found);
    for path in TCW_CHANGES {
        assert!(
            found.iter().any(|f| f == path),
            "{path} is no longer a change"
        );
    }
    assert!(old["errors_warnings"]["templates"]["CAPACITY_FIX"].is_null());
    let source =
        std::fs::read_to_string(workspace_root().join("crates/rdy-store/src/check_holder.rs"))
            .expect("the holder check source");
    let text = "keep the project; this holder takes no more history until its limit is raised";
    assert!(
        source.contains(&format!(
            "pub(crate) const CAPACITY_FIX: &str =\n    \"{text}\";"
        )),
        "the guard's fix text moved"
    );
    assert_eq!(
        new["errors_warnings"]["templates"]["CAPACITY_FIX"],
        json!(format!("\"{text}\""))
    );
}

const M4BC5_CHANGES: &[&str] = &[
    "added /cli/runtime/probes/import md",
    "added /cli/runtime/probes/import md preview",
    "added /cli/runtime/probes/import md without flag",
    "added /cli/tree/subcommands/name=import/args/id=dry_run",
    "added /cli/tree/subcommands/name=import/args/id=expected_source",
    "added /cli/tree/subcommands/name=import/args/id=md",
    "changed /cli/tree/subcommands/name=import/groups/id=ImportArgs/args",
    "added /mcp/result_fields/rdy_import md",
    "added /mcp/result_fields/rdy_import md preview",
    "added /mcp/result_fields/rdy_import md without flag",
    "added /mcp/tools/rdy_import/input_schema/properties/dry_run",
    "added /mcp/tools/rdy_import/input_schema/properties/expected_source",
    "added /mcp/tools/rdy_import/input_schema/properties/md",
];

#[test]
fn m4bc5_contract_diff_is_only_basis_and_import_additions() {
    let (_, old) = m4a5_fixture("m4a-v1.json");
    let (_, new) = m4a5_fixture("m4bc-v1.json");
    let mut found = vec![];
    m4a5_leaves(&m4a5_keyed(&old), &m4a5_keyed(&new), "", &mut found);

    // Task 1's rows are listed in `M4BC_CHANGES`; every other changed member is Task 5's, and
    // each is the import tool or the import command
    let task1: Vec<String> = M4BC_CHANGES.iter().map(|(p, _)| (*p).to_string()).collect();
    for path in &task1 {
        assert!(found.contains(path), "{path} is no longer a change");
    }
    let mut mine: Vec<String> = found
        .iter()
        .filter(|f| !task1.contains(f) && !TCW_CHANGES.contains(&f.as_str()))
        .cloned()
        .collect();
    let mut want: Vec<String> = M4BC5_CHANGES.iter().map(|p| (*p).to_string()).collect();
    mine.sort();
    want.sort();
    assert_eq!(
        mine, want,
        "every changed path after Task 1's is listed, and none else"
    );
    // nothing the predecessor records is gone, and the one changed member is a group's list
    assert!(found.iter().all(|f| !f.starts_with("removed ")
        || f.starts_with("removed /derived_identities/scenario/tensions/tn-")));

    // the tool: the three options are optional; `dir` and `view` stay required
    let schema = &new["mcp"]["tools"]["rdy_import"]["input_schema"];
    let props = schema["properties"].as_object().expect("properties");
    let mut names: Vec<&str> = props.keys().map(String::as_str).collect();
    names.sort_unstable();
    assert_eq!(names, ["dir", "dry_run", "expected_source", "md", "view"]);
    assert_eq!(schema["required"], json!(["dir", "view"]));
    assert_eq!(schema["additionalProperties"], json!(false));
    for (k, ty) in [
        ("md", "boolean"),
        ("dry_run", "boolean"),
        ("expected_source", "string"),
    ] {
        let t = &props[k]["type"];
        assert!(*t == json!(ty) || *t == json!([ty, "null"]), "{k}: {t}");
    }
    // the two words that were there are as they were
    assert_eq!(
        props["dir"],
        old["mcp"]["tools"]["rdy_import"]["input_schema"]["properties"]["dir"]
    );
    assert_eq!(
        props["view"],
        old["mcp"]["tools"]["rdy_import"]["input_schema"]["properties"]["view"]
    );
    // no tool is added or removed: the inventory is the predecessor's
    assert_eq!(new["mcp"]["tool_names"], old["mcp"]["tool_names"]);
    assert_eq!(
        new["mcp"]["tools"].as_object().unwrap().len(),
        old["mcp"]["tools"].as_object().unwrap().len()
    );
    for (name, spec) in old["mcp"]["tools"].as_object().unwrap() {
        if name != "rdy_import" {
            assert_eq!(&new["mcp"]["tools"][name], spec, "{name} moved");
        }
    }

    // the old import probes keep their bytes; the new ones are separate rows
    for label in ["rdy_import", "rdy_import reader", "rdy_import unknown key"] {
        assert_eq!(
            new["mcp"]["result_fields"][label], old["mcp"]["result_fields"][label],
            "{label} moved"
        );
    }
    for label in [
        "rdy_import md preview",
        "rdy_import md",
        "rdy_import md without flag",
    ] {
        assert!(old["mcp"]["result_fields"].get(label).is_none(), "{label}");
        assert!(new["mcp"]["result_fields"].get(label).is_some(), "{label}");
    }
    let md = &new["mcp"]["result_fields"]["rdy_import md preview"]["ok"];
    assert_eq!(
        shape_keys(md),
        ["blocks", "dry_run", "files", "source_digest", "unmapped"]
    );
    assert_eq!(shape_keys(&md["files"][0]), ["blocks", "doc_key", "path"]);
    assert_eq!(shape_keys(&md["unmapped"][0]), ["kind", "line", "path"]);
    let imported = &new["mcp"]["result_fields"]["rdy_import md"]["ok"];
    for k in ["source_digest", "files", "unmapped", "created", "changes"] {
        assert!(imported.get(k).is_some(), "{k}");
    }
    assert_eq!(
        shape_keys(&new["mcp"]["result_fields"]["rdy_import md without flag"]["refused"]),
        ["code", "fix", "issues", "message"]
    );

    // the command: its flags, in the clap tree, and the probes of the Markdown forms
    let command = |v: &Value| -> Value {
        v["cli"]["tree"]["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "import")
            .cloned()
            .expect("import")
    };
    let flags = |v: &Value| -> Vec<String> {
        command(v)["args"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|a| a["long"].as_str().map(str::to_string))
            .collect()
    };
    let (was, now) = (flags(&old), flags(&new));
    for long in ["md", "dry-run", "expected-source"] {
        assert!(
            !was.contains(&long.to_string()) && now.contains(&long.to_string()),
            "{long}"
        );
    }
    assert_eq!(command(&new)["subcommands"], command(&old)["subcommands"]);
    for command in new["cli"]["tree"]["subcommands"].as_array().unwrap() {
        if command["name"] != "import" {
            let was = old["cli"]["tree"]["subcommands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["name"] == command["name"])
                .expect("a command of the predecessor");
            assert_eq!(command, was, "{} moved", command["name"]);
        }
    }
    let (op, np) = (
        old["cli"]["runtime"]["probes"].as_object().unwrap(),
        new["cli"]["runtime"]["probes"].as_object().unwrap(),
    );
    for (label, row) in op {
        assert_eq!(&np[label], row, "{label} moved");
    }
    let added: Vec<&String> = np.keys().filter(|k| !op.contains_key(*k)).collect();
    assert_eq!(
        added,
        ["import md", "import md preview", "import md without flag"]
    );
    assert_eq!(
        np["import md without flag"]["stderr"],
        json!({"code": "string", "fix": "string", "message": "string"})
    );
    assert_eq!(
        new["cli"]["runtime"]["not_probed_commands"],
        old["cli"]["runtime"]["not_probed_commands"]
    );

    // every other row is the predecessor's but for Task 1's ids and enum
    for member in [
        "/config",
        "/dump_load",
        "/errors_warnings",
        "/inventory_version",
        "/markdown_exports",
        "/signatures",
        "/site_urls",
        "/store",
        "/sync",
        "/working_copy",
    ] {
        assert_eq!(
            tcw_without_capacity_fix(&new).pointer(member),
            old.pointer(member),
            "{member} moved"
        );
    }
    assert_eq!(
        m4bc1_without_ids(&new["derived_identities"]),
        m4bc1_without_ids(&old["derived_identities"])
    );
    // the guards read the released baseline, and it never moves
    let released = read_released();
    assert_ne!(
        released["mcp"]["tools"]["rdy_import"],
        new["mcp"]["tools"]["rdy_import"]
    );
}

/// sdl7 (SD1 Task 7; D-RP6SM, D-918YB, D-7K4Z0, D-8T7PA): the members of `sd1-v1.json` that
/// differ from its predecessor `disclosure-review-v1.json`, as `added|changed <path>` in the
/// fixtures' keyed paths (see [`m4a5_keyed`]), each with the reason it moves. Closed: the
/// registered feature and kind 30 (store), the feature-gated frame kind and the new dump members
/// (dump), the sync kind and the new stream members (sync). The upgrade, compact, redaction,
/// probe and agent-guide surfaces hold nothing else: their rows are the predecessor's.
const SDL7_CHANGES: &[(&str, &str)] = &[
    (
        "added /dump_load/feature_frame_kinds",
        "the feature-gated dump frame kinds are captured: foreign_copy (29, already released) and snapshot_delta (30); the dump header and format number stay",
    ),
    (
        "added /dump_load/fixture_digests/v4-f1-e1-snapshot-delta.expect.json",
        "the first-use dump pair of the feature, frozen once",
    ),
    (
        "added /dump_load/fixture_digests/v4-f1-e1-snapshot-delta.rdydump",
        "the first-use dump of the feature, frozen once",
    ),
    (
        "added /store/creation_baseline/features/name=snapshot_delta",
        "a new store lists snapshot_delta from its first batch",
    ),
    (
        "changed /store/creation_baseline_text",
        "the FORMAT text of a new store names the third feature",
    ),
    (
        "added /store/encoding_versions/first/SNAPSHOT_DELTA",
        "kind 30 starts at encoding 1",
    ),
    (
        "added /store/encoding_versions/latest/SNAPSHOT_DELTA",
        "kind 30 stays at encoding 1",
    ),
    (
        "changed /store/encoding_versions/registered",
        "the registered (kind, encoding) pairs gain kind 30 encoding 1",
    ),
    (
        "added /store/feature_rules/snapshot_delta",
        "the activation rule of the feature, in words",
    ),
    (
        "added /store/features/name=snapshot_delta",
        "the registry gains the incompatible feature snapshot_delta",
    ),
    (
        "added /store/kind_ids/SNAPSHOT_DELTA",
        "kind 30 is assigned",
    ),
    (
        "added /store/ordinals/others/ImpactKind",
        "the removal report's ImpactKind gains SnapshotDelta at the end (ordinal 15)",
    ),
    (
        "changed /store/registered_names",
        "the registry's names gain snapshot_delta",
    ),
    (
        "added /sync/fixture_digests/v2-f1-e1-snapshot-delta.expect.json",
        "the first-use sync pair of the feature, frozen once",
    ),
    (
        "added /sync/fixture_digests/v2-f1-e1-snapshot-delta.rdysync",
        "the first-use sync batch of the feature, frozen once",
    ),
    ("changed /sync/sync_kinds", "SYNC_KINDS gains kind 30"),
];

/// The review-row members that `sd1-v1.json` adds after SD1, on both surfaces of the publication
/// check (D-5WDC2, D-EGFYD, D-9PG33, D-62KA3, D-YKZNK): the disclosure review is not released, so
/// its additions extend the current fixture and add no successor. A changed doc row gains folder,
/// its flag, position and the outline; a change row its section ids; a removed doc row folder, its
/// flag and position; an included or added row the flag and position, and its outline rows become
/// objects; reference rows (unkeyed lists) gain `source_doc_redacted`; dropped decisions gain
/// `count`.
fn rr2_changes() -> Vec<String> {
    const CHANGED_DOC: [&str; 5] = [
        "folder",
        "folder_redacted",
        "omitted_outline",
        "outline",
        "position",
    ];
    const CHANGE_ROW: [&str; 3] = ["before_section", "before_section_id", "section_id"];
    const REMOVED_DOC: [&str; 3] = ["folder", "folder_redacted", "position"];
    const SUMMARY: [&str; 2] = ["folder_redacted", "position"];
    let mut out = vec![];
    for (surface, result) in [
        ("/cli/runtime/probes/publication check", "stdout"),
        ("/mcp/result_fields/rdy_publication_check", "ok"),
    ] {
        let against = format!("{surface} against/{result}");
        let first = format!("{surface} first/{result}");
        let rows = format!("{surface} review rows/{result}");
        for (p, d) in [
            (&against, format!("{against}/disclosure")),
            (&rows, format!("{rows}/disclosure/|null")),
        ] {
            for m in CHANGED_DOC {
                out.push(format!("added {d}/changed_docs/id=string/{m}"));
            }
            for m in CHANGE_ROW {
                out.push(format!(
                    "added {d}/changed_docs/id=string/changes/id=string/{m}"
                ));
            }
            for m in REMOVED_DOC {
                out.push(format!("added {d}/removed_docs/id=string/{m}"));
            }
            out.push(format!("added {p}/references/dropped_decisions/count"));
        }
        for m in SUMMARY {
            out.push(format!("added {first}/included/rows/id=string/{m}"));
            out.push(format!(
                "added {rows}/disclosure/|null/added_docs/id=string/{m}"
            ));
            out.push(format!("added {rows}/included/|null/rows/id=string/{m}"));
        }
        out.push(format!("added {first}/references/dropped_decisions/count"));
        out.push(format!(
            "changed {rows}/disclosure/|null/added_docs/id=string/outline"
        ));
        out.push(format!(
            "changed {rows}/included/|null/rows/id=string/outline"
        ));
        out.push(format!("changed {rows}/disclosure/|null/new_references"));
        out.push(format!("changed {rows}/references/links_outside/rows"));
        out.push(format!("changed {rows}/references/rows"));
    }
    out
}

/// The SHA-256 of the predecessor `disclosure-review-v1.json`, which this successor copies first.
/// The disclosure review plan merged first, so it re-anchors SD1 (`readme-from-rdy-v1.json` >
/// `disclosure-review-v1.json` > `sd1-v1.json`).
const SDL7_PREDECESSOR_SHA: &str =
    "956044b4b5e6a51a9810f31a4c0c16ad81aa9a035d735ed4d8b9d7a1d9edf139";

/// sdl7: `sd1-v1.json` is the byte-copied predecessor with the snapshot-delta surfaces added and
/// nothing else changed. Every changed member is in [`SDL7_CHANGES`] with its reason; the
/// predecessor keeps its bytes. The behaviours the successor records are checked live: a new
/// store lists the feature from its first batch; an empty legacy store's upgrade turns the
/// feature on with the one step and no delta; an upload's held base delta is a typed
/// prerequisite; and the compact report names kind 30.
#[test]
fn sdl7_contract_changes_only_delta_surfaces() {
    let (old_bytes, old) = m4a5_fixture("disclosure-review-v1.json");
    let (_, new) = m4a5_fixture("sd1-v1.json");
    let sha = |bytes: &[u8]| -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    };
    assert_eq!(
        sha(&old_bytes),
        SDL7_PREDECESSOR_SHA,
        "disclosure-review-v1.json is frozen"
    );
    let mut found = vec![];
    m4a5_leaves(&m4a5_keyed(&old), &m4a5_keyed(&new), "", &mut found);
    let mut want: Vec<String> = SDL7_CHANGES.iter().map(|(p, _)| (*p).to_string()).collect();
    want.extend(rr2_changes());
    found.sort();
    want.sort();
    assert_eq!(
        found, want,
        "every changed path of sd1-v1.json is listed with its reason, and none else"
    );
    // nothing the predecessor records is gone
    assert!(
        found.iter().all(|f| !f.starts_with("removed ")),
        "{found:#?}"
    );
    // every other row is the predecessor's: no tool, command, error, config or pack moved; the
    // `cli` and `mcp` rows move only by the review-row members of [`rr2_changes`]
    for member in [
        "/config",
        "/derived_identities",
        "/errors_warnings",
        "/inventory_version",
        "/markdown_exports",
        "/schema_packs",
        "/signatures",
        "/site_urls",
        "/working_copy",
    ] {
        assert_eq!(new.pointer(member), old.pointer(member), "{member} moved");
    }
    // the feature row and the registry
    let features = new["store"]["features"].as_array().expect("features");
    let row = features
        .iter()
        .find(|f| f["name"] == json!("snapshot_delta"))
        .expect("the registered feature");
    assert_eq!(row["class"], json!("incompatible"));
    assert_eq!(new["store"]["kind_ids"]["SNAPSHOT_DELTA"], json!(30));
    assert_eq!(
        new["store"]["encoding_versions"]["first"]["SNAPSHOT_DELTA"],
        json!(1)
    );
    // the format numbers, the magic and the manifest grammar do not move (the scalar store
    // format stays 19, the dump format 4 and the tag-history stream format 2)
    for pointer in [
        "/dump_load/dump_format",
        "/dump_load/magic",
        "/sync/stream_format",
        "/sync/magic",
        "/store/activation",
        "/store/manifest",
    ] {
        let was = old.pointer(pointer);
        assert!(was.is_some(), "{pointer} is a member");
        assert_eq!(new.pointer(pointer), was, "{pointer}");
    }
    assert_eq!(new["dump_load"]["dump_format"], json!(4));
    assert_eq!(new["sync"]["stream_format"], json!(2));

    // first-batch activation: a new store lists the feature, and a project open plans no upgrade
    let baseline = baseline_features();
    let mut sorted: Vec<&str> = baseline.features.iter().map(|f| f.name.as_str()).collect();
    sorted.sort();
    assert_eq!(
        sorted,
        [
            "content_hash_v2",
            "dedup_spans",
            "object_encoding",
            "snapshot_delta"
        ]
    );
    let t = tempfile::tempdir().unwrap();
    let fresh = t.path().join("fresh");
    rdy_engine::Rdy::init(&fresh, "rdy-standard")
        .unwrap()
        .close()
        .unwrap();
    {
        let s = rdy_store::Store::open_with_policy(
            &rdy_engine::maintenance::store_dir(&fresh),
            rdy_store::OpenPolicy::RequireCurrent,
        )
        .unwrap();
        assert!(s.features().has("snapshot_delta"));
    }
    let plan = rdy_engine::maintenance::run(&fresh, true).unwrap();
    assert!(plan.steps.is_empty() && !plan.changed, "{plan:?}");

    // an empty legacy store's upgrade report: the snapshot-delta step, then span maps' step, one
    // batch, a receipt and no delta
    let legacy = t.path().join("legacy");
    {
        let _legacy = rdy_store::format::legacy_writer_for_tests();
        rdy_engine::Rdy::init(&legacy, "rdy-standard")
            .unwrap()
            .close()
            .unwrap();
    }
    let report = rdy_engine::maintenance::run(&legacy, false).unwrap();
    assert!(report.changed, "{report:?}");
    assert_eq!(
        report.steps,
        [
            "snapshot_delta".to_string(),
            rdy_store::upgrade::DEDUP_SPANS_STEP.to_string()
        ]
    );
    assert!(report.batch.is_some() && report.receipt.is_some());
    {
        let s = rdy_store::Store::open_with_policy(
            &rdy_engine::maintenance::store_dir(&legacy),
            rdy_store::OpenPolicy::RequireCurrent,
        )
        .unwrap();
        assert!(s.features().has("snapshot_delta"));
        assert!(s.reader().project_landings().unwrap().is_empty(), "empty");
    }

    // held-base prerequisite: the upload of the next landing names the held base delta
    let recipe = rdy_qa::snapshot_delta_fixture::Recipe {
        blocks: 5,
        landings: 4,
        sets: 2,
    };
    let hist = recipe.build();
    let mut src = rdy_store::Store::create(&t.path().join("src")).unwrap();
    hist.write_into(&mut src).unwrap();
    let v1 = src.put_tag(&hist.tag("v1.0.0", 2)).unwrap();
    let v2 = src.put_tag(&hist.tag("v2.0.0", 3)).unwrap();
    let reader = src.reader();
    let known: std::collections::BTreeSet<_> =
        rdy_store::closure::closure(&reader, v1, &Default::default())
            .unwrap()
            .records
            .into_iter()
            .collect();
    let next = rdy_store::closure::closure(&reader, v2, &known).unwrap();
    assert!(
        next.prerequisites
            .iter()
            .any(|k| k.kind == kinds::SNAPSHOT_DELTA && k.hash == hist.deltas[2]),
        "the held base delta is a prerequisite: {:?}",
        next.prerequisites
    );
    assert!(
        next.records
            .iter()
            .any(|k| k.kind == kinds::SNAPSHOT_DELTA && k.hash == hist.deltas[3]),
        "the new landing's delta travels"
    );

    // compact rows: kind 30 is a row of its own, in the dry-run and unsupported goldens
    for file in ["rdy_compact--dry-run.json", "rdy_compact--unsupported.json"] {
        let g: Value = serde_json::from_str(
            &std::fs::read_to_string(qa_root().join("tests/golden/mcp").join(file)).unwrap(),
        )
        .unwrap();
        let text = g.to_string();
        assert!(text.contains("\"snapshot_delta\""), "{file}");
        assert!(
            !text.contains("\"name\":\"snapshot\""),
            "{file}: no kind 5 row"
        );
        let _ = rows;
    }
}
