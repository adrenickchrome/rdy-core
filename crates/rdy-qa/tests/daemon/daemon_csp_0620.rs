//! r6212: the site's two Content-Security-Policy headers authorize the one fixed inline script
//! by its SHA-256 hash, and no other inline script. The page bytes are read from live responses
//! of the ordinary listener (a page and the not-found page) and of the approval pages.
use crate::daemon_approver_ui::Site;
use rdy_daemon::site::http::{CSP, UI_CSP};
use rdy_qa::daemon::Hosted;
use rdy_qa::golden::tiny;
use rdy_qa::http;
use rdy_qa::intake::PERSON;
use sha2::{Digest, Sha256};
use std::sync::Arc;

/// The fixed inline script, from the same file `rdy_render` embeds as its `INIT_JS`.
const INIT_JS: &str = include_str!("../../../rdy-render/theme/rdy-standard/js/init.js");

fn hash_source() -> String {
    let digest = Sha256::digest(INIT_JS.as_bytes());
    format!("'sha256-{}'", base64_padded(&digest))
}

/// Standard padded base64 (RFC 4648), written here: the suite has no base64 dependency.
fn base64_padded(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        for i in 0..4 {
            if i <= c.len() {
                out.push(A[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The one `Content-Security-Policy` value of a response.
fn policy(r: &http::Response) -> String {
    let all: Vec<&str> = r
        .head
        .split("\r\n")
        .filter_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.eq_ignore_ascii_case("content-security-policy")
                .then(|| v.trim())
        })
        .collect();
    assert_eq!(all.len(), 1, "one CSP header: {}", r.head);
    all[0].to_string()
}

/// The text of every inline `<script>` (one with no `src`) of `page`.
fn inline_scripts(page: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut rest = page;
    while let Some(at) = rest.find("<script") {
        let after = &rest[at..];
        let open_end = after.find('>').expect("a script tag ends");
        let tag = &after[..open_end];
        let content = &after[open_end + 1..];
        let close = content.find("</script>").expect("a script closes");
        if !tag.contains("src=") {
            found.push(content[..close].to_string());
        }
        rest = &content[close..];
    }
    found
}

fn assert_only_the_fixed_script(r: &http::Response, want: &str, what: &str) {
    assert_ne!(r.status, 0, "{what}: {}", r.transport);
    let page = String::from_utf8(r.body.clone()).unwrap();
    let scripts = inline_scripts(&page);
    assert!(
        !scripts.is_empty(),
        "{what}: the page holds the init script"
    );
    for s in &scripts {
        assert_eq!(s, INIT_JS, "{what}: an inline script that is not INIT_JS");
    }
    let p = policy(r);
    assert_eq!(p, want, "{what}");
    assert!(
        p.contains(&format!("script-src 'self' {};", hash_source())),
        "{what}: {p}"
    );
    assert!(!p.contains("script-src 'self' 'unsafe-inline'"), "{what}");
}

#[test]
fn r62012_pages_have_only_the_authorized_inline_script() {
    let (dir0, r0) = tiny();
    drop(r0);
    let h = Hosted::start_in(dir0);
    let info = Arc::clone(h.run.as_ref().unwrap().shared())
        .site_info
        .get()
        .cloned()
        .expect("the site info is set");
    let url = info.url.expect("the site listens");
    let page = http::get(&url);
    assert_eq!(page.status, 200, "{}", page.head);
    assert_only_the_fixed_script(&page, CSP, "page");
    let missing = http::get(&format!("{url}nosuch.html"));
    assert_eq!(missing.status, 404, "{}", missing.head);
    assert_only_the_fixed_script(&missing, CSP, "not found");

    let (dir, r) = tiny();
    drop(r);
    let s = Site::start(dir, &format!("actor: {PERSON}\n"));
    let pending = s.get("/~ui/");
    assert_eq!(pending.status, 200, "{}", pending.head);
    assert_only_the_fixed_script(&pending, UI_CSP, "approval page");
}

#[test]
fn r62012_ui_only_changes_form_action() {
    assert_eq!(
        CSP.replace("form-action 'none'", "form-action 'self'"),
        UI_CSP
    );
    assert!(CSP.ends_with("form-action 'none'"));
    assert!(UI_CSP.ends_with("form-action 'self'"));
    for p in [CSP, UI_CSP] {
        assert!(p.contains(&format!(
            "script-src 'self' {}; style-src 'self' 'unsafe-inline';",
            hash_source()
        )));
    }
}
