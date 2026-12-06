//! The project config (`.rdy.yaml`) as rdy reads it.

use crate::config_levels;
use crate::config_levels::ProjectFile;
use crate::{E_CONFIG, RdyError};
use std::net::Ipv4Addr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct Config {
    pub(crate) pack: String,
    /// The project's name as a reader of its site sees it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    /// One sentence about the project, shown on the site's home page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    /// How proposals are reviewed (FW-HB1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reviews: Option<ReviewsConfig>,
    /// How views are listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) views: Option<ViewsConfig>,
    /// Where decisions are recorded (FW-PR2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) decisions: Option<DecisionsConfig>,
    #[serde(default, skip_serializing_if = "ServeSection::is_empty")]
    pub(crate) serve: ServeSection,
    /// The static site's settings (D-94BT2): a project setting, read by a full publish.
    #[serde(default, skip_serializing_if = "SiteConfig::is_default")]
    pub(crate) site: SiteConfig,
    /// The coverage the corpus aims at (FW-CO4a).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) coverage: Option<CoverageConfig>,
    /// When an agent proposes (FW-PC1).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) propose: Option<ProposeConfig>,
}

/// The `propose:` section. Both keys are defaulted, so a section that holds only a misspelt key
/// opens with its warning (config typos warn).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ProposeConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cadence: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changes: Option<u32>,
}

/// When an agent proposes (`propose.cadence`, FW-PC1, D-0GGW9). It never blocks a write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProposeCadence {
    /// At a natural break, such as the end of a task or an iteration: the default.
    #[default]
    Break,
    /// After each task.
    Task,
    /// After `propose.changes` changes in the view; write replies then say `propose_due`.
    Changes,
    /// Only when the person asks.
    Asked,
}

impl ProposeCadence {
    /// The word the config and `rdy_session` use.
    pub fn as_str(self) -> &'static str {
        match self {
            ProposeCadence::Break => "break",
            ProposeCadence::Task => "task",
            ProposeCadence::Changes => "changes",
            ProposeCadence::Asked => "asked",
        }
    }

    /// The cadence a config word names; `None` for any other word.
    fn parse(word: &str) -> Option<ProposeCadence> {
        [
            ProposeCadence::Break,
            ProposeCadence::Task,
            ProposeCadence::Changes,
            ProposeCadence::Asked,
        ]
        .into_iter()
        .find(|c| c.as_str() == word)
    }
}

/// `propose.changes` when the config does not set it (a value outside 1 to 1000 is dropped with a
/// warning, so it gives this too).
pub const DEFAULT_PROPOSE_CHANGES: u32 = 10;

/// The `coverage:` section of `.rdy.yaml`. Defaulted, so a section that holds only a misspelt
/// key opens with its warning (config typos warn).
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct CoverageConfig {
    #[serde(default = "default_coverage_target")]
    target: u32,
    /// `coverage.gate` (D-ZWP7Q): `off` or `no_lower`. A word outside the list never gets here:
    /// the levels drop it with a warning.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    gate: Option<String>,
}

/// What the coverage gate does (`coverage.gate`, D-ZWP7Q): `off` (the default) leaves coverage
/// out of acceptance; `no_lower` refuses a version that lowers the gate score of a page it
/// touches, or of the corpus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CoverageGate {
    /// No gate: the default.
    #[default]
    Off,
    /// A version may not lower the gate score of a page or of the corpus.
    NoLower,
}

impl CoverageGate {
    /// The word the config uses.
    pub fn as_str(self) -> &'static str {
        match self {
            CoverageGate::Off => "off",
            CoverageGate::NoLower => "no_lower",
        }
    }

    /// The gate a config word names; `None` for any other word.
    fn parse(word: &str) -> Option<CoverageGate> {
        [CoverageGate::Off, CoverageGate::NoLower]
            .into_iter()
            .find(|g| g.as_str() == word)
    }
}

/// `coverage.target` when the config does not set it (a value outside 0 to 100 is dropped with a
/// warning, so it gives this too).
pub const DEFAULT_COVERAGE_TARGET: u32 = 80;

fn default_coverage_target() -> u32 {
    DEFAULT_COVERAGE_TARGET
}

/// The `site:` section of `.rdy.yaml`. `config_levels` checks the form of `base_path` and sets
/// `/` for a value outside it, so a section built from the effective settings holds a valid path.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct SiteConfig {
    /// The path every link and asset of the static site starts at (`site.base_path`).
    pub(crate) base_path: String,
}

