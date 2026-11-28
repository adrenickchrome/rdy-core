//! r619 (D-FP6Y1): `<id>@<content hash>` reads the latest stored version of the block with that
//! content hash. An exact tag name wins first; a content pin takes 12 to 64 hex digits after a
//! local block id and no scope. One bounded scan of the stored BLOCK objects before the read's
//! captured boundary picks the match with the greatest log location; it charges each payload's
//! stored length before it decodes, and keeps at most two distinct matching content hashes.
use rdy_engine::tool_reads::{self, ContentScan, ContentScanCounts, StoredContent};
use rdy_engine::*;
use rdy_model::redaction::{CONTENT_REMOVED, RedactTarget};
use rdy_model::*;
use rdy_store::kinds;
use serde_json::{Value, json};

#[allow(dead_code)]
#[path = "../../../rdy-store/tests/support/redaction.rs"]
mod redaction_fixture;

fn writer() -> Session {
    Session {
        actor: "agent:a".into(),
        run: None,
        role: Role::Writer,
        kind: SessionKind::Human,
    }
}

fn founder() -> Session {
    Session::human("human:founder".into(), Role::Approver).unwrap()
}

fn write(r: &mut Rdy, view: &str, ops: Value) -> WriteResult {
    r.write(
        &writer(),
        WriteRequest {
            view: view.into(),
            ops: serde_json::from_value(ops).unwrap(),
            justification: None,
            message: format!("write to {view}"),
        },
    )
    .unwrap_or_else(|e| panic!("write to {view}: {e}"))
}

fn land(r: &mut Rdy, view: &str) {
    let p = r
        .propose(&writer(), view, view, Some(crate::common::TEST_SUMMARY))
        .unwrap();
    crate::common::confirm_exceptions(r, &founder(), &p);
    r.land(&founder(), &p.id).unwrap();
}

fn bid(s: &str) -> BlockId {
    BlockId::parse(s).unwrap()
}

/// A landed doc `spec` > section `Rules` > prose `p` ("First text."); returns (doc, section, p).
fn landed(r: &mut Rdy) -> (BlockId, BlockId, BlockId) {
    let w = write(
        r,
        "a",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "section", "id": "$s", "parent": "$d", "fields": {"title": "Rules"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$s", "body": "First text."}
        ]),
    );
    land(r, "a");
    (
        bid(&w.created["$d"]),
        bid(&w.created["$s"]),
        bid(&w.created["$p"]),
    )
}

fn project() -> (tempfile::TempDir, Rdy) {
    let dir = tempfile::tempdir().unwrap();
    let r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    (dir, r)
}

/// The content hash a pin of `id` in `scope` records.
fn pin_of(st: &ReadState, scope: &Scope, id: &BlockId) -> Hash {
    st.block(scope, id)
        .unwrap()
        .content_hash_with(st.reader().tracking())
}

fn short(h: &Hash) -> String {
    h.to_string()[..12].to_string()
}

fn resolve(st: &ReadState, input: &str) -> Result<Option<StoredContent>, RdyError> {
    tool_reads::resolve_stored_content(st, input, None)
}

fn found(st: &ReadState, input: &str) -> StoredContent {
    resolve(st, input)
        .unwrap_or_else(|e| panic!("{input}: {e}"))
        .unwrap_or_else(|| panic!("{input}: not a content pin"))
}

fn refused(e: RdyError, code: &str, message: &str, fix: &str) {
    assert_eq!(
        (e.code, e.message.as_str(), e.fix.as_str()),
        (code, message, fix),
        "{message}"
    );
}

const LENGTH: &str = "a content hash needs 12 to 64 hex digits";
const LENGTH_FIX: &str = "give a tag name or a content hash of 12 to 64 hex digits";
const LOCAL: &str = "a content-hash read needs a local block id";
const LOCAL_FIX: &str = "use <id>@<content hash> with a local block id";

