//! The fixed MCP tool sets (D-PJE1F, D-6XAC2): which tools `tools/list` shows. A set changes
//! discovery only. The server keeps its one router, so a call to a tool outside the set reaches
//! its normal guards and action. The owner of each tool comes from the kungfu table, so no second
//! membership table exists.

use crate::RdyError;
use crate::embedded_guide;
use crate::kungfu;
use serde_yaml_ng::Value;
use std::path::Path;

/// The config key, at the person levels.
pub const KEY: &str = "mcp.tools";
/// The longest set text, in bytes.
pub const MAX_SET_BYTES: usize = 1024;
/// The most ruleset ids a custom set holds.
pub const MAX_HANDLES: usize = 12;
/// The fix of every refusal and of the config warning.
pub const FIX: &str = "use full, core, read, or comma-separated rdy: ruleset ids";

/// The owners every set lists.
const BOOTSTRAP: &str = "rdy:bootstrap";
/// The owners `core` adds to the always-listed ones.
const CORE_OWNERS: [&str; 4] = [
    "rdy:after-write",
    "rdy:approvals",
    "rdy:parallel",
    "rdy:write",
];
const READ_OWNERS: [&str; 1] = ["rdy:read"];

#[derive(Clone, Debug, PartialEq, Eq)]
enum Members {
    All,
    /// The owner handles listed besides the bootstrap and the exempt tools, sorted.
    Owners(Vec<&'static str>),
}

/// One fixed tool set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSet {
    text: String,
    members: Members,
}

impl Default for ToolSet {
    fn default() -> Self {
        ToolSet::full()
    }
}

fn bad_input(message: String) -> RdyError {
    RdyError::new(crate::E_BAD_INPUT, message, FIX)
}

impl ToolSet {
    /// Every tool.
    pub fn full() -> ToolSet {
        ToolSet {
            text: "full".into(),
            members: Members::All,
        }
    }

    fn preset(text: &str, owners: &[&'static str]) -> ToolSet {
        ToolSet {
            text: text.into(),
            members: Members::Owners(owners.to_vec()),
        }
    }

    /// Reads a set: `full`, `core`, `read`, or 1 to 12 comma-separated compiled `rdy:` ruleset
    /// handles. ASCII spaces around an element are trimmed; handles are deduplicated and sorted.
    pub fn parse(value: &str) -> Result<ToolSet, RdyError> {
        if value.len() > MAX_SET_BYTES {
            return Err(bad_input(format!(
                "MCP tool set exceeds {MAX_SET_BYTES} bytes"
            )));
        }
        let parts: Vec<&str> = value.split(',').map(|p| p.trim_matches(' ')).collect();
        if parts.len() > MAX_HANDLES {
            return Err(bad_input(format!(
                "MCP tool set exceeds {MAX_HANDLES} ruleset ids"
            )));
        }
        let unknown = || {
            bad_input(format!(
                "unknown MCP tool set {}",
                crate::views::clip(value)
            ))
        };
        if let [one] = parts.as_slice() {
            match *one {
                "full" => return Ok(ToolSet::full()),
                "core" => return Ok(ToolSet::preset("core", &CORE_OWNERS)),
                "read" => return Ok(ToolSet::preset("read", &READ_OWNERS)),
                _ => {}
            }
        }
        let mut handles: Vec<&'static str> = Vec::with_capacity(parts.len());
        for part in parts {
            let name = part.strip_prefix("rdy:").ok_or_else(unknown)?;
            let set = embedded_guide::RULESETS
                .iter()
                .find(|s| s.name == name)
                .ok_or_else(unknown)?;
            // the handle text of the ruleset, as the kungfu table spells it
            let handle = handle_of(set.name);
            handles.push(handle);
        }
        handles.sort_unstable();
        handles.dedup();
        Ok(ToolSet {
            text: handles.join(","),
            members: Members::Owners(handles),
        })
    }

    /// The set's canonical text: what `parse` accepts and what a hello carries.
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Whether `tool` is listed. A name outside the kungfu table is not.
    pub fn lists(&self, tool: &str) -> bool {
        let Some(policy) = kungfu::policy(tool) else {
            return false;
        };
        match &self.members {
            Members::All => true,
            Members::Owners(owners) => match policy.ruleset {
                None => true,
                Some(h) => h == BOOTSTRAP || owners.contains(&h),
            },
        }
    }

    /// Whether this is the full set.
    pub fn is_full(&self) -> bool {
        self.members == Members::All
    }

    /// Whether the built-in ruleset `name` (no `rdy:` prefix) owns a tool this set leaves out.
    pub fn leaves_out_tools_of(&self, name: &str) -> bool {
        let handle = format!("rdy:{name}");
        kungfu::TOOLS
            .iter()
            .any(|p| p.ruleset == Some(handle.as_str()) && !self.lists(p.tool))
    }
}

/// The `'static` handle of the compiled ruleset `name`.
fn handle_of(name: &str) -> &'static str {
    const HANDLES: [&str; 12] = [
        "rdy:after-write",
        "rdy:approvals",
        "rdy:as-built",
        "rdy:bootstrap",
        "rdy:diagrams",
        "rdy:parallel",
        "rdy:project-ops",
        "rdy:publish",
        "rdy:read",
        "rdy:review",
        "rdy:troubleshoot",
        "rdy:write",
    ];
    HANDLES
        .iter()
        .copied()
        .find(|h| h.strip_prefix("rdy:") == Some(name))
        .unwrap_or("rdy:bootstrap")
}

