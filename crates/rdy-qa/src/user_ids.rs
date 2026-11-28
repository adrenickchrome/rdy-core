//! Text for people and agents never names rdy's own ids.
//!
//! The gate's "user-facing ids" step scans `crates/*/src/**/*.rs` except `crates/rdy-qa`, files
//! named `tests.rs` or ending `_tests.rs`, and each file's lines from its first `#[cfg(test)]`
//! line on. It skips `//` and `/* */` comments, so doc comments keep their ids. In every other
//! string literal (normal, byte and raw) it fails on a task id or a decision id, except the two
//! format examples in [`EXAMPLES`].

use regex::Regex;
use std::path::Path;

/// The two decision ids that are format examples, not references.
pub const EXAMPLES: &[&str] = &["D-W2HXR", "D-12345"];

/// Every problem under `root` (the workspace), in path then line order; empty when clean.
pub fn user_id_problems(root: &Path) -> Vec<String> {
    let (files, scan_problems) = crate::seams::rust_files(root);
    let id = Regex::new(r"\b(?:TASK-[0-9]+|D-[0-9A-Z]{5})\b").unwrap();
    let mut out: Vec<(String, usize, String)> = scan_problems;
    for (path, text) in &files {
        if !is_scanned(path) {
            continue;
        }
        let mut end = text.len();
        let mut at = 0;
        for line in text.split_inclusive('\n') {
            if line.trim_start().starts_with("#[cfg(test)]") {
                end = at;
                break;
            }
            at += line.len();
        }
        for (line, literal) in string_literals(&text[..end]) {
            for m in id.find_iter(&literal.text) {
                if EXAMPLES.contains(&m.as_str()) {
                    continue;
                }
                let n = line + literal.text[..m.start()].matches('\n').count();
                out.push((
                    path.clone(),
                    n,
                    format!(
                        "{path}:{n}: a user-facing string names rdy's own id {}; keep ids in \
                         comments, not in text for people or agents",
                        m.as_str()
                    ),
                ));
            }
        }
    }
    out.sort();
    out.into_iter().map(|(_, _, m)| m).collect()
}

/// Whether the file is product source under a crate other than `rdy-qa`.
fn is_scanned(path: &str) -> bool {
    let mut parts = path.split('/');
    if parts.next() != Some("crates") {
        return false;
    }
    let Some(krate) = parts.next() else {
        return false;
    };
    if krate == "rdy-qa" || parts.next() != Some("src") {
        return false;
    }
    let name = path.rsplit('/').next().unwrap_or(path);
    !(name == "tests.rs" || name.ends_with("_tests.rs"))
}

/// One string literal's content; an escape pair is two spaces so offsets and lines hold.
struct Literal {
    text: String,
}