/// The read's entries as rdy_read gives them, in session view `view` with no explicit scope.
fn entries(st: &ReadState, input: &str, format: &str, pattern: Option<&str>) -> Vec<String> {
    tool_reads::read_entries(st, input, "b", &None, format, pattern)
        .unwrap_or_else(|e| panic!("{input} {format}: {e}"))
        .entries
}

/// The refusal of a read that must fail.
fn read_err(
    st: &ReadState,
    input: &str,
    view: &str,
    scope: &Option<String>,
    format: &str,
    pattern: Option<&str>,
) -> RdyError {
    match tool_reads::read_entries(st, input, view, scope, format, pattern) {
        Ok(r) => panic!("{input}: read {:?}", r.entries),
        Err(e) => e,
    }
}

/// Every stored BLOCK object before the state's boundary: (count, stored payload bytes).
fn stored_blocks(st: &ReadState) -> (usize, u64) {
    let reader = st.reader();
    let (mut n, mut bytes) = (0usize, 0u64);
    reader
        .for_each_object_of(kinds::BLOCK, |h| {
            if reader
                .kind_location(kinds::BLOCK, &h)?
                .is_some_and(|at| at < st.seq())
            {
                n += 1;
                bytes += reader.stored_len(kinds::BLOCK, &h)?;
            }
            Ok(())
        })
        .unwrap();
    (n, bytes)
}

/// r619: a pin reads the stored version of its content even when no live scope holds it, and it
/// returns the block alone: a pinned doc reads no descendants and invents no ancestors.
#[test]
fn r619_hash_pin_reads_noncanon_stored_content() {
    let (_d, mut r) = project();
    let (doc, section, p) = landed(&mut r);
    write(
        &mut r,
        "b",
        json!([{"op": "update", "id": p.to_string(), "body": "Second text."}]),
    );
    let st = r.read();
    let view = Scope::View("b".into());
    let second = pin_of(&st, &view, &p);
    let second_version = st.block(&view, &p).unwrap().version_hash();
    drop(st);
    write(
        &mut r,
        "b",
        json!([{"op": "update", "id": p.to_string(), "body": "Third text."}]),
    );
    let st = r.read();
    // no live scope holds the second version any more
    for scope in [Scope::Canon, view.clone()] {
        assert_ne!(st.block(&scope, &p).unwrap().version_hash(), second_version);
    }
    let sc = found(&st, &format!("{p}@{}", short(&second)));
    assert_eq!(sc.block.id, p);
    assert_eq!(sc.block.body, "Second text.");
    assert_eq!(sc.content_hash, second);
    assert_eq!(sc.object_hash, second_version);
    // the whole hash, in upper case, reads the same version
    let whole = found(
        &st,
        &format!("{p}@{}", second.to_string().to_ascii_uppercase()),
    );
    assert_eq!(whole.object_hash, second_version);
    // a ref line's head pins it too
    let line = found(&st, &format!("[{p}@{}] Spec: \"Second\"", short(&second)));
    assert_eq!(line.object_hash, second_version);
    // rdy_read gives that version alone, in the session's default view (not an explicit scope)
    let yaml = entries(&st, &format!("{p}@{}", short(&second)), "yaml", None);
    assert_eq!(yaml.len(), 1, "{yaml:?}");
    assert!(yaml[0].contains("Second text."), "{yaml:?}");
    assert!(!yaml[0].contains("Third") && !yaml[0].contains("First"));
    // a pinned doc and a pinned section read alone: no current descendants
    let doc_pin = format!("{doc}@{}", short(&pin_of(&st, &Scope::Canon, &doc)));
    let compact = entries(&st, &doc_pin, "compact", None);
    assert_eq!(compact, vec![format!("{doc} doc: Spec")]);
    assert_eq!(
        entries(&st, &doc_pin, "markdown", None),
        vec![format!("# Spec {{#{doc}}}")]
    );
    let section_pin = format!("{section}@{}", short(&pin_of(&st, &Scope::Canon, &section)));
    let md = entries(&st, &section_pin, "markdown", None);
    assert_eq!(md.len(), 1, "{md:?}");
    assert!(
        md[0].contains("Rules") && !md[0].contains("text."),
        "{md:?}"
    );
    let read = tool_reads::read_entries(&st, &doc_pin, "b", &None, "compact", None).unwrap();
    assert_eq!(read.ids, vec![doc.clone()]);
    assert_eq!(read.root, doc);
    assert!(read.conflict.is_none() && read.warnings.is_empty());
    assert!(read.as_built.iter().all(Option::is_none));
}

