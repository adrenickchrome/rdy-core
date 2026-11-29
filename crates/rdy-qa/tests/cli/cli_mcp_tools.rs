//! r6203: the CLI side of fixed MCP tool sets (D-PJE1F). `rdy mcp --tools` refuses a bad set
//! before anything connects, and conflicts with `--describe` and `--http-config`. `rdy setup
//! --mcp-tools` parses first, then writes `mcp.tools` into `.rdy/local.yaml` of the chosen
//! project (else the user config), keeping every other value, never through a link; bare setup
//! never touches the key.
use rdy_qa::daemon::short_tempdir;
use rdy_qa::fixtures::output_within;
use rdy_qa::instructions::World;
use serde_json::Value;
use std::path::Path;
use std::process::Output;
use std::time::Duration;

const FIX: &str = "use full, core, read, or comma-separated rdy: ruleset ids";

fn rdy_at(w: &World, cwd: &Path, args: &[&str]) -> Output {
    let mut cmd = rdy_qa::fixtures::rdy_command();
    cmd.args(args)
        .env_remove("RDY_ACTOR")
        .env_remove("RDY_RUN")
        .env_remove("RDY_NO_DAEMON")
        .envs(w.env())
        .current_dir(cwd);
    for name in w.removed_env() {
        cmd.env_remove(name);
    }
    output_within(&mut cmd, Duration::from_secs(120)).expect("rdy ran")
}

fn json_of(out: &Output) -> Value {
    let raw = if out.status.success() {
        &out.stdout
    } else {
        &out.stderr
    };
    let text = String::from_utf8_lossy(raw);
    serde_json::from_str(text.trim())
        .or_else(|_| serde_json::from_str(text.trim().lines().last().unwrap_or("")))
        .unwrap_or_else(|_| panic!("JSON in {text}"))
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

fn yaml(p: &Path) -> serde_yaml_ng::Value {
    serde_yaml_ng::from_str(&read(p)).unwrap()
}

#[test]
fn r6203_flag_config_and_setup_precedence() {
    let w = World::new();
    let pd = w.project();
    let root = pd.path();
    // the flag conflicts, refused before a server or a daemon starts
    let v = json_of(&rdy_at(
        &w,
        root,
        &[
            "--json",
            "mcp",
            "--describe",
            "rdy_write",
            "--tools",
            "core",
        ],
    ));
    assert_eq!(v["code"], "E_BAD_INPUT", "{v}");
    assert_eq!(
        v["message"], "--describe cannot be combined with --http-config or --tools",
        "{v}"
    );
    let out = rdy_at(
        &w,
        root,
        &["--json", "mcp", "--http-config", "--tools", "core"],
    );
    assert!(!out.status.success());
    let v = json_of(&out);
    assert_eq!(v["code"], "E_BAD_INPUT", "{v}");
    assert_eq!(v["message"], "--tools applies to a stdio server", "{v}");
    assert_eq!(
        v["fix"], "set mcp.tools, then restart the HTTP server",
        "{v}"
    );
    let out = rdy_at(&w, root, &["--json", "mcp", "--tools", "nope"]);
    assert!(!out.status.success());
    let v = json_of(&out);
    assert_eq!(v["code"], "E_BAD_INPUT", "{v}");
    assert_eq!(v["message"], "unknown MCP tool set nope", "{v}");
    assert_eq!(v["fix"], FIX, "{v}");
    assert!(!root.join(".rdy/run").exists(), "nothing started");

    // an invalid setup value refuses before any write
    let local = root.join(".rdy/local.yaml");
    let out = rdy_at(&w, root, &["--json", "setup", "--mcp-tools", "rdy:nope"]);
    assert!(!out.status.success());
    let v = json_of(&out);
    assert_eq!(v["code"], "E_BAD_INPUT", "{v}");
    assert!(!root.join("CLAUDE.md").exists() && !root.join("AGENTS.md").exists());
    assert!(!local.exists() || !read(&local).contains("tools"));

    // bare setup never creates the key
    let out = rdy_at(&w, root, &["--json", "setup"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!json_of(&out).as_object().unwrap().contains_key("mcp_tools"));
    assert!(!local.exists() || !read(&local).contains("tools"));

    // a project: local.yaml gets the key, and every other value stays
    std::fs::write(&local, "serve:\n  ui: false\nmcp:\n  other: 1\n").unwrap();
    let out = rdy_at(
        &w,
        root,
        &["--json", "setup", "--mcp-tools", " rdy:write , rdy:read"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert_eq!(v["mcp_tools"]["tools"], "rdy:read,rdy:write", "{v}");
    let cfg = yaml(&local);
    assert_eq!(cfg["mcp"]["tools"], "rdy:read,rdy:write");
    assert_eq!(cfg["mcp"]["other"], 1);
    assert_eq!(cfg["serve"]["ui"], false);
    // and the key now decides a listing: a later set replaces it
    assert!(
        rdy_at(&w, root, &["setup", "--mcp-tools", "core"])
            .status
            .success()
    );
    assert_eq!(yaml(&local)["mcp"]["tools"], "core");

    // outside a project: the user config
    let outside = short_tempdir();
    w.config("serve:\n  ui: true\n");
    let out = rdy_at(
        &w,
        outside.path(),
        &["--json", "setup", "--mcp-tools", "read"],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let user = w.config_dir().join("rdy/config.yaml");
    let cfg = yaml(&user);
    assert_eq!(cfg["mcp"]["tools"], "read");
    assert_eq!(cfg["actor"], "human:qa");
    assert_eq!(cfg["serve"]["ui"], true);
    assert!(!outside.path().join(".rdy").exists());
}

#[cfg(unix)]
#[test]
fn r6203_setup_never_follows_a_link() {
    let w = World::new();
    let pd = w.project();
    let root = pd.path();
    let target = short_tempdir();
    let t = target.path().join("shared.yaml");
    std::fs::write(&t, "serve:\n  ui: false\n").unwrap();
    let local = root.join(".rdy/local.yaml");
    let _ = std::fs::remove_file(&local);
    rdy_qa::platform::symlink(&t, &local).unwrap();
    let out = rdy_at(&w, root, &["--json", "setup", "--mcp-tools", "core"]);
    assert!(!out.status.success());
    let v = json_of(&out);
    assert!(v["code"].is_string(), "{v}");
    assert_eq!(read(&t), "serve:\n  ui: false\n", "the target is untouched");
}