/// Each string literal of Rust source with the line it starts on, skipping comments.
fn string_literals(src: &str) -> Vec<(usize, Literal)> {
    let c: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let (mut i, mut line) = (0, 1);
    let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch == '/' && c.get(i + 1) == Some(&'/') {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && c.get(i + 1) == Some(&'*') {
            let mut depth = 1;
            i += 2;
            while i < c.len() && depth > 0 {
                if c[i] == '/' && c.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if c[i] == '*' && c.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    if c[i] == '\n' {
                        line += 1;
                    }
                    i += 1;
                }
            }
        } else if (ch == 'r' || (ch == 'b' && c.get(i + 1) == Some(&'r')))
            && (i == 0 || !ident(c[i - 1]))
            && raw_start(&c, i).is_some()
        {
            let (hashes, body) = raw_start(&c, i).unwrap();
            let start_line = line;
            let mut j = body;
            let mut text = String::new();
            while j < c.len() {
                if c[j] == '"' && (0..hashes).all(|k| c.get(j + 1 + k) == Some(&'#')) {
                    break;
                }
                if c[j] == '\n' {
                    line += 1;
                }
                text.push(c[j]);
                j += 1;
            }
            out.push((start_line, Literal { text }));
            i = j + 1 + hashes;
        } else if ch == '"' {
            let start_line = line;
            let mut text = String::new();
            i += 1;
            while i < c.len() && c[i] != '"' {
                if c[i] == '\\' && i + 1 < c.len() {
                    text.push_str("  ");
                    if c[i + 1] == '\n' {
                        line += 1;
                        text.pop();
                        text.push('\n');
                    }
                    i += 2;
                    continue;
                }
                if c[i] == '\n' {
                    line += 1;
                }
                text.push(c[i]);
                i += 1;
            }
            out.push((start_line, Literal { text }));
            i += 1;
        } else if ch == '\'' {
            // A char literal is skipped whole; a lifetime has no closing quote.
            if c.get(i + 1) == Some(&'\\') {
                i += 2;
                while i < c.len() && c[i] != '\'' {
                    i += 1;
                }
                i += 1;
            } else if c.get(i + 2) == Some(&'\'') {
                i += 3;
            } else {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    out
}

/// For `r#*"` or `br#*"` at `i`: the hash count and the index of the first body character.
fn raw_start(c: &[char], i: usize) -> Option<(usize, usize)> {
    let mut j = i + if c[i] == 'b' { 2 } else { 1 };
    let mut hashes = 0;
    while c.get(j) == Some(&'#') {
        hashes += 1;
        j += 1;
    }
    (c.get(j) == Some(&'"')).then_some((hashes, j + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (path, text) in files {
            let p = d.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
        d
    }

    fn found(files: &[(&str, &str)]) -> Vec<String> {
        user_id_problems(tree(files).path())
    }

    #[test]
    fn r614_user_facing_ids_fail_the_gate() {
        let bad = "fn f() {}\nfn g() { let _ = \"see (D-ABCDE) now\"; }\n";
        assert_eq!(
            found(&[("crates/rdy-cli/src/a.rs", bad)]),
            vec![
                "crates/rdy-cli/src/a.rs:2: a user-facing string names rdy's own id D-ABCDE; \
                 keep ids in comments, not in text for people or agents"
                    .to_string()
            ]
        );
        let raw = "fn g() {\n    let _ = r#\"a\n TASK-12 b\"#;\n}\n";
        assert_eq!(
            found(&[("crates/rdy-mcp/src/b.rs", raw)]),
            vec![
                "crates/rdy-mcp/src/b.rs:3: a user-facing string names rdy's own id TASK-12; \
                 keep ids in comments, not in text for people or agents"
                    .to_string()
            ]
        );
        let clean = Vec::<String>::new();
        // A comment, a doc comment, a block comment, and the two format examples pass.
        let comments = "/// D-ABCDE is the id.\n// TASK-5\n/* D-ABCDE \"D-ABCDE\" */\n\
                        fn f() { let _ = \"like D-W2HXR or D-12345\"; let _ = 'a'; }\n";
        assert_eq!(found(&[("crates/rdy-cli/src/c.rs", comments)]), clean);
        // A tests.rs file, a _tests.rs file, a #[cfg(test)] tail and rdy-qa pass.
        assert_eq!(found(&[("crates/rdy-cli/src/tests.rs", bad)]), clean);
        assert_eq!(found(&[("crates/rdy-cli/src/x_tests.rs", bad)]), clean);
        assert_eq!(found(&[("crates/rdy-qa/src/q.rs", bad)]), clean);
        let tail = "fn f() {}\n#[cfg(test)]\nmod tests { fn g() { let _ = \"D-ABCDE\"; } }\n";
        assert_eq!(found(&[("crates/rdy-cli/src/d.rs", tail)]), clean);
    }

    #[test]
    fn r614_the_plan_tree_names_no_id_in_a_user_facing_string() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        assert_eq!(user_id_problems(&root), Vec::<String>::new());
    }
}