const TRK_PACK: &str = "\
name: trk
version: \"1\"
extends: rdy-standard
block_types:
  decision:
    prefix: D
    traits: [normative]
    fields:
      disposition: { kind: str }
    tracking: [disposition]
";

/// A project whose decisions have the tracking field `disposition`, and one landed prose block.
fn trk_project() -> (tempfile::TempDir, Rdy, BlockId) {
    let dir = tempfile::tempdir().unwrap();
    drop(Rdy::init(dir.path(), "rdy-standard").unwrap());
    std::fs::write(dir.path().join(".rdy/packs/trk.yaml"), TRK_PACK).unwrap();
    std::fs::write(dir.path().join(".rdy.yaml"), "pack: trk\n").unwrap();
    let mut r = Rdy::open(dir.path()).unwrap();
    let (_, _, p) = landed(&mut r);
    (dir, r, p)
}

/// Four stored versions of decision `D-R619A` with equal content: a base, then a new order key,
/// then a new tracking field value, then an engine field.
fn equal_variants(r: &Rdy, p: &BlockId) -> Vec<Block> {
    let st = r.read();
    let mut base = st.block(&Scope::Canon, p).unwrap();
    base.id = bid("D-R619A");
    base.block_type = "decision".into();
    base.fields.insert(
        "statement".into(),
        FieldValue::Str("Pins read content.".into()),
    );
    base.fields
        .insert("disposition".into(), FieldValue::Str("open".into()));
    let mut order = base.clone();
    order.order = format!("{}z", base.order);
    let mut tracked = order.clone();
    tracked
        .fields
        .insert("disposition".into(), FieldValue::Str("done".into()));
    let mut engine = tracked.clone();
    engine.fields.insert(
        rdy_model::engine_fields::REFLECTS_AT.into(),
        FieldValue::Str("0123456789abcdef0123456789abcdef01234567".into()),
    );
    let all = vec![base, order, tracked, engine];
    let t = st.reader().tracking();
    let hashes: std::collections::BTreeSet<Hash> =
        all.iter().map(|b| b.content_hash_with(t)).collect();
    assert_eq!(hashes.len(), 1, "the variants share one content hash");
    let versions: std::collections::BTreeSet<Hash> = all.iter().map(Block::version_hash).collect();
    assert_eq!(versions.len(), 4, "each variant is its own stored version");
    all
}

/// Stores `blocks` in that order; returns their object hashes.
fn put_blocks(r: &mut Rdy, blocks: &[Block]) -> Vec<Hash> {
    let out = blocks
        .iter()
        .map(|b| r.store_mut().put(kinds::BLOCK, b).unwrap())
        .collect();
    r.seal_open().unwrap();
    r.invalidate();
    out
}

