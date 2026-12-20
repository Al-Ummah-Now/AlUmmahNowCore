//! FFI facade for `aun-agent-local` (AUN-AGENTS-LOCAL: agents driving desktop Studio).
//!
//! Studio (C# on Windows/Linux, Swift on the Mac) runs the same-user channel itself and uses
//! these to serve the shared `studio_*` tool list, frame MCP JSON-RPC, guard file access with
//! opaque handles and keep the 30-day activity list. JSON crosses the boundary as strings, like
//! the API escape hatch.

use std::sync::{Arc, Mutex};

use aun_agent_local as core;
use serde_json::Value;

use crate::AunError;

fn map_err(e: core::AgentLocalError) -> AunError {
    aun_common::Error::from(e).into()
}

fn parse_json(what: &str, s: &str) -> Result<Value, AunError> {
    serde_json::from_str(s).map_err(|e| AunError::InvalidInput {
        code: Some("invalid_json".into()),
        detail: format!("{what} is not JSON: {e}"),
    })
}

// ---- Tool list -------------------------------------------------------------------------------

/// The canonical `studio_*` tool catalog (`schema/tools.json`), verbatim.
#[uniffi::export]
pub fn agent_tools_catalog_json() -> String {
    core::TOOLS_JSON.to_owned()
}

/// The MCP `tools/list` result for this OS build: only tools whose capability is in
/// `capabilities` (e.g. `["session","files","upload","encode"]`), titles and descriptions in
/// `locale` (`ar*` → Arabic, else English).
#[uniffi::export]
pub fn agent_tools_list_json(locale: String, capabilities: Vec<String>) -> Result<String, AunError> {
    let c = core::Catalog::embedded().map_err(map_err)?;
    Ok(c.tools_list_result(&locale, &capabilities).to_string())
}

/// Checks a `tools/call` before Studio runs it: the tool exists, is available in
/// `capabilities`, and `arguments_json` (an object, or `null`) has only known keys, every
/// required key and the right JSON types. Errors carry `unknown_tool` / `invalid_arguments`.
#[uniffi::export]
pub fn agent_check_tool_call(
    name: String,
    arguments_json: String,
    capabilities: Vec<String>,
) -> Result<(), AunError> {
    let c = core::Catalog::embedded().map_err(map_err)?;
    let args = parse_json("arguments", &arguments_json)?;
    c.check_call(&name, &args, &capabilities)
        .map(|_| ())
        .map_err(map_err)
}

// ---- X-AUN-Agent -----------------------------------------------------------------------------

/// Cleans an agent-reported name for the banner, the activity list and `X-AUN-Agent`: control
/// characters (CR/LF included), invisible and bidi-override characters removed, whitespace
/// collapsed and trimmed, at most 64 characters; Arabic is kept. Fails with
/// `invalid_agent_name` when nothing printable is left.
#[uniffi::export]
pub fn sanitize_agent_name(name: String) -> Result<String, AunError> {
    core::sanitize_agent_name(&name).map_err(map_err)
}

// ---- Files -----------------------------------------------------------------------------------

/// The caption file limit in bytes (1 MB).
#[uniffi::export]
pub fn agent_max_caption_file_bytes() -> u64 {
    core::files::MAX_CAPTION_FILE_BYTES
}

/// Checks a thumbnail: at least 320×180 (`thumbnail_too_small`) and at most 2 MB
/// (`thumbnail_too_large`).
#[uniffi::export]
pub fn agent_validate_thumbnail(width: u32, height: u32, size_bytes: u64) -> Result<(), AunError> {
    core::files::validate_thumbnail(width, height, size_bytes).map_err(map_err)
}