impl Default for SiteConfig {
    fn default() -> Self {
        SiteConfig {
            base_path: "/".to_string(),
        }
    }
}

impl SiteConfig {
    fn is_default(&self) -> bool {
        self.base_path == "/"
    }
}

/// The `serve:` section of `.rdy.yaml`, in seconds.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ServeSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    start_timeout: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idle_timeout: Option<u64>,
    /// A whole number; `resolve` keeps one in 1024 to 65535.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site_port: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site_lan: Option<bool>,
    /// A string; `resolve` keeps a private IPv4 address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    site_lan_address: Option<String>,
    /// The user or local config only; `config_levels` ignores a project value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ui: Option<bool>,
    /// The user or local config only; `config_levels` ignores a project value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    mcp_http: Option<bool>,
}

impl ServeSection {
    fn is_empty(&self) -> bool {
        self.start_timeout.is_none()
            && self.idle_timeout.is_none()
            && self.site_port.is_none()
            && self.site_lan.is_none()
            && self.site_lan_address.is_none()
            && self.ui.is_none()
            && self.mcp_http.is_none()
    }

    pub(crate) fn resolve(&self) -> ServeConfig {
        ServeConfig {
            start_timeout: self
                .start_timeout
                .map_or(ServeConfig::DEFAULT.start_timeout, Duration::from_secs),
            idle_timeout: self
                .idle_timeout
                .map_or(ServeConfig::DEFAULT.idle_timeout, Duration::from_secs),
            site_port: self
                .site_port
                .and_then(|p| u16::try_from(p).ok())
                .filter(|p| *p >= 1024),
            site_lan: self.site_lan.unwrap_or(false),
            site_lan_address: self
                .site_lan_address
                .as_deref()
                .and_then(|a| a.parse::<Ipv4Addr>().ok())
                .filter(Ipv4Addr::is_private),
            ui: self.ui.unwrap_or(ServeConfig::DEFAULT.ui),
            mcp_http: self.mcp_http.unwrap_or(ServeConfig::DEFAULT.mcp_http),
        }
    }
}

/// How long a client waits for a daemon to start and how long an idle daemon stays up, and where
/// the live site listens. A site value the daemon cannot use reads as unset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServeConfig {
    pub start_timeout: Duration,
    pub idle_timeout: Duration,
    /// `serve.site_port`: a port from 1024 to 65535 that the site must use, else derived.
    pub site_port: Option<u16>,
    /// `serve.site_lan`: also listen on a private LAN address.
    pub site_lan: bool,
    /// `serve.site_lan_address`: the private IPv4 address to use while `site_lan` is true.
    pub site_lan_address: Option<Ipv4Addr>,
    /// Enable the local approval pages.
    ///
    /// Default: true. User and local config only.
    pub ui: bool,
    /// Enable MCP over HTTP on the local site listener.
    ///
    /// Default: false. User and local config only. Inert until the transport exists.
    pub mcp_http: bool,
}

impl ServeConfig {
    pub const DEFAULT: ServeConfig = ServeConfig {
        start_timeout: Duration::from_secs(30),
        idle_timeout: Duration::from_secs(600),
        site_port: None,
        site_lan: false,
        site_lan_address: None,
        ui: true,
        mcp_http: false,
    };
}

/// The project's `serve:` settings, read without opening the store. A missing file, a missing
/// section or an unreadable value gives the default for what is missing and never an error: a
/// client must be able to start a daemon on a project whose config is broken, and the daemon
/// then reports the config error.
pub fn serve_config(project: &Path) -> ServeConfig {
    serve_of(
        config_levels::effective_lenient(project, config_levels::user_file_from_env().as_deref())
            .merged,
    )
}

/// [`serve_config`] over `config`, the read of the project's `.rdy.yaml` the caller made.
pub fn serve_config_from(project: &Path, config: &ProjectFile) -> ServeConfig {
    serve_config_snapshot(&config_levels::ConfigSnapshot::with_project_file(
        project,
        config_levels::user_file_from_env().as_deref(),
        config,
    ))
}

/// [`serve_config`] over `snapshot`, one read of each settings file.
pub fn serve_config_snapshot(snapshot: &config_levels::ConfigSnapshot) -> ServeConfig {
    serve_of(config_levels::effective_lenient_snapshot(snapshot).merged)
}