/// r619: equal content at another order key, tracking value or engine field is one content
/// hash, never ambiguity; the version stored last in the log wins, whatever its object hash.
#[test]
fn r619_latest_equal_content_uses_log_order() {
    for reversed in [false, true] {
        let (_d, mut r, p) = trk_project();
        let mut blocks = equal_variants(&r, &p);
        if reversed {
            blocks.reverse();
        }
        let hashes = put_blocks(&mut r, &blocks);
        let st = r.read();
        let content = blocks[0].content_hash_with(st.reader().tracking());
        let sc = found(&st, &format!("D-R619A@{}", short(&content)));
        assert_eq!(
            sc.object_hash,
            *hashes.last().unwrap(),
            "reversed {reversed}"
        );
        assert_eq!(&sc.block, blocks.last().unwrap(), "reversed {reversed}");
        assert_eq!(sc.content_hash, content);
        // the greatest location, not the greatest hash: the two orders pick opposite ends
        let reader = st.reader();
        let at = |h: &Hash| reader.kind_location(kinds::BLOCK, h).unwrap().unwrap();
        assert!(hashes.iter().all(|h| at(h) <= at(&sc.object_hash)));
    }
}

/// r619: an exact tag name is looked up first. A tag whose name is all hex reads as the tag path
/// reads it, before the hash grammar and before the scope rule; another spelling is a hash.
#[test]
fn r619_tag_wins_before_hash_and_scope_rules() {
    let (_d, mut r) = project();
    let (_, _, p) = landed(&mut r);
    let landing = r.read().canon_head().unwrap();
    for name in ["abcdef123456", "abc"] {
        r.store_mut()
            .put_tag(&Tag {
                name: name.into(),
                landing,
                message: None,
                tagged_by: Provenance {
                    actor: "human:founder".into(),
                    run: None,
                    role: Role::Approver,
                    at_ms: 0,
                },
            })
            .unwrap();
    }
    r.seal_open().unwrap();
    r.invalidate();
    let st = r.read();
    for name in ["abcdef123456", "abc"] {
        let input = format!("{p}@{name}");
        assert!(resolve(&st, &input).unwrap().is_none(), "{input}");
        assert!(
            tool_reads::resolve_stored_content(&st, &input, Some("canon"))
                .unwrap()
                .is_none(),
            "{input}: the tag wins before the scope rule"
        );
        // the tag path's own answers, unchanged
        let e = read_err(&st, &input, "b", &None, "compact", None);
        assert_eq!(e.code, E_BAD_TAG_NAME, "{input}: {e}");
        let e = read_err(&st, &input, "b", &Some("canon".into()), "compact", None);
        refused(
            e,
            E_BAD_INPUT,
            &format!("{p} pins version {name}; drop scope or make it tag:{name}"),
            rdy_model::reference::PIN_CLASH_FIX,
        );
    }
    // another spelling of the tag is no tag: it is a content hash, and none matches
    let e = resolve(&st, &format!("{p}@ABCDEF123456")).unwrap_err();
    refused(
        e,
        E_NOT_FOUND,
        &format!("no stored content of {p} matches abcdef123456"),
        "check the block id and content hash",
    );
    // a short all-hex suffix that names no tag is a length error
    refused(
        resolve(&st, &format!("{p}@abcd")).unwrap_err(),
        E_BAD_INPUT,
        LENGTH,
        LENGTH_FIX,
    );
}