/// Whether `name` is a plain file name Studio may write in its own folder.
#[uniffi::export]
pub fn agent_is_valid_output_name(name: String) -> bool {
    core::files::is_valid_output_name(&name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AgentHandleOrigin {
    /// Inside a folder the person allowed in Settings.
    AllowedFolder,
    /// Picked by the person in Studio's file picker.
    Picked,
}

/// A file behind an opaque handle. `path` is for Studio only; never send it to the agent.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentMediaFile {
    pub handle: String,
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub modified_ms: i64,
    pub origin: AgentHandleOrigin,
}

impl From<core::MediaFile> for AgentMediaFile {
    fn from(m: core::MediaFile) -> Self {
        Self {
            handle: m.handle,
            path: m.path.to_string_lossy().into_owned(),
            file_name: m.file_name,
            size_bytes: m.size_bytes,
            modified_ms: m.modified_ms,
            origin: match m.origin {
                core::HandleOrigin::AllowedFolder => AgentHandleOrigin::AllowedFolder,
                core::HandleOrigin::Picked => AgentHandleOrigin::Picked,
            },
        }
    }
}

/// Allowed folders and opaque media handles for one agent session. Paths are canonicalised;
/// `..` (`path_traversal`), symlinks out of an allowed folder (`symlink_escape`) and anything
/// else outside (`file_not_allowed`) are refused. Drop it when the session ends.
#[derive(Debug, Default, uniffi::Object)]
pub struct AgentMediaHandles {
    inner: core::MediaHandleStore,
}

#[uniffi::export]
impl AgentMediaHandles {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Allows a folder (from Settings). Returns its canonical path.
    pub fn allow_folder(&self, path: String) -> Result<String, AunError> {
        self.inner
            .allow_folder(path)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(map_err)
    }

    /// Stops allowing a folder; its handles stop resolving. Returns whether it was allowed.
    pub fn remove_folder(&self, path: String) -> Result<bool, AunError> {
        self.inner.remove_folder(path).map_err(map_err)
    }

    pub fn allowed_folders(&self) -> Result<Vec<String>, AunError> {
        Ok(self
            .inner
            .allowed_folders()
            .map_err(map_err)?
            .into_iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect())
    }

    /// Issues (or returns) the handle for a file inside an allowed folder.
    pub fn issue_handle(&self, path: String) -> Result<AgentMediaFile, AunError> {
        self.inner.issue_handle(path).map(Into::into).map_err(map_err)
    }

    /// Issues a handle for a file the person picked in Studio's own picker.
    pub fn register_picked(&self, path: String) -> Result<AgentMediaFile, AunError> {
        self.inner.register_picked(path).map(Into::into).map_err(map_err)
    }

    /// The file behind a handle, re-checked now (`unknown_handle` if it changed or is gone).
    pub fn resolve(&self, handle: String) -> Result<AgentMediaFile, AunError> {
        self.inner.resolve(&handle).map(Into::into).map_err(map_err)
    }

    /// A caption file behind a handle, at most 1 MB (`captions_too_large`).
    pub fn resolve_caption_file(&self, handle: String) -> Result<AgentMediaFile, AunError> {
        self.inner
            .resolve_caption_file(&handle)
            .map(Into::into)
            .map_err(map_err)
    }

    /// Video files under `folder` (or every allowed folder), as handles, at most `max`.
    pub fn list_media(&self, folder: Option<String>, max: u32) -> Result<Vec<AgentMediaFile>, AunError> {
        self.inner
            .list_media(folder.as_deref().map(std::path::Path::new), max as usize)
            .map(|v| v.into_iter().map(Into::into).collect())
            .map_err(map_err)
    }

    /// Forgets every handle (session ended).
    pub fn clear(&self) -> Result<(), AunError> {
        self.inner.clear().map_err(map_err)
    }
}

/// Studio's own output folder: tools write only here, under plain file names, and never over a
/// file Studio didn't create.
#[derive(Debug, uniffi::Object)]
pub struct AgentOutputFolder {
    inner: core::OutputFolder,
}

#[uniffi::export]
impl AgentOutputFolder {
    /// Opens (creating if needed) the app's Studio folder, e.g. `~/Movies/<app name> Studio`.
    #[uniffi::constructor]
    pub fn open(path: String) -> Result<Arc<Self>, AunError> {
        Ok(Arc::new(Self {
            inner: core::OutputFolder::open(path).map_err(map_err)?,
        }))
    }

    pub fn root(&self) -> String {
        self.inner.root().to_string_lossy().into_owned()
    }

    /// Where to write `name`; `output_not_allowed` for bad names or files Studio didn't create.
    pub fn output_path(&self, name: String, overwrite: bool) -> Result<String, AunError> {
        self.inner
            .output_path(&name, overwrite)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(map_err)
    }

    /// Records that Studio wrote `path`, so a later export may replace it.
    pub fn mark_created(&self, path: String) -> Result<(), AunError> {
        self.inner.mark_created(path).map_err(map_err)
    }
}

// ---- JSON-RPC --------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AgentRpcKind {
    Request,
    Notification,
    Response,
    Error,
}

