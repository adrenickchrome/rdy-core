//! The fixed MCP tool sets (D-PJE1F): parsing, membership counts, and the `mcp.tools` key.

use rdy_engine::config_levels::{self, Level};
use rdy_engine::kungfu;
use rdy_engine::mcp_tools::{self, ToolSet};

fn names(set: &ToolSet) -> Vec<&'static str> {
    kungfu::TOOLS
        .iter()
        .filter(|p| set.lists(p.tool))
        .map(|p| p.tool)
        .collect()
}

#[test]
fn r6203_sets_have_the_expected_counts() {
    assert_eq!(names(&ToolSet::parse("full").unwrap()).len(), 65);
    assert_eq!(names(&ToolSet::parse("core").unwrap()).len(), 31);
    assert_eq!(names(&ToolSet::parse("read").unwrap()).len(), 21);
    // publish owns 13 tools; bootstrap 11 and the two exempt tools are always listed
    let custom = ToolSet::parse("rdy:publish").unwrap();
    assert_eq!(names(&custom).len(), 13 + 11 + 2);
    for always in ["rdy_session", "rdy_instructions", "rdy_brief"] {
        assert!(custom.lists(always), "{always}");
    }
    assert!(!custom.lists("rdy_write"));
    assert!(!custom.lists("rdy_nonexistent"));
    // names come in the table's name order
    let full = names(&ToolSet::parse("full").unwrap());
    assert!(full.windows(2).all(|w| w[0] < w[1]));
}

#[test]
fn r6203_custom_sets_are_trimmed_deduplicated_and_sorted() {
    let set = ToolSet::parse(" rdy:write , rdy:read,rdy:write").unwrap();
    assert_eq!(set.text(), "rdy:read,rdy:write");
    // the three owners that own no tool still parse
    let none = ToolSet::parse("rdy:as-built,rdy:diagrams,rdy:troubleshoot").unwrap();
    assert_eq!(names(&none).len(), 11 + 2);
    assert!(ToolSet::parse("rdy:bootstrap").is_ok());
}

#[test]
fn r6203_startup_input_is_bounded() {
    let fix = "use full, core, read, or comma-separated rdy: ruleset ids";
    for bad in [
        "",
        "rdy",
        "write",
        "rdy:nope",
        "full,rdy:write",
        "rdy:write,",
        "FULL",
        "core,read",
    ] {
        let e = ToolSet::parse(bad).unwrap_err();
        assert_eq!(e.code, "E_BAD_INPUT", "{bad:?}");
        assert!(e.message.starts_with("unknown MCP tool set "), "{bad:?}");
        assert_eq!(e.fix, fix);
    }
    let e = ToolSet::parse(&"a".repeat(1025)).unwrap_err();
    assert_eq!(e.message, "MCP tool set exceeds 1024 bytes");
    assert_eq!(e.fix, fix);
    let e = ToolSet::parse(&vec!["rdy:write"; 13].join(",")).unwrap_err();
    assert_eq!(e.message, "MCP tool set exceeds 12 ruleset ids");
    // an echoed value is bounded
    let e = ToolSet::parse(&"é".repeat(500)).unwrap_err();
    assert!(e.message.len() < 400, "{}", e.message.len());
    assert!(ToolSet::parse(&vec!["rdy:write"; 12].join(",")).is_ok());
}

fn project_with(
    local: &str,
    user: Option<&str>,
) -> (tempfile::TempDir, Option<std::path::PathBuf>) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".rdy")).unwrap();
    std::fs::write(dir.path().join(".rdy.yaml"), "pack: p\n").unwrap();
    std::fs::write(dir.path().join(".rdy/local.yaml"), local).unwrap();
    let user_file = user.map(|u| {
        let f = dir.path().join("user.yaml");
        std::fs::write(&f, u).unwrap();
        f
    });
    (dir, user_file)
}

#[test]
fn r6203_config_levels_default_and_warnings() {
    // default
    let (d, u) = project_with("", None);
    assert!(mcp_tools::configured_from(Some(d.path()), u.as_deref()).is_full());
    // local wins over user
    let (d, u) = project_with("mcp:\n  tools: core\n", Some("mcp:\n  tools: read\n"));
    assert_eq!(
        mcp_tools::configured_from(Some(d.path()), u.as_deref()).text(),
        "core"
    );
    // user alone
    let (d, u) = project_with("", Some("mcp:\n  tools: read\n"));
    assert_eq!(
        mcp_tools::configured_from(Some(d.path()), u.as_deref()).text(),
        "read"
    );
    // no project: the user config
    assert_eq!(
        mcp_tools::configured_from(None, u.as_deref()).text(),
        "read"
    );
    // a bad value and a bad type warn and read as full, at the level that holds them
    for bad in [
        "mcp:\n  tools: nope\n",
        "mcp:\n  tools: 5\n",
        "mcp:\n  tools: [core]\n",
    ] {
        let (d, u) = project_with(bad, Some("mcp:\n  tools: read\n"));
        let e = config_levels::effective(d.path(), u.as_deref()).unwrap();
        let w: Vec<_> = e
            .warnings
            .iter()
            .filter(|w| w.message == "mcp.tools is invalid; using full")
            .collect();
        assert_eq!(w.len(), 1, "{bad:?}");
        assert_eq!(w[0].code, "W_CONFIG_UNKNOWN");
        assert_eq!(
            w[0].fix,
            "use full, core, read, or comma-separated rdy: ruleset ids"
        );
        assert!(mcp_tools::configured_from(Some(d.path()), u.as_deref()).is_full());
    }
    // the project file is the wrong level: a warning, and full
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join(".rdy")).unwrap();
    std::fs::write(
        dir.path().join(".rdy.yaml"),
        "pack: p\nmcp:\n  tools: core\n",
    )
    .unwrap();
    let e = config_levels::effective(dir.path(), None).unwrap();
    assert!(
        e.warnings
            .iter()
            .any(|w| w.code == "W_CONFIG_UNKNOWN" && w.message.contains("mcp.tools"))
    );
    assert!(mcp_tools::configured_from(Some(dir.path()), None).is_full());
    let _ = Level::User;
}