/// r619: the grammar's exact refusals: 11 and 65 digits, any case, an id that is not one local
/// block id, an explicit scope, no match, and two distinct full hashes sharing the prefix.
#[test]
fn r619_prefix_grammar_ambiguity_and_scope_have_exact_errors() {
    let (_d, mut r) = project();
    let (doc, _, p) = landed(&mut r);
    let st = r.read();
    let h = pin_of(&st, &Scope::Canon, &p).to_string();
    for digits in [11, 65] {
        let text = if digits == 65 {
            format!("{h}0")
        } else {
            h[..digits].to_string()
        };
        refused(
            resolve(&st, &format!("{p}@{text}")).unwrap_err(),
            E_BAD_INPUT,
            LENGTH,
            LENGTH_FIX,
        );
    }
    for digits in [12, 64] {
        for text in [h[..digits].to_string(), h[..digits].to_ascii_uppercase()] {
            assert_eq!(found(&st, &format!("{p}@{text}")).block.id, p, "{text}");
        }
    }
    // paths, keys, foreign refs and section selectors are not one local block id
    let prefix = &h[..12];
    let repo = "07".repeat(16);
    for input in [
        format!("spec@{prefix}"),
        format!("spec/rules@{prefix}"),
        format!("ledger-key@{prefix}"),
        format!("core:{p}@{prefix}"),
        format!("{repo}:{p}@{prefix}"),
        format!("{doc}#rules@{prefix}"),
        format!("{doc}@{prefix}#rules"),
    ] {
        refused(
            resolve(&st, &input).unwrap_err(),
            E_BAD_INPUT,
            LOCAL,
            LOCAL_FIX,
        );
        let e = read_err(&st, &input, "b", &None, "yaml", None);
        refused(e, E_BAD_INPUT, LOCAL, LOCAL_FIX);
    }
    // any explicit scope is refused, canon too; the message names the parsed id and the
    // lower-case prefix, and the fix gives the grammar
    for scope in ["canon", "b", "tag:v1.0.0"] {
        let e = tool_reads::resolve_stored_content(
            &st,
            &format!("{p}@{}", h[..12].to_ascii_uppercase()),
            Some(scope),
        )
        .unwrap_err();
        refused(
            e,
            E_BAD_INPUT,
            &format!("{p}@{prefix} reads pinned content and cannot take scope"),
            &format!("drop the scope; {p}@<content hash> reads a pinned version"),
        );
    }
    // no match is not found, with no tag fallback
    let none = format!("{p}@000000000000");
    let not_found = |e: RdyError| {
        refused(
            e,
            E_NOT_FOUND,
            &format!("no stored content of {p} matches 000000000000"),
            "check the block id and content hash",
        )
    };
    not_found(resolve(&st, &none).unwrap_err());
    not_found(read_err(&st, &none, "b", &None, "compact", None));
    // a suffix that is not hex keeps the unknown-tag path
    assert!(resolve(&st, &format!("{p}@v9.9.9")).unwrap().is_none());
    let e = read_err(&st, &format!("{p}@v9.9.9"), "b", &None, "compact", None);
    assert_eq!(
        (e.code, e.message.as_str()),
        (E_NOT_FOUND, "no version v9.9.9")
    );
    drop(st);
    // two distinct full content hashes that share the prefix: an injected matcher gives every
    // version of p the same first six bytes, so no collision is searched for
    write(
        &mut r,
        "b",
        json!([{"op": "update", "id": p.to_string(), "body": "Second text."}]),
    );
    let st = r.read();
    let shared = |b: &Block, t: &Tracking| {
        let mut bytes = b.content_hash_with(t).0;
        bytes[..6].copy_from_slice(&[0xab; 6]);
        Hash(bytes)
    };
    let scan = ContentScan {
        content_hash: &shared,
        ..ContentScan::default()
    };
    let mut counts = ContentScanCounts::default();
    let e = tool_reads::resolve_stored_content_with(
        &st,
        &format!("{p}@abababababab"),
        None,
        &scan,
        &mut counts,
    )
    .unwrap_err();
    refused(
        e,
        E_BAD_INPUT,
        &format!("content hash abababababab matches more than one content hash of {p}"),
        "use the full content hash",
    );
    assert_eq!(counts.retained, 2);
    // the full injected hash names one of them
    let mut one = pin_of(&st, &Scope::View("b".into()), &p).0;
    one[..6].copy_from_slice(&[0xab; 6]);
    let sc = tool_reads::resolve_stored_content_with(
        &st,
        &format!("{p}@{}", Hash(one)),
        None,
        &scan,
        &mut ContentScanCounts::default(),
    )
    .unwrap()
    .unwrap();
    assert_eq!(sc.block.body, "Second text.");
    assert_eq!(sc.content_hash, Hash(one));
}