/// One parsed JSON-RPC message. JSON values are compact JSON text.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct AgentRpcMessage {
    pub kind: AgentRpcKind,
    /// The id as JSON (`7` or `"abc"`); `None` for notifications and unreadable requests.
    pub id_json: Option<String>,
    pub method: Option<String>,
    pub params_json: Option<String>,
    pub result_json: Option<String>,
    pub error_code: Option<i64>,
    pub error_message: Option<String>,
    pub error_data_json: Option<String>,
}

impl From<core::Message> for AgentRpcMessage {
    fn from(m: core::Message) -> Self {
        let mut out = Self {
            kind: AgentRpcKind::Notification,
            id_json: None,
            method: None,
            params_json: None,
            result_json: None,
            error_code: None,
            error_message: None,
            error_data_json: None,
        };
        match m {
            core::Message::Request { id, method, params } => {
                out.kind = AgentRpcKind::Request;
                out.id_json = Some(id.to_value().to_string());
                out.method = Some(method);
                out.params_json = params.map(|p| p.to_string());
            }
            core::Message::Notification { method, params } => {
                out.method = Some(method);
                out.params_json = params.map(|p| p.to_string());
            }
            core::Message::Response { id, result } => {
                out.kind = AgentRpcKind::Response;
                out.id_json = Some(id.to_value().to_string());
                out.result_json = Some(result.to_string());
            }
            core::Message::Error { id, error } => {
                out.kind = AgentRpcKind::Error;
                out.id_json = id.map(|i| i.to_value().to_string());
                out.error_code = Some(error.code);
                out.error_message = Some(error.message);
                out.error_data_json = error.data.map(|d| d.to_string());
            }
        }
        out
    }
}

/// Parses one frame. A malformed message comes back as an `Error` message with the JSON-RPC
/// code to answer with (parse error, invalid request, invalid params); send it with
/// [`agent_rpc_error_frame`].
#[uniffi::export]
pub fn agent_rpc_parse(line: String) -> AgentRpcMessage {
    match core::Message::parse(&line) {
        Ok(m) => m.into(),
        Err(e) => (*e).into(),
    }
}

fn request_id(id_json: Option<&str>) -> Result<Option<core::RequestId>, AunError> {
    let Some(s) = id_json else { return Ok(None) };
    let v = parse_json("id", s)?;
    core::RequestId::from_value(&v)
        .map(Some)
        .ok_or_else(|| AunError::InvalidInput {
            code: Some("invalid_message".into()),
            detail: "id must be a string or an integer".into(),
        })
}

/// A response frame (`\n`-terminated) for request `id_json` with `result_json`.
#[uniffi::export]
pub fn agent_rpc_result_frame(id_json: String, result_json: String) -> Result<String, AunError> {
    let id = request_id(Some(&id_json))?.ok_or_else(|| AunError::InvalidInput {
        code: Some("invalid_message".into()),
        detail: "id is required".into(),
    })?;
    let result = parse_json("result", &result_json)?;
    Ok(core::Message::Response { id, result }.to_frame())
}

/// An error frame. `id_json` is `None` when the request couldn't be read. `app_code` (e.g.
/// `feature_off`) goes in `error.data.code`.
#[uniffi::export]
pub fn agent_rpc_error_frame(
    id_json: Option<String>,
    code: i64,
    message: String,
    app_code: Option<String>,
) -> Result<String, AunError> {
    let id = request_id(id_json.as_deref())?;
    let error = core::RpcError {
        code,
        message,
        data: app_code.map(|c| serde_json::json!({ "code": c })),
    };
    Ok(core::Message::Error { id, error }.to_frame())
}

/// A notification frame (e.g. `notifications/tools/list_changed`).
#[uniffi::export]
pub fn agent_rpc_notification_frame(method: String, params_json: Option<String>) -> Result<String, AunError> {
    let params = params_json.map(|p| parse_json("params", &p)).transpose()?;
    Ok(core::Message::Notification { method, params }.to_frame())
}

