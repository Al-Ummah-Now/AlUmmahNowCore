//! Typed errors for the local agent surface. Each has a stable snake_case [`AgentLocalError::code`]
//! that Studio returns to the agent and that maps onto the shared [`aun_common::Error`].

/// Why a local agent request was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentLocalError {
    /// The path has a `..` component (or is not absolute).
    #[error("path traversal refused: {0}")]
    PathTraversal(String),
    /// The path resolves, through a symlink, to somewhere outside every allowed folder.
    #[error("symlink leads outside the allowed folders: {0}")]
    SymlinkEscape(String),
    /// The file exists but is not inside a folder the person allowed (`local_file_not_allowed`).
    #[error("file is not in an allowed folder: {0}")]
    FileNotAllowed(String),
    /// The file or folder does not exist (or is not the expected kind).
    #[error("not found: {0}")]
    NotFound(String),
    /// The handle is unknown to this session, or its file changed since it was issued.
    #[error("unknown media handle: {0}")]
    UnknownHandle(String),
    /// A caption file is over [`crate::files::MAX_CAPTION_FILE_BYTES`].
    #[error("caption file is {0} bytes, over the 1 MB limit")]
    CaptionsTooLarge(u64),
    /// A thumbnail is under 320×180.
    #[error("thumbnail is {width}×{height}, under 320×180")]
    ThumbnailTooSmall { width: u32, height: u32 },
    /// A thumbnail is over 2 MB.
    #[error("thumbnail is {0} bytes, over the 2 MB limit")]
    ThumbnailTooLarge(u64),
    /// An output name is not a plain file name, or would overwrite a file Studio didn't create.
    #[error("output refused: {0}")]
    OutputNotAllowed(String),
    /// The agent-reported name has nothing printable left.
    #[error("agent name has no printable characters")]
    InvalidAgentName,
    /// No such tool, or not available on this computer.
    #[error("unknown tool: {0}")]
    UnknownTool(String),
    /// Tool arguments don't match the tool's input schema.
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),
    /// A malformed JSON-RPC message.
    #[error("invalid message: {0}")]
    InvalidMessage(String),
    /// Reading or writing local state failed.
    #[error("storage error: {0}")]
    Storage(String),
}

impl AgentLocalError {
    /// The stable code sent to agents and used in the activity list.
    pub fn code(&self) -> &'static str {
        match self {
            Self::PathTraversal(_) => "path_traversal",
            Self::SymlinkEscape(_) => "symlink_escape",
            Self::FileNotAllowed(_) => "file_not_allowed",
            Self::NotFound(_) => "not_found",
            Self::UnknownHandle(_) => "unknown_handle",
            Self::CaptionsTooLarge(_) => "captions_too_large",
            Self::ThumbnailTooSmall { .. } => "thumbnail_too_small",
            Self::ThumbnailTooLarge(_) => "thumbnail_too_large",
            Self::OutputNotAllowed(_) => "output_not_allowed",
            Self::InvalidAgentName => "invalid_agent_name",
            Self::UnknownTool(_) => "unknown_tool",
            Self::InvalidArguments(_) => "invalid_arguments",
            Self::InvalidMessage(_) => "invalid_message",
            Self::Storage(_) => "storage",
        }
    }
}

impl From<AgentLocalError> for aun_common::Error {
    fn from(e: AgentLocalError) -> Self {
        let code = Some(e.code().to_owned());
        let message = e.to_string();
        match e {
            AgentLocalError::NotFound(_)
            | AgentLocalError::UnknownHandle(_)
            | AgentLocalError::UnknownTool(_) => aun_common::Error::NotFound { code, message },
            AgentLocalError::PathTraversal(_)
            | AgentLocalError::SymlinkEscape(_)
            | AgentLocalError::FileNotAllowed(_)
            | AgentLocalError::OutputNotAllowed(_) => aun_common::Error::Forbidden { code, message },
            AgentLocalError::Storage(detail) => aun_common::Error::Storage(detail),
            _ => aun_common::Error::InvalidInput { code, message },
        }
    }
}

impl From<std::io::Error> for AgentLocalError {
    fn from(e: std::io::Error) -> Self {
        Self::Storage(e.to_string())
    }
}

/// Convenience alias.
pub type Result<T, E = AgentLocalError> = std::result::Result<T, E>;