/// r619: the scan visits each stored BLOCK before the boundary once, charges its stored length
/// before it decodes it, refuses before it passes either bound, and keeps at most two matches.
#[test]
fn r619_scan_bounds_precede_decode() {
    assert_eq!(tool_reads::CONTENT_SCAN_MAX_OBJECTS, 100_000);
    assert_eq!(tool_reads::CONTENT_SCAN_MAX_BYTES, 67_108_864);
    let d = ContentScan::default();
    assert_eq!(
        (d.max_objects, d.max_bytes),
        (100_000, 67_108_864),
        "production uses the bounds"
    );
    let (_d, mut r) = project();
    let (_, _, p) = landed(&mut r);
    for body in ["Second text.", "Third text."] {
        write(
            &mut r,
            "b",
            json!([{"op": "update", "id": p.to_string(), "body": body}]),
        );
    }
    let st = r.read();
    let pin = format!("{p}@{}", short(&pin_of(&st, &Scope::Canon, &p)));
    let (n, total) = stored_blocks(&st);
    assert!(n >= 5, "{n}");
    let scan = |objects: usize,
                bytes: u64|
     -> (
        Result<Option<StoredContent>, RdyError>,
        ContentScanCounts,
        u64,
    ) {
        let mut counts = ContentScanCounts::default();
        let frames = st.reader().frames_read();
        let s = ContentScan {
            max_objects: objects,
            max_bytes: bytes,
            ..ContentScan::default()
        };
        let out = tool_reads::resolve_stored_content_with(&st, &pin, None, &s, &mut counts);
        (out, counts, st.reader().frames_read() - frames)
    };
    // the whole scan: every object once, every byte charged, one match kept
    let (out, c, frames) = scan(n, total);
    assert_eq!(out.unwrap().unwrap().block.body, "First text.");
    assert_eq!(
        (c.visited, c.bytes, c.decoded, c.retained),
        (n, total, n, 1)
    );
    assert_eq!(frames, n as u64, "one frame read for each decoded object");
    // one object too many: refused at the object past the bound, before it is charged or read
    let (out, c, frames) = scan(n - 1, total);
    refused(
        out.unwrap_err(),
        E_LIMIT,
        &format!("content-hash read exceeds {} block versions", n - 1),
        "read a tagged version instead",
    );
    assert_eq!((c.visited, c.decoded), (n, n - 1));
    assert_eq!(frames, (n - 1) as u64);
    // one byte too few: refused when the last charge would pass the bound, before its decode
    let (out, c, frames) = scan(n, total - 1);
    refused(
        out.unwrap_err(),
        E_LIMIT,
        &format!("content-hash read exceeds {} payload bytes", total - 1),
        "read a tagged version instead",
    );
    assert_eq!(c.decoded, c.visited - 1);
    assert!(c.bytes <= total - 1);
    assert_eq!(frames, c.decoded as u64);
    // no byte at all: nothing is decoded
    let (out, c, frames) = scan(n, 0);
    assert_eq!(out.unwrap_err().code, E_LIMIT);
    assert_eq!((c.visited, c.decoded, c.bytes, frames), (1, 0, 0, 0));
    // a larger bound is never above the production bound
    let (out, c, _) = scan(usize::MAX, u64::MAX);
    assert!(out.unwrap().is_some());
    assert_eq!(c.visited, n);
    // three versions matching one injected prefix: two are kept, never more
    let shared = |b: &Block, t: &Tracking| {
        let mut bytes = b.content_hash_with(t).0;
        bytes[..6].copy_from_slice(&[0xcd; 6]);
        Hash(bytes)
    };
    let mut counts = ContentScanCounts::default();
    let e = tool_reads::resolve_stored_content_with(
        &st,
        &format!("{p}@cdcdcdcdcdcd"),
        None,
        &ContentScan {
            content_hash: &shared,
            ..ContentScan::default()
        },
        &mut counts,
    )
    .unwrap_err();
    assert_eq!(e.code, E_BAD_INPUT, "{e}");
    assert_eq!(counts.retained, 2);
    assert_eq!(counts.visited, n);
}