/// Studio's `initialize` result JSON (protocol version negotiated against the client's).
#[uniffi::export]
pub fn agent_initialize_result_json(
    requested_version: Option<String>,
    server_name: String,
    server_version: String,
    instructions: Option<String>,
) -> String {
    core::protocol::initialize_result(
        requested_version.as_deref(),
        &server_name,
        &server_version,
        instructions.as_deref(),
    )
    .to_string()
}

/// A parsed `tools/call`.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentToolCall {
    pub name: String,
    /// Always a JSON object.
    pub arguments_json: String,
    /// Set when the agent repeats a call after `input_required`.
    pub confirmation_id: Option<String>,
}

/// Reads `tools/call` params JSON.
#[uniffi::export]
pub fn agent_parse_tool_call(params_json: Option<String>) -> Result<AgentToolCall, AunError> {
    let params = params_json.map(|p| parse_json("params", &p)).transpose()?;
    let c = core::protocol::parse_tool_call(params.as_ref()).map_err(map_err)?;
    Ok(AgentToolCall {
        name: c.name,
        arguments_json: c.arguments.to_string(),
        confirmation_id: c.confirmation_id,
    })
}

/// A successful tool result JSON: `text` plus optional structured content.
#[uniffi::export]
pub fn agent_tool_result_json(text: String, structured_json: Option<String>) -> Result<String, AunError> {
    let structured = structured_json
        .map(|s| parse_json("structured", &s))
        .transpose()?;
    Ok(core::protocol::tool_result(&text, structured).to_string())
}

/// A tool error result JSON (`isError: true`) with a stable code such as `model_missing`.
#[uniffi::export]
pub fn agent_tool_error_json(code: String, message: String) -> String {
    core::protocol::tool_error_result(&code, &message).to_string()
}

/// The `input_required` result JSON while Studio asks the person in a sheet.
#[uniffi::export]
pub fn agent_input_required_json(
    confirmation_id: String,
    prompt_en: String,
    prompt_ar: String,
    locale: String,
) -> String {
    let prompt = core::LocalizedText {
        en: prompt_en,
        ar: prompt_ar,
    };
    core::protocol::input_required_result(&confirmation_id, &prompt, &locale).to_string()
}

/// Wraps user-authored data (file names, titles, transcripts) in the untrusted-data envelope
/// `{ "untrusted_content": true, "data": … }`, with control and bidi-override characters
/// stripped from every string.
#[uniffi::export]
pub fn agent_untrusted_json(data_json: String) -> Result<String, AunError> {
    Ok(core::protocol::untrusted(parse_json("data", &data_json)?).to_string())
}

/// Splits bytes read from the pipe/socket into frames (one JSON-RPC message per line).
#[derive(Debug, Default, uniffi::Object)]
pub struct AgentFrameDecoder {
    inner: Mutex<core::FrameDecoder>,
}

/// One line out of [`AgentFrameDecoder::push`]: `line` to parse, or `error` (oversized or not
/// UTF-8) to answer with an invalid-request error.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentFrame {
    pub line: Option<String>,
    pub error: Option<String>,
}

#[uniffi::export]
impl AgentFrameDecoder {
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn push(&self, bytes: Vec<u8>) -> Result<Vec<AgentFrame>, AunError> {
        let mut d = self.inner.lock().map_err(|_| AunError::Internal {
            detail: "frame decoder poisoned".into(),
        })?;
        Ok(d.push(&bytes)
            .into_iter()
            .map(|f| match f {
                core::protocol::Frame::Line(l) => AgentFrame {
                    line: Some(l),
                    error: None,
                },
                core::protocol::Frame::Invalid(e) => AgentFrame {
                    line: None,
                    error: Some(e.to_string()),
                },
            })
            .collect())
    }
}

// ---- Activity log ----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AgentActivityStatus {
    Ok,
    Error,
    InputRequired,
    Declined,
    Stopped,
    Cancelled,
}

