//! Agents driving desktop Studio on the same computer (AUN-AGENTS-LOCAL, `AGT-D14`–`AGT-D23`).
//!
//! The `aun` CLI (`aun mcp` / `aun studio …`) talks to the running Studio app over a same-user
//! named pipe or Unix socket using MCP JSON-RPC with stdio framing. Studio does the work and makes
//! every server call with its own sign-in, marking agent-session calls with `X-AUN-Agent`. This
//! crate holds the parts the Windows, Linux and Mac Studio apps share:
//!
//! - [`tools`]: the canonical `studio_*` tool list (`schema/tools.json`), filtered per OS build
//!   and localized (en/ar) for `tools/list`, plus argument checks for `tools/call`.
//! - [`protocol`]: JSON-RPC 2.0 messages, the newline framing, `initialize`, and the
//!   `input_required` and untrusted-data envelopes.
//! - [`files`]: allowed folders, opaque media handles, symlink/`..` containment, Studio's output
//!   folder and the caption/thumbnail limits.
//! - [`activity`]: the 30-day local activity list.
//! - [`sanitize_agent_name`]: the `X-AUN-Agent` marker (shared with `aun-api`).
//!
//! The channel itself (pipe DACL / socket mode, peer checks, pairing) lives in each app.

pub mod activity;
mod error;
pub mod files;
pub mod protocol;
pub mod tools;

pub use activity::{ActivityEntry, ActivityLog, ActivityStatus, NewActivity, RETENTION_MS};
pub use aun_common::agent_marker::{AGENT_HEADER, MAX_AGENT_NAME_CHARS, agent_header_value};
pub use error::{AgentLocalError, Result};
pub use files::{HandleOrigin, MediaFile, MediaHandleStore, OutputFolder};
pub use protocol::{FrameDecoder, Message, RequestId, RpcError};
pub use tools::{Catalog, LocalizedText, ServerUse, TOOLS_JSON, ToolDef};

/// Cleans an agent-reported name for the activity list, the banner and `X-AUN-Agent`:
/// control characters (CR/LF included), invisible and bidi-override characters removed,
/// whitespace collapsed and trimmed, at most 64 characters. Arabic and other scripts are kept.
pub fn sanitize_agent_name(raw: &str) -> Result<String> {
    aun_common::agent_marker::sanitize_agent_name(raw).ok_or(AgentLocalError::InvalidAgentName)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_agent_name_is_typed() {
        assert_eq!(sanitize_agent_name(" Claude\r\n").unwrap(), "Claude");
        assert_eq!(
            sanitize_agent_name("\r\n").unwrap_err().code(),
            "invalid_agent_name"
        );
        assert_eq!(
            sanitize_agent_name(&"ك".repeat(100)).unwrap().chars().count(),
            MAX_AGENT_NAME_CHARS
        );
    }
}