/// r619: a pinned stub reads as the stub (its recorded content hash, never the removed text),
/// and a retained read never sees a version appended after its boundary.
#[test]
fn r619_redaction_and_read_snapshot_hold() {
    // the retained read
    let (_d, mut r) = project();
    let (_, _, p) = landed(&mut r);
    let held = r.read();
    let first = pin_of(&held, &Scope::Canon, &p);
    let first_version = held.block(&Scope::Canon, &p).unwrap().version_hash();
    // after the held read: an equal-content version at a new order key, and new content
    let mut moved = held.block(&Scope::Canon, &p).unwrap();
    moved.order = format!("{}z", moved.order);
    let moved_version = put_blocks(&mut r, &[moved])[0];
    write(
        &mut r,
        "b",
        json!([{"op": "update", "id": p.to_string(), "body": "Later text."}]),
    );
    let now = r.read();
    let later = pin_of(&now, &Scope::View("b".into()), &p);
    let pin = format!("{p}@{}", short(&first));
    assert_eq!(found(&held, &pin).object_hash, first_version);
    assert_eq!(found(&now, &pin).object_hash, moved_version);
    let later_pin = format!("{p}@{}", short(&later));
    assert_eq!(resolve(&held, &later_pin).unwrap_err().code, E_NOT_FOUND);
    assert_eq!(found(&now, &later_pin).block.body, "Later text.");
    drop((held, now, r));

    // the stub
    let dir = tempfile::tempdir().unwrap();
    let mut r = Rdy::init(dir.path(), "rdy-standard").unwrap();
    let w = write(
        &mut r,
        "a",
        json!([
            {"op": "create", "type": "doc", "id": "$d", "fields": {"name": "spec", "title": "Spec", "doc_type": "page"}},
            {"op": "create", "type": "prose", "id": "$p", "parent": "$d", "body": "CANARY secret words."}
        ]),
    );
    land(&mut r, "a");
    let p = bid(&w.created["$p"]);
    let st = r.read();
    let content = pin_of(&st, &Scope::Canon, &p);
    let version = st.block(&Scope::Canon, &p).unwrap().version_hash();
    drop(st);
    r.close().unwrap();
    let fixture = redaction_fixture::authorized_batch_fixture(
        &dir.path().join(".rdy/store"),
        &[redaction_fixture::RequestSpec::new(
            "rdx",
            vec![RedactTarget::Version {
                id: p.clone(),
                version,
            }],
        )
        .at(50)],
        &redaction_fixture::FixtureOptions::approved(redaction_fixture::Proof::local_human()),
    );
    let request = fixture.requests[0].request;
    let r = Rdy::open(dir.path()).unwrap();
    let st = r.read();
    let pin = format!("{p}@{}", short(&content));
    let sc = found(&st, &pin);
    assert!(sc.block.is_redacted());
    assert_eq!(sc.block.redaction(), Some(request));
    assert_eq!(sc.block.body, CONTENT_REMOVED);
    assert_eq!((sc.content_hash, sc.object_hash), (content, version));
    for format in ["compact", "markdown", "yaml"] {
        let e = entries(&st, &pin, format, None);
        assert_eq!(e.len(), 1, "{format}: {e:?}");
        assert!(!e[0].contains("CANARY"), "{format}: {e:?}");
    }
    let md = entries(&st, &pin, "markdown", None);
    assert!(
        md[0].starts_with(&format!("`{p}` {CONTENT_REMOVED}")),
        "{md:?}"
    );
    assert!(md[0].contains(&request.to_string()), "{md:?}");
    let show = tool_reads::stored_content_show(&sc);
    assert_eq!(show["redaction"], json!({"id": request.to_string()}));
    assert!(!show.to_string().contains("CANARY"), "{show}");
}

// test-hygiene: allow port the fetch target records this URL; nothing connects to it
const URL: &str = "https://127.0.0.1:9/r/demo";