fn serve_of(merged: serde_yaml_ng::Mapping) -> ServeConfig {
    let section = merged.get("serve");
    let value = |key: &str| section.and_then(|s| s.get(key));
    let secs = |key: &str| value(key).and_then(serde_yaml_ng::Value::as_u64);
    ServeSection {
        start_timeout: secs("start_timeout"),
        idle_timeout: secs("idle_timeout"),
        site_port: value("site_port").and_then(serde_yaml_ng::Value::as_i64),
        site_lan: value("site_lan").and_then(serde_yaml_ng::Value::as_bool),
        site_lan_address: value("site_lan_address")
            .and_then(serde_yaml_ng::Value::as_str)
            .map(str::to_string),
        ui: value("ui").and_then(serde_yaml_ng::Value::as_bool),
        mcp_http: value("mcp_http").and_then(serde_yaml_ng::Value::as_bool),
    }
    .resolve()
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ViewsConfig {
    /// Days without a write after which `rdy view ls` flags an open view as idle. Defaulted, so a
    /// `views:` section that holds only a misspelt key opens with its warning (config typos warn).
    #[serde(default = "default_idle_days")]
    idle_days: u32,
}

fn default_idle_days() -> u32 {
    DEFAULT_IDLE_DAYS
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct DecisionsConfig {
    /// The doc (path, key or id) a decision given no parent is recorded in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    home: Option<String>,
}

/// `reviews.lease_ttl` when the config does not set it, in minutes.
pub const DEFAULT_LEASE_TTL_MINUTES: u32 = 10;

/// `views.idle_days` when the config does not set it.
const DEFAULT_IDLE_DAYS: u32 = 14;

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub(crate) struct ReviewsConfig {
    /// A proposal lands only on the canon head it was proposed on.
    #[serde(default)]
    require_up_to_date: bool,
    /// Minutes a claimed review request stays leased (plan M2e1); 0 means no lease.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lease_ttl: Option<u32>,
}

impl Config {
    pub(crate) fn require_up_to_date(&self) -> bool {
        self.reviews.as_ref().is_some_and(|r| r.require_up_to_date)
    }

    /// `reviews.lease_ttl`: the minutes a claimed review request stays leased (0 means no lease).
    // read by the review queue (plan M2e1, a later task)
    #[allow(dead_code)]
    pub(crate) fn lease_ttl_minutes(&self) -> u32 {
        self.reviews
            .as_ref()
            .and_then(|r| r.lease_ttl)
            .unwrap_or(DEFAULT_LEASE_TTL_MINUTES)
    }

    /// `coverage.target`: the coverage, in percent, at which onboarding is done.
    pub(crate) fn coverage_target(&self) -> u32 {
        self.coverage
            .as_ref()
            .map_or(DEFAULT_COVERAGE_TARGET, |c| c.target)
    }

    /// `coverage.gate`; `off` when unset (an unknown word never gets here: the levels drop it
    /// with a warning).
    pub(crate) fn coverage_gate(&self) -> CoverageGate {
        self.coverage
            .as_ref()
            .and_then(|c| c.gate.as_deref())
            .and_then(CoverageGate::parse)
            .unwrap_or_default()
    }

    /// `propose.cadence`; `break` when unset (an unknown word never gets here: the levels drop it
    /// with a warning).
    pub(crate) fn propose_cadence(&self) -> ProposeCadence {
        self.propose
            .as_ref()
            .and_then(|p| p.cadence.as_deref())
            .and_then(ProposeCadence::parse)
            .unwrap_or_default()
    }

    /// `propose.changes`: the changes that make a proposal due under cadence `changes`.
    pub(crate) fn propose_changes(&self) -> u32 {
        self.propose
            .as_ref()
            .and_then(|p| p.changes)
            .filter(|n| (1..=1000).contains(n))
            .unwrap_or(DEFAULT_PROPOSE_CHANGES)
    }

    pub(crate) fn idle_days(&self) -> u32 {
        self.views
            .as_ref()
            .map_or(DEFAULT_IDLE_DAYS, |v| v.idle_days)
    }

    /// `decisions.home`, trimmed; an empty text counts as unset.
    pub(crate) fn decisions_home(&self) -> Option<Arc<str>> {
        self.decisions
            .as_ref()
            .and_then(|d| d.home.as_deref())
            .map(str::trim)
            .filter(|h| !h.is_empty())
            .map(Arc::from)
    }
}

pub(crate) fn read_config(root: &Path) -> Result<Config, RdyError> {
    let effective = config_levels::effective(root, config_levels::user_file_from_env().as_deref())?;
    config_of(effective)
}

/// [`read_config`] over the files of `snapshot`, one read of each, found them.
pub(crate) fn read_config_snapshot(
    snapshot: &config_levels::ConfigSnapshot,
) -> Result<Config, RdyError> {
    config_of(config_levels::effective_snapshot(snapshot)?)
}

/// The config from the bytes `read_sources` read (the project and local files; the user config
/// is read from the environment), so what is loaded is what the fingerprint hashed.
pub(crate) fn parse_config(
    root: &Path,
    config: &[u8],
    local: Option<&[u8]>,
) -> Result<Config, RdyError> {
    let effective = config_levels::effective_from(
        root,
        config_levels::user_file_from_env().as_deref(),
        config_levels::GivenFiles {
            project: config,
            local,
        },
    )?;
    config_of(effective)
}

fn config_of(effective: config_levels::Effective) -> Result<Config, RdyError> {
    serde_yaml_ng::from_value(serde_yaml_ng::Value::Mapping(effective.merged)).map_err(|e| {
        RdyError::new(
            E_CONFIG,
            e.to_string(),
            format!("fix {}", config_levels::PROJECT_FILE),
        )
    })
}

/// The project's name and description as a site shows them, parsed once when a state is
/// published (a state is a snapshot). The name is the config's `name`, else the project
/// directory's name (`-` and `_` turned into spaces, the first letter upper-cased), else
/// `Design docs`; the description is the config's non-empty `description`.
pub(crate) fn site_identity(root: &Path, cfg: &Config) -> (Arc<str>, Option<Arc<str>>) {
    let named = cfg.name.as_deref().map(str::trim).filter(|n| !n.is_empty());
    let name = match named {
        Some(n) => n.to_string(),
        None => {
            let dir = root
                .file_name()
                .map(|n| n.to_string_lossy().replace(['-', '_'], " "))
                .map(|n| n.trim().to_string())
                .filter(|n| !n.is_empty());
            match dir {
                Some(d) => {
                    let mut chars = d.chars();
                    let first = chars.next().expect("non-empty").to_uppercase();
                    first.chain(chars).collect()
                }
                None => "Design docs".to_string(),
            }
        }
    };
    let description = cfg
        .description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(Arc::from);
    (Arc::from(name), description)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_levels::{ConfigSnapshot, effective_lenient};

    /// The serve settings from a snapshot are those the reader that reads the files itself gives,
    /// where the levels conflict, a file is missing and a file does not read.
    #[test]
    fn r6806_serve_config_snapshot_equals_the_previous_reader() {
        let cases: [(&str, [Option<&str>; 3]); 5] = [
            (
                "conflicting levels",
                [
                    Some("serve:\n  idle_timeout: 7\n  ui: false\n  site_lan: true\n"),
                    Some("serve:\n  idle_timeout: 5\n  site_port: 4000\n  start_timeout: 9\n"),
                    Some("serve:\n  idle_timeout: 9\n  mcp_http: true\n"),
                ],
            ),
            ("no files", [None, None, None]),
            (
                "local only",
                [None, None, Some("serve:\n  mcp_http: true\n")],
            ),
            (
                "files that do not read",
                [
                    Some("serve: [unclosed\n"),
                    Some("- a\n"),
                    Some("serve:\n  ui: nope\n"),
                ],
            ),
            (
                "values out of range",
                [
                    None,
                    Some("serve:\n  site_port: 12\n  site_lan_address: 8.8.8.8\n"),
                    Some("serve:\n  idle_timeout: 0\n"),
                ],
            ),
        ];
        for (what, [user, project, local]) in cases {
            let dir = tempfile::tempdir().unwrap();
            let home = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(dir.path().join(".rdy")).unwrap();
            let user_file = home.path().join("config.yaml");
            for (path, text) in [
                (user_file.clone(), user),
                (dir.path().join(".rdy.yaml"), project),
                (config_levels::local_path(dir.path()), local),
            ] {
                if let Some(t) = text {
                    std::fs::write(path, t).unwrap();
                }
            }
            let previous = serve_of(effective_lenient(dir.path(), Some(&user_file)).merged);
            let snapshot = ConfigSnapshot::read(dir.path(), Some(&user_file));
            assert_eq!(serve_config_snapshot(&snapshot), previous, "{what}");
        }
    }
}
