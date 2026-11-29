//! The kungfu values (FW-MH.kungfu, D-Y18E1): one value for each ruleset that owns tools, and the
//! line that delivers it. The tool table says which ruleset owns each tool. `build.rs` checks the
//! table and the values, then compiles the table in, so nothing here reads a disk or a network.
//!
//! A value is the caller's session value of a ruleset (D-FPHWP, [`crate::kungfu_session`]): it
//! binds the caller, the ruleset's source rows and the project's secret, so no value is fixed in
//! the binary. The raw guide rows stay as they are, and [`Owner::delivered`] adds the line only
//! when a row is copied into a reply.
use crate::embedded_guide;
use std::sync::OnceLock;

#[allow(dead_code)]
#[path = "../build/kungfu.rs"]
mod derive;

pub use derive::{Response, VALUE_BYTES};

/// One tool's row of the table. A `None` ruleset means the tool is exempt: no check and no count.
#[derive(Debug, PartialEq, Eq)]
pub struct Policy {
    pub tool: &'static str,
    /// The owner's load handle, such as `rdy:write`.
    pub ruleset: Option<&'static str>,
    pub response: Response,
}

include!(concat!(env!("OUT_DIR"), "/kungfu_table.rs"));

/// The row of `tool`. The table is in tool-name order.
pub fn policy(tool: &str) -> Option<&'static Policy> {
    TOOLS
        .binary_search_by(|p| p.tool.cmp(tool))
        .ok()
        .map(|i| &TOOLS[i])
}

/// A ruleset that owns tools: its name and its tools. Its value is the caller's session value
/// ([`crate::kungfu_session`]); no value is fixed here (D-FPHWP).
#[derive(Debug, PartialEq, Eq)]
pub struct Owner {
    /// The ruleset's name, with no `rdy:` prefix.
    pub name: &'static str,
    /// The tools it owns, in ascending order.
    pub tools: Vec<&'static str>,
}

/// A value of the right length, for sizing a line before its value is known.
const SIZING_VALUE: &str = "kf-00000000";

impl Owner {
    /// The line that carries `value`, as the base wrote it for a value: it ends with LF.
    pub fn line(&self, value: &str) -> String {
        derive::suffix_of(value, &self.tools)
    }

    /// `text`, this owner's final source row, as a reply delivers it with `value`.
    pub fn delivered(&self, text: &str, value: &str) -> String {
        derive::delivered(text, &self.line(value))
    }

    /// The bytes [`Owner::delivered`] adds to `text`. Every value has [`VALUE_BYTES`] bytes, so
    /// the count holds for any value.
    pub fn added_bytes(&self, text: &str) -> u64 {
        derive::added_bytes(text, &self.line(SIZING_VALUE)) as u64
    }
}

/// The line a stored ruleset's final row carries with its session value (D-FPHWP). It ends with
/// LF.
pub fn stored_line(value: &str) -> String {
    format!("Kungfu: {value}. Pass this value when you load this ruleset again.\n")
}

/// `text`, a stored ruleset's final row, as a reply delivers it with `value`: its source bytes,
/// one LF when they do not end with one, then [`stored_line`].
pub fn stored_delivered(text: &str, value: &str) -> String {
    derive::delivered(text, &stored_line(value))
}

/// Whether `v` has a value's form: `kf-` and eight lower-case hex digits, [`VALUE_BYTES`] bytes.
pub fn is_value(v: &str) -> bool {
    let b = v.as_bytes();
    b.len() == VALUE_BYTES
        && b.starts_with(b"kf-")
        && b[3..]
            .iter()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(c))
}

static CACHE: OnceLock<Vec<Owner>> = OnceLock::new();

/// The nine owners in delivery order, made on the first call of the process.
pub fn owners() -> &'static [Owner] {
    CACHE.get_or_init(derive_owners)
}

/// The owner named `name`, with no `rdy:` prefix. A ruleset that owns no tool has none.
pub fn owner(name: &str) -> Option<&'static Owner> {
    owners().iter().find(|o| o.name == name)
}

fn derive_owners() -> Vec<Owner> {
    #[cfg(feature = "test-support")]
    DERIVATIONS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    embedded_guide::RULESETS
        .iter()
        .filter(|set| derive::OWNERS.contains(&set.name))
        .map(|set| {
            let handle = format!("rdy:{}", set.name);
            let mut tools: Vec<&str> = TOOLS
                .iter()
                .filter(|p| p.ruleset == Some(handle.as_str()))
                .map(|p| p.tool)
                .collect();
            tools.sort_unstable();
            Owner {
                name: set.name,
                tools,
            }
        })
        .collect()
}

#[cfg(feature = "test-support")]
static DERIVATIONS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// How many times this process derived the owners.
#[cfg(feature = "test-support")]
pub fn derivations_for_tests() -> usize {
    DERIVATIONS.load(std::sync::atomic::Ordering::SeqCst)
}