impl From<AgentActivityStatus> for core::ActivityStatus {
    fn from(s: AgentActivityStatus) -> Self {
        match s {
            AgentActivityStatus::Ok => Self::Ok,
            AgentActivityStatus::Error => Self::Error,
            AgentActivityStatus::InputRequired => Self::InputRequired,
            AgentActivityStatus::Declined => Self::Declined,
            AgentActivityStatus::Stopped => Self::Stopped,
            AgentActivityStatus::Cancelled => Self::Cancelled,
        }
    }
}

impl From<core::ActivityStatus> for AgentActivityStatus {
    fn from(s: core::ActivityStatus) -> Self {
        match s {
            core::ActivityStatus::Ok => Self::Ok,
            core::ActivityStatus::Error => Self::Error,
            core::ActivityStatus::InputRequired => Self::InputRequired,
            core::ActivityStatus::Declined => Self::Declined,
            core::ActivityStatus::Stopped => Self::Stopped,
            core::ActivityStatus::Cancelled => Self::Cancelled,
        }
    }
}

/// What to record in the activity list.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentActivityInput {
    pub agent_name: String,
    /// The `studio_*` tool or a session event such as `session_start`.
    pub tool: String,
    pub summary: String,
    pub status: AgentActivityStatus,
    #[uniffi(default = None)]
    pub error_code: Option<String>,
    #[uniffi(default = false)]
    pub server: bool,
}

/// One row of the activity list.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct AgentActivityEntry {
    pub id: String,
    pub at_ms: i64,
    pub agent_name: String,
    pub tool: String,
    pub summary: String,
    pub status: AgentActivityStatus,
    pub error_code: Option<String>,
    pub server: bool,
}

impl From<core::ActivityEntry> for AgentActivityEntry {
    fn from(e: core::ActivityEntry) -> Self {
        Self {
            id: e.id,
            at_ms: e.at_ms,
            agent_name: e.agent_name,
            tool: e.tool,
            summary: e.summary,
            status: e.status.into(),
            error_code: e.error_code,
            server: e.server,
        }
    }
}

/// The local 30-day activity list (never leaves the computer).
#[derive(Debug, uniffi::Object)]
pub struct AgentActivityLog {
    inner: core::ActivityLog,
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[uniffi::export]
impl AgentActivityLog {
    /// The tenant's log, kept at `tenant.path(file_path)`. See `open`.
    #[uniffi::constructor]
    pub fn open_for_tenant(tenant: Arc<crate::Tenant>, file_path: String) -> Result<Arc<Self>, AunError> {
        Self::open(tenant.path(file_path)?)
    }

    /// Deprecated: use `open_for_tenant`. Works for the tenant `default` only.
    ///
    /// Opens (or creates) the log at `file_path` (app support directory) and prunes rows older
    /// than 30 days. One open handle per file (`storage` error otherwise).
    #[deprecated(note = "use AgentActivityLog::open_for_tenant")]
    #[uniffi::constructor]
    pub fn open(file_path: String) -> Result<Arc<Self>, AunError> {
        Ok(Arc::new(Self {
            inner: core::ActivityLog::open(file_path, now_ms()).map_err(map_err)?,
        }))
    }

    /// Records an action now.
    pub fn record(&self, input: AgentActivityInput) -> Result<AgentActivityEntry, AunError> {
        self.inner
            .record(
                core::NewActivity {
                    agent_name: input.agent_name,
                    tool: input.tool,
                    summary: input.summary,
                    status: input.status.into(),
                    error_code: input.error_code,
                    server: input.server,
                },
                now_ms(),
            )
            .map(Into::into)
            .map_err(map_err)
    }

    /// The newest `limit` rows, newest first.
    pub fn list(&self, limit: u32) -> Result<Vec<AgentActivityEntry>, AunError> {
        Ok(self
            .inner
            .list(limit as usize)
            .map_err(map_err)?
            .into_iter()
            .map(Into::into)
            .collect())
    }

    /// Removes rows older than 30 days. Returns how many were removed.
    pub fn prune(&self) -> Result<u32, AunError> {
        self.inner.prune(now_ms()).map(|n| n as u32).map_err(map_err)
    }

