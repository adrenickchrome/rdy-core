//! The hello: the first line of every connection, and the daemon's replies to it.

use crate::error::{E_BAD_INPUT, ErrorReply};
use crate::layout::ProjectId;
use crate::session::{Proto, SessionId};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

/// The hello protocol version this daemon speaks.
pub const PROTO_VERSION: u32 = 1;
/// The longest hello line, newline included.
pub const MAX_HELLO_BYTES: usize = 4096;
/// How long a new connection has to send its hello.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// `{"rdy":1,"version":"…","build":"…","proto":"ctl"|"mcp","cwd":"…","project":"dev:ino"}`.
/// Unknown fields are ignored: later versions may add some.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub rdy: u32,
    pub version: String,
    /// The client's build id. A missing or wrong-typed value reads as empty: the daemon's build
    /// step refuses it, after the version rule, so it is no general malformed hello.
    #[serde(default, deserialize_with = "lenient_build")]
    pub build: String,
    pub proto: Proto,
    pub cwd: PathBuf,
    /// The client's project: its `.rdy` identity (`RunDir::project_id`). A daemon refuses a
    /// hello from another project.
    pub project: ProjectId,
    /// The fixed tool listing an MCP connection asks for (`rdy mcp --tools`), as the text
    /// `ToolSet::text` gives. Absent by default: the connection uses the startup config. Legal
    /// only for `proto: "mcp"`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_tools: Option<String>,
}

impl Hello {
    /// The tool set the hello asks for: `None` when it asks for none. A set on a ctl hello, or
    /// one that does not parse, is `E_BAD_INPUT`; the text is bounded before it is read.
    pub fn tool_set(&self) -> Result<Option<rdy_engine::mcp_tools::ToolSet>, ErrorReply> {
        let Some(text) = &self.mcp_tools else {
            return Ok(None);
        };
        if self.proto != Proto::Mcp {
            return Err(ErrorReply::new(
                E_BAD_INPUT,
                "mcp_tools requires an MCP connection",
                "omit mcp_tools",
            ));
        }
        rdy_engine::mcp_tools::ToolSet::parse(text)
            .map(Some)
            .map_err(|e| ErrorReply::new(&e.code, e.message, e.fix))
    }
}

/// The daemon's answer to a hello, one JSON line each. Zero or more `starting`, then exactly one
/// of `ready`, `refused` or `exiting`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase")]
pub enum HelloReply {
    Starting {
        progress: String,
    },
    Ready {
        version: String,
        build: String,
        session: SessionId,
    },
    Refused {
        error: ErrorReply,
    },
    Exiting {
        version: String,
    },
}

/// Whether `build` is a build id: 16 lowercase hexadecimal digits.
pub fn valid_build(build: &str) -> bool {
    build.len() == 16
        && build
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A hello's build: any value that is not a string reads as empty.
fn lenient_build<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        _ => String::new(),
    })
}

/// The refusal of a hello whose build is missing, of the wrong type or malformed.
pub(crate) fn bad_build() -> ErrorReply {
    ErrorReply::new(
        E_BAD_INPUT,
        "the hello build must be 16 lowercase hexadecimal digits",
        "send the build id from this rdy binary",
    )
}

const SEND_HELLO_FIRST: &str = "send the hello line first";

fn not_a_hello() -> ErrorReply {
    ErrorReply::new(
        E_BAD_INPUT,
        r#"the first line must be a hello: {"rdy":1,"version":"…","build":"…","proto":"ctl"|"mcp","cwd":"…","project":"dev:ino"}"#,
        SEND_HELLO_FIRST,
    )
}

fn no_hello() -> ErrorReply {
    ErrorReply::new(E_BAD_INPUT, "no hello within 5 s", SEND_HELLO_FIRST)
}

enum Line {
    Done(Vec<u8>),
    Over,
}

/// Reads one byte at a time up to and including the newline, so nothing after the hello is
/// consumed (an MCP client may pipeline its `initialize` right behind it).
async fn read_line<R: AsyncRead + Unpin>(r: &mut R) -> std::io::Result<Line> {
    let mut buf = Vec::with_capacity(256);
    loop {
        let b = r.read_u8().await?;
        if b == b'\n' {
            return Ok(Line::Done(buf));
        }
        buf.push(b);
        if buf.len() >= MAX_HELLO_BYTES {
            return Ok(Line::Over);
        }
    }
}

/// Reads and checks the hello: at most `MAX_HELLO_BYTES` bytes, within `HELLO_TIMEOUT`, never
/// past its newline. EOF before the newline counts as no hello.
pub async fn read_hello<R: AsyncRead + Unpin>(r: &mut R) -> Result<Hello, ErrorReply> {
    let line = match tokio::time::timeout(HELLO_TIMEOUT, read_line(r)).await {
        Ok(Ok(Line::Done(line))) => line,
        Ok(Ok(Line::Over)) => {
            return Err(ErrorReply::new(
                E_BAD_INPUT,
                format!("the hello line is over {MAX_HELLO_BYTES} bytes"),
                SEND_HELLO_FIRST,
            ));
        }
        // EOF or a read error: the caller closes either way
        Ok(Err(_)) | Err(_) => return Err(no_hello()),
    };
    let value: Value = serde_json::from_slice(&line).map_err(|_| not_a_hello())?;
    // the version is checked before the shape, so a later protocol's hello is told why
    if let Some(n) = value.get("rdy").and_then(Value::as_u64)
        && n != u64::from(PROTO_VERSION)
    {
        return Err(ErrorReply::new(
            E_BAD_INPUT,
            format!("unsupported hello protocol version {n}; this daemon speaks {PROTO_VERSION}"),
            "upgrade rdy",
        ));
    }
    serde_json::from_value(value).map_err(|_| not_a_hello())
}