fn qa_sync_fixture(name: &str) -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../rdy-qa/fixtures/sync")
        .join(name)
}

/// A project at `root` that took the frozen canon state and whose history is still arriving.
fn partial_project(root: &std::path::Path) {
    use rdy_store::object_refs::ObjectKey;
    let e: Value = serde_json::from_slice(
        &std::fs::read(qa_sync_fixture("sync5-canon-state.expect.json")).unwrap(),
    )
    .unwrap();
    let repo = e["source"]["repo_id"].as_str().unwrap();
    let mut id = [0u8; 16];
    for (i, b) in id.iter_mut().enumerate() {
        *b = u8::from_str_radix(&repo[2 * i..2 * i + 2], 16).unwrap();
    }
    let repo = RepoId(id);
    let frontier: Hash = e["source"]["root"]["hash"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let h: Value = serde_json::from_slice(
        &std::fs::read(qa_sync_fixture("sync4-canon-history.expect.json")).unwrap(),
    )
    .unwrap();
    let keys: Vec<ObjectKey> = h["stream"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| ObjectKey {
            kind: k["kind"].as_u64().unwrap() as u8,
            hash: k["hash"].as_str().unwrap().parse().unwrap(),
        })
        .collect();
    Rdy::init(root, "rdy-standard").unwrap().close().unwrap();
    let store = root.join(".rdy").join(rdy_store::layout::STORE_DIR);
    std::fs::remove_dir_all(&store).unwrap();
    let mut s = rdy_store::Store::create_fork_project(&store, repo).unwrap();
    let history = rdy_store::sync_state::SyncHistory {
        repo_id: repo,
        url: URL.into(),
        frontier,
        complete: false,
        records: keys.len() as u64,
    };
    let target = rdy_store::take_batch::FetchTarget {
        remote: "origin".into(),
        url: URL.into(),
        purpose: rdy_store::sync_stream::StreamPurpose::CanonState,
        root: frontier,
        view: None,
    };
    let file = std::fs::File::open(qa_sync_fixture("sync5-canon-state.bin")).unwrap();
    s.take_canon_state::<std::convert::Infallible>(&[file], &target, &history, |_, _| Ok(()))
        .unwrap();
    s.close().unwrap();
    let path = partial_history::key_file(root, "origin");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let value = partial_history::HistoryKeys {
        repo_id: repo,
        frontier,
        keys,
    };
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
}

/// r619: an absent older match cannot be ruled out while history is still arriving, so the scan
/// refuses with the existing E_HISTORY_PENDING before it reads; grammar refusals come first.
#[test]
fn r619_partial_history_refuses_complete_lookup() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().join("p");
    std::fs::create_dir(&root).unwrap();
    partial_project(&root);
    let r = Rdy::open(&root).unwrap();
    let st = r.read();
    let block = "d-JQKR9";
    let h = pin_of(&st, &Scope::Canon, &bid(block));
    let pending = |e: RdyError| {
        refused(
            e,
            E_HISTORY_PENDING,
            "the project's history is still arriving (4 of 19 records)",
            "wait for the clone to finish, or run rdy pull to resume it",
        )
    };
    let pin = format!("{block}@{}", short(&h));
    let mut counts = ContentScanCounts::default();
    pending(
        tool_reads::resolve_stored_content_with(
            &st,
            &pin,
            None,
            &ContentScan::default(),
            &mut counts,
        )
        .unwrap_err(),
    );
    assert_eq!(counts, ContentScanCounts::default(), "nothing was visited");
    pending(read_err(&st, &pin, "b", &None, "yaml", None));
    // the grammar refuses first, and a tag pin keeps its own path
    refused(
        resolve(&st, &format!("{block}@abc")).unwrap_err(),
        E_BAD_INPUT,
        LENGTH,
        LENGTH_FIX,
    );
    assert!(resolve(&st, &format!("{block}@v9.9.9")).unwrap().is_none());
}