    pub fn clear(&self) -> Result<(), AunError> {
        self.inner.clear().map_err(map_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tools_list_and_check_cross_the_boundary() {
        let v: Value = serde_json::from_str(&agent_tools_catalog_json()).unwrap_or_default();
        assert_eq!(v["version"], 1);
        let list = agent_tools_list_json("ar".into(), vec!["session".into()]).unwrap_or_default();
        assert!(list.contains("studio_status") && !list.contains("studio_encode"));
        assert!(agent_check_tool_call("studio_status".into(), "null".into(), vec!["session".into()]).is_ok());
        assert!(matches!(
            agent_check_tool_call("studio_encode".into(), "{}".into(), vec!["session".into()]),
            Err(AunError::NotFound { code: Some(c), .. }) if c == "unknown_tool"
        ));
        assert!(matches!(
            agent_check_tool_call("studio_status".into(), "{".into(), vec!["session".into()]),
            Err(AunError::InvalidInput { .. })
        ));
    }

    #[test]
    fn agent_name_errors_are_typed() {
        assert_eq!(
            sanitize_agent_name("Claude\r\n".into()).ok().as_deref(),
            Some("Claude")
        );
        assert!(matches!(
            sanitize_agent_name("\u{202E}".into()),
            Err(AunError::InvalidInput { code: Some(c), .. }) if c == "invalid_agent_name"
        ));
    }

    #[test]
    fn rpc_frames_round_trip() {
        let m = agent_rpc_parse(
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"studio_status"}}"#.into(),
        );
        assert_eq!(m.kind, AgentRpcKind::Request);
        assert_eq!(m.id_json.as_deref(), Some("3"));
        let call = agent_parse_tool_call(m.params_json).unwrap_or_else(|_| AgentToolCall {
            name: String::new(),
            arguments_json: String::new(),
            confirmation_id: None,
        });
        assert_eq!(call.name, "studio_status");
        assert_eq!(call.arguments_json, "{}");
        let frame = agent_rpc_result_frame(
            "3".into(),
            agent_tool_result_json("ok".into(), None).unwrap_or_default(),
        )
        .unwrap_or_default();
        let back = agent_rpc_parse(frame);
        assert_eq!(back.kind, AgentRpcKind::Response);
        let bad = agent_rpc_parse("{oops".into());
        assert_eq!(bad.kind, AgentRpcKind::Error);
        assert_eq!(bad.error_code, Some(-32700));
        let err =
            agent_rpc_error_frame(None, -32000, "off".into(), Some("feature_off".into())).unwrap_or_default();
        assert!(err.contains("\"id\":null") && err.contains("feature_off") && err.ends_with('\n'));
        let d = AgentFrameDecoder::new();
        let frames = d.push(b"{\"a\":1}\n{\"b\"".to_vec()).unwrap_or_default();
        assert_eq!(frames.len(), 1);
        assert_eq!(
            d.push(b":2}\n".to_vec()).unwrap_or_default()[0].line.as_deref(),
            Some("{\"b\":2}")
        );
    }

    #[test]
    fn media_handles_and_activity_log() {
        let Ok(tmp) = tempfile::tempdir() else { return };
        let dir = tmp.path().join("Recordings");
        std::fs::create_dir_all(&dir).ok();
        std::fs::write(dir.join("a.mp4"), b"x").ok();
        let store = AgentMediaHandles::new();
        assert!(store.allow_folder(dir.to_string_lossy().into_owned()).is_ok());
        let listed = store.list_media(None, 10).unwrap_or_default();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            store
                .resolve(listed[0].handle.clone())
                .ok()
                .map(|m| m.file_name)
                .as_deref(),
            Some("a.mp4")
        );
        assert!(matches!(
            store.issue_handle(format!("{}/../x", dir.display())),
            Err(AunError::Forbidden { code: Some(c), .. }) if c == "path_traversal"
        ));

        let log = AgentActivityLog::open(tmp.path().join("activity.jsonl").to_string_lossy().into_owned());
        let Ok(log) = log else { panic!("open failed") };
        let row = log.record(AgentActivityInput {
            agent_name: "Claude".into(),
            tool: "studio_status".into(),
            summary: "Checked Studio".into(),
            status: AgentActivityStatus::Ok,
            error_code: None,
            server: false,
        });
        assert!(row.is_ok());
        assert_eq!(log.list(5).unwrap_or_default().len(), 1);
        assert_eq!(log.prune().unwrap_or(9), 0);
    }
}