/// The refusal message of a bad value of `mcp.tools`, as the warning states it.
pub fn invalid_warning_message() -> String {
    format!("{KEY} is invalid; using full")
}

/// The set the configs at `project` choose (user and local levels), or `full`. Never fails: a
/// bad value was a warning at the level that holds it and reads as `full` here.
pub fn configured(project: Option<&Path>) -> ToolSet {
    configured_from(
        project,
        crate::config_levels::user_file_from_env().as_deref(),
    )
}

/// [`configured`] with the user config at `user_file`.
pub fn configured_from(project: Option<&Path>, user_file: Option<&Path>) -> ToolSet {
    let merged = match project {
        Some(p) => crate::config_levels::effective_lenient(p, user_file).merged,
        None => crate::config_levels::user_only(user_file)
            .map(|e| e.merged)
            .unwrap_or_default(),
    };
    from_merged(merged.get("mcp").and_then(|m| m.get("tools")))
}

fn from_merged(value: Option<&Value>) -> ToolSet {
    value
        .and_then(Value::as_str)
        .and_then(|s| ToolSet::parse(s).ok())
        .unwrap_or_default()
}

/// Writes `set` as `mcp.tools` into the settings file `rel` below `home`, keeping every other
/// value. The file is read under its lock by the bounded settings parser, and replaced durably;
/// a link at the target is refused, never followed. A missing file is made.
pub fn write_setting(home: &Path, rel: &Path, set: &ToolSet) -> Result<(), RdyError> {
    use crate::config_edit::LockedConfig;
    let mut locked = LockedConfig::open(home, rel, false, crate::hub_types::MAX_CONFIG_BYTES)?;
    let mut map = crate::hub_config::parse_settings(locked.bytes())?;
    let mcp = map
        .entry(Value::String("mcp".into()))
        .or_insert_with(|| Value::Mapping(Default::default()));
    if mcp.is_null() {
        *mcp = Value::Mapping(Default::default());
    }
    let Value::Mapping(section) = mcp else {
        return Err(RdyError::new(
            crate::E_CONFIG,
            format!("mcp in {} is not a mapping", rel.display()),
            format!("fix mcp in {}, then run rdy setup again", rel.display()),
        ));
    };
    section.insert(
        Value::String("tools".into()),
        Value::String(set.text().into()),
    );
    let bytes = crate::hub_config::encode_settings(&map)?;
    locked.replace(&bytes)
}

/// [`write_setting`] into the user config file `user_file`: its home is the directory above the
/// directory that holds it, as the other user-config edits place it.
pub fn write_user_setting(user_file: &Path, set: &ToolSet) -> Result<(), RdyError> {
    let unavailable = || {
        RdyError::new(
            crate::E_IO,
            "no user config directory is available for mcp.tools",
            "run rdy setup --mcp-tools inside a project",
        )
    };
    let name = user_file.file_name().ok_or_else(unavailable)?;
    let dir = user_file.parent().ok_or_else(unavailable)?;
    let dir_name = dir.file_name().ok_or_else(unavailable)?;
    let home = dir
        .parent()
        .filter(|h| !h.as_os_str().is_empty())
        .ok_or_else(unavailable)?;
    write_setting(home, &Path::new(dir_name).join(name), set)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_match_the_compiled_rulesets() {
        for set in embedded_guide::RULESETS {
            assert_eq!(handle_of(set.name), format!("rdy:{}", set.name));
        }
        assert_eq!(embedded_guide::RULESETS.len(), 12);
    }
}
