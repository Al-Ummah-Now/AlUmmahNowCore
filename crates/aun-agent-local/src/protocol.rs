//! MCP JSON-RPC 2.0 over Studio's same-user channel (AUN-AGENTS-LOCAL §3.2).
//!
//! The named pipe / Unix socket carries the **stdio framing**: one JSON-RPC message per line,
//! UTF-8, `\n`-terminated, no embedded newlines, no batches. `aun mcp` forwards `studio_*`
//! messages unchanged, so this is exactly what an MCP client sends.

use serde_json::{Map, Value, json};

use crate::error::{AgentLocalError, Result};
use crate::tools::LocalizedText;

pub const JSONRPC_VERSION: &str = "2.0";
/// Newest first. `initialize` echoes the client's version when supported, else the newest.
pub const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2026-07-28", "2025-11-25"];
/// One message is at most 4 MiB; longer lines are refused and the reader resynchronises at the
/// next newline.
pub const MAX_MESSAGE_BYTES: usize = 4 * 1024 * 1024;

/// MCP method names Studio serves.
pub mod methods {
    pub const INITIALIZE: &str = "initialize";
    pub const INITIALIZED: &str = "notifications/initialized";
    pub const PING: &str = "ping";
    pub const TOOLS_LIST: &str = "tools/list";
    pub const TOOLS_CALL: &str = "tools/call";
    pub const CANCELLED: &str = "notifications/cancelled";
    pub const TOOLS_LIST_CHANGED: &str = "notifications/tools/list_changed";
}

/// JSON-RPC error codes. Application errors use [`codes::SERVER_ERROR`] with a stable string in
/// `error.data.code` (`feature_off`, `local_not_enabled`, …).
pub mod codes {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const SERVER_ERROR: i64 = -32000;
}

/// `params._meta` key an agent repeats a `tools/call` with after `input_required`.
pub const CONFIRMATION_META_KEY: &str = "net.alummahnow/confirmationId";

/// A request id: a string or an integer (never null or fractional).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestId {
    Number(i64),
    String(String),
}

impl RequestId {
    pub fn to_value(&self) -> Value {
        match self {
            Self::Number(n) => json!(n),
            Self::String(s) => json!(s),
        }
    }

    pub fn from_value(v: &Value) -> Option<Self> {
        match v {
            Value::String(s) => Some(Self::String(s.clone())),
            Value::Number(n) => n.as_i64().map(Self::Number),
            _ => None,
        }
    }
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl RpcError {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    /// An application error carrying a stable string code in `data.code`.
    pub fn app(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: codes::SERVER_ERROR,
            message: message.into(),
            data: Some(json!({ "code": code })),
        }
    }

    pub fn to_value(&self) -> Value {
        let mut o = Map::new();
        o.insert("code".into(), json!(self.code));
        o.insert("message".into(), json!(self.message));
        if let Some(d) = &self.data {
            o.insert("data".into(), d.clone());
        }
        Value::Object(o)
    }
}

impl From<&AgentLocalError> for RpcError {
    fn from(e: &AgentLocalError) -> Self {
        match e {
            AgentLocalError::InvalidMessage(m) => Self::new(codes::INVALID_REQUEST, m.clone()),
            AgentLocalError::InvalidArguments(_) | AgentLocalError::UnknownTool(_) => Self {
                code: codes::INVALID_PARAMS,
                message: e.to_string(),
                data: Some(json!({ "code": e.code() })),
            },
            _ => Self::app(e.code(), e.to_string()),
        }
    }
}

/// One JSON-RPC message.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    Request {
        id: RequestId,
        method: String,
        params: Option<Value>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Response {
        id: RequestId,
        result: Value,
    },
    /// `id` is `None` when the request couldn't be read (parse error).
    Error {
        id: Option<RequestId>,
        error: RpcError,
    },
}

impl Message {
    pub fn to_value(&self) -> Value {
        let mut o = Map::new();
        o.insert("jsonrpc".into(), json!(JSONRPC_VERSION));
        match self {
            Self::Request { id, method, params } => {
                o.insert("id".into(), id.to_value());
                o.insert("method".into(), json!(method));
                if let Some(p) = params {
                    o.insert("params".into(), p.clone());
                }
            }
            Self::Notification { method, params } => {
                o.insert("method".into(), json!(method));
                if let Some(p) = params {
                    o.insert("params".into(), p.clone());
                }
            }
            Self::Response { id, result } => {
                o.insert("id".into(), id.to_value());
                o.insert("result".into(), result.clone());
            }
            Self::Error { id, error } => {
                o.insert("id".into(), id.as_ref().map_or(Value::Null, RequestId::to_value));
                o.insert("error".into(), error.to_value());
            }
        }
        Value::Object(o)
    }

    /// The message as one frame: compact JSON plus `\n`. serde_json escapes newlines inside
    /// strings, so a frame never contains a raw newline before its end.
    pub fn to_frame(&self) -> String {
        let mut s = self.to_value().to_string();
        s.push('\n');
        s
    }

    /// Parses one frame (without or with its trailing newline). Errors are ready to send back
    /// as a [`Message::Error`]: parse errors have no id; invalid requests carry the id when it
    /// could be read.
    pub fn parse(line: &str) -> std::result::Result<Message, Box<Message>> {
        let line = line.trim_end_matches(['\n', '\r']);
        let err = |id: Option<RequestId>, code: i64, msg: &str| {
            Box::new(Message::Error {
                id,
                error: RpcError::new(code, msg),
            })
        };
        if line.len() > MAX_MESSAGE_BYTES {
            return Err(err(None, codes::INVALID_REQUEST, "message too large"));
        }
        let v: Value =
            serde_json::from_str(line).map_err(|_| err(None, codes::PARSE_ERROR, "parse error"))?;
        let Value::Object(o) = v else {
            let msg = if v.is_array() {
                "batches are not supported"
            } else {
                "message must be an object"
            };
            return Err(err(None, codes::INVALID_REQUEST, msg));
        };
        let id_value = o.get("id");
        let id = id_value.and_then(RequestId::from_value);
        if o.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
            return Err(err(id, codes::INVALID_REQUEST, "jsonrpc must be \"2.0\""));
        }
        if id_value.is_some() && id.is_none() && o.contains_key("method") {
            return Err(err(
                None,
                codes::INVALID_REQUEST,
                "id must be a string or an integer",
            ));
        }
        if let Some(method) = o.get("method") {
            let Some(method) = method.as_str().filter(|m| !m.is_empty()) else {
                return Err(err(id, codes::INVALID_REQUEST, "method must be a string"));
            };
            let params = o.get("params").cloned();
            if params.as_ref().is_some_and(|p| !p.is_object()) {
                return Err(err(id, codes::INVALID_PARAMS, "params must be an object"));
            }
            return Ok(match id {
                Some(id) => Message::Request {
                    id,
                    method: method.to_owned(),
                    params,
                },
                None => Message::Notification {
                    method: method.to_owned(),
                    params,
                },
            });
        }
        if let Some(e) = o.get("error") {
            let code = e.get("code").and_then(Value::as_i64);
            let message = e.get("message").and_then(Value::as_str);
            let (Some(code), Some(message)) = (code, message) else {
                return Err(err(id, codes::INVALID_REQUEST, "malformed error object"));
            };
            return Ok(Message::Error {
                id,
                error: RpcError {
                    code,
                    message: message.to_owned(),
                    data: e.get("data").cloned(),
                },
            });
        }
        match (id, o.get("result")) {
            (Some(id), Some(result)) => Ok(Message::Response {
                id,
                result: result.clone(),
            }),
            (id, _) => Err(err(
                id,
                codes::INVALID_REQUEST,
                "not a request, notification or response",
            )),
        }
    }
}

/// Splits a byte stream into frames. Feed it whatever the pipe/socket read returned; it keeps
/// a partial last line until its newline arrives.
#[derive(Debug, Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
    /// Dropping an oversized line until its newline.
    discarding: bool,
}

/// What [`FrameDecoder::push`] produced for one line.
#[derive(Debug, Clone, PartialEq)]
pub enum Frame {
    /// A complete line of UTF-8 (without its newline). Parse it with [`Message::parse`].
    Line(String),
    /// A line over [`MAX_MESSAGE_BYTES`] or not UTF-8; answer with an `INVALID_REQUEST`/
    /// `PARSE_ERROR` and keep reading.
    Invalid(AgentLocalError),
}

impl FrameDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bytes waiting for their newline.
    pub fn buffered(&self) -> usize {
        self.buf.len()
    }

    pub fn push(&mut self, bytes: &[u8]) -> Vec<Frame> {
        let mut out = Vec::new();
        for &b in bytes {
            if b == b'\n' {
                if self.discarding {
                    self.discarding = false;
                    out.push(Frame::Invalid(AgentLocalError::InvalidMessage(
                        "message too large".into(),
                    )));
                } else {
                    let mut line = std::mem::take(&mut self.buf);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    if line.iter().all(u8::is_ascii_whitespace) {
                        continue;
                    }
                    out.push(match String::from_utf8(line) {
                        Ok(s) => Frame::Line(s),
                        Err(_) => {
                            Frame::Invalid(AgentLocalError::InvalidMessage("message is not UTF-8".into()))
                        }
                    });
                }
                continue;
            }
            if self.discarding {
                continue;
            }
            if self.buf.len() >= MAX_MESSAGE_BYTES {
                self.buf.clear();
                self.discarding = true;
                continue;
            }
            self.buf.push(b);
        }
        out
    }
}

/// The protocol version to answer `initialize` with.
pub fn negotiate_protocol_version(requested: Option<&str>) -> &'static str {
    requested
        .and_then(|r| SUPPORTED_PROTOCOL_VERSIONS.iter().copied().find(|v| *v == r))
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0])
}

/// Studio's `initialize` result.
pub fn initialize_result(
    requested_version: Option<&str>,
    server_name: &str,
    server_version: &str,
    instructions: Option<&str>,
) -> Value {
    let mut v = json!({
        "protocolVersion": negotiate_protocol_version(requested_version),
        "capabilities": { "tools": { "listChanged": true } },
        "serverInfo": { "name": server_name, "version": server_version },
    });
    if let (Some(i), Some(o)) = (instructions, v.as_object_mut()) {
        o.insert("instructions".into(), json!(i));
    }
    v
}

/// A parsed `tools/call`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolCall {
    pub name: String,
    /// Always an object (`{}` when absent).
    pub arguments: Value,
    /// Set when the agent repeats a call after `input_required`.
    pub confirmation_id: Option<String>,
}

/// Reads `tools/call` params.
pub fn parse_tool_call(params: Option<&Value>) -> Result<ToolCall> {
    let bad = |m: &str| AgentLocalError::InvalidArguments(m.to_owned());
    let p = params
        .and_then(Value::as_object)
        .ok_or_else(|| bad("params must be an object"))?;
    let name = p
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("name is required"))?
        .to_owned();
    let arguments = match p.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(v @ Value::Object(_)) => v.clone(),
        Some(_) => return Err(bad("arguments must be an object")),
    };
    let confirmation_id = p
        .get("_meta")
        .and_then(|m| m.get(CONFIRMATION_META_KEY))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(ToolCall {
        name,
        arguments,
        confirmation_id,
    })
}

/// A successful tool result: a text block plus optional structured content.
pub fn tool_result(text: &str, structured: Option<Value>) -> Value {
    let mut v = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    });
    if let (Some(s), Some(o)) = (structured, v.as_object_mut()) {
        o.insert("structuredContent".into(), s);
    }
    v
}

/// A tool execution error (`isError: true`) with a stable code, e.g. `model_missing`,
/// `captions_too_large`, `file_not_allowed`.
pub fn tool_error_result(code: &str, message: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "structuredContent": { "error": { "code": code, "message": message } },
        "isError": true,
    })
}

/// The `input_required` envelope: Studio is asking the person in a sheet. The agent repeats the
/// same `tools/call` with `params._meta["net.alummahnow/confirmationId"]` until the answer comes
/// (then it runs, or returns `tool_error_result("declined", …)`).
pub fn input_required_result(confirmation_id: &str, prompt: &LocalizedText, locale: &str) -> Value {
    let text = prompt.get(locale);
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": {
            "status": "input_required",
            "confirmationId": confirmation_id,
            "message": text,
        },
        "isError": false,
    })
}

/// Strips what could hide or spoof text in user-authored strings: control characters other
/// than newline and tab, and the invisible/bidi-override set.
pub fn clean_untrusted_text(s: &str) -> String {
    s.chars()
        .filter(|&c| {
            (c == '\n' || c == '\t' || !c.is_control()) && !aun_common::agent_marker::is_invisible_or_bidi(c)
        })
        .collect()
}

fn clean_value(v: Value) -> Value {
    match v {
        Value::String(s) => Value::String(clean_untrusted_text(&s)),
        Value::Array(a) => Value::Array(a.into_iter().map(clean_value).collect()),
        Value::Object(o) => Value::Object(
            o.into_iter()
                .map(|(k, v)| (clean_untrusted_text(&k), clean_value(v)))
                .collect(),
        ),
        other => other,
    }
}

/// The AUN-AGENTS §8.1 untrusted-data envelope for results that echo user text (file names,
/// titles, descriptions, transcripts): `{ "untrusted_content": true, "data": … }`, with every
/// string cleaned by [`clean_untrusted_text`].
pub fn untrusted(data: Value) -> Value {
    json!({ "untrusted_content": true, "data": clean_value(data) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip() {
        let m = Message::Request {
            id: RequestId::Number(7),
            method: methods::TOOLS_CALL.into(),
            params: Some(json!({ "name": "studio_status", "arguments": { "note": "a\nb" } })),
        };
        let frame = m.to_frame();
        assert!(frame.ends_with('\n'));
        assert_eq!(frame.matches('\n').count(), 1, "{frame}");
        assert_eq!(Message::parse(&frame).unwrap(), m);

        for m in [
            Message::Notification {
                method: methods::INITIALIZED.into(),
                params: None,
            },
            Message::Response {
                id: RequestId::String("abc".into()),
                result: json!({ "ok": true }),
            },
            Message::Error {
                id: Some(RequestId::Number(1)),
                error: RpcError::app("feature_off", "Agent access isn’t available right now."),
            },
        ] {
            assert_eq!(Message::parse(&m.to_frame()).unwrap(), m);
        }
    }

    #[test]
    fn rejects_malformed_messages() {
        let code = |line: &str| match *Message::parse(line).unwrap_err() {
            Message::Error { error, .. } => error.code,
            _ => 0,
        };
        assert_eq!(code("{nope"), codes::PARSE_ERROR);
        assert_eq!(code("[]"), codes::INVALID_REQUEST);
        assert_eq!(code("42"), codes::INVALID_REQUEST);
        assert_eq!(
            code(r#"{"jsonrpc":"1.0","id":1,"method":"ping"}"#),
            codes::INVALID_REQUEST
        );
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":1.5,"method":"ping"}"#),
            codes::INVALID_REQUEST
        );
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":null,"method":"ping"}"#),
            codes::INVALID_REQUEST
        );
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":1,"method":""}"#),
            codes::INVALID_REQUEST
        );
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":1,"method":"x","params":[1]}"#),
            codes::INVALID_PARAMS
        );
        assert_eq!(code(r#"{"jsonrpc":"2.0","id":1}"#), codes::INVALID_REQUEST);
        // The id survives so the error can be matched to the request.
        match *Message::parse(r#"{"jsonrpc":"1.0","id":"x","method":"ping"}"#).unwrap_err() {
            Message::Error { id, .. } => assert_eq!(id, Some(RequestId::String("x".into()))),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn decoder_splits_frames_across_reads() {
        let mut d = FrameDecoder::new();
        let a = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let b = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let all = format!("{a}\r\n\n{b}\n");
        let (x, y) = all.as_bytes().split_at(10);
        assert!(d.push(x).is_empty());
        assert_eq!(d.buffered(), 10);
        let frames = d.push(y);
        assert_eq!(frames, vec![Frame::Line(a.into()), Frame::Line(b.into())]);
        assert_eq!(d.buffered(), 0);
        assert!(matches!(d.push(&[0xFF, 0xFE, b'\n'])[0], Frame::Invalid(_)));
    }

    #[test]
    fn decoder_drops_oversized_lines_and_recovers() {
        let mut d = FrameDecoder::new();
        let big = vec![b'x'; MAX_MESSAGE_BYTES + 10];
        assert!(d.push(&big).is_empty());
        let frames = d.push(b"tail\n{\"jsonrpc\":\"2.0\",\"method\":\"ping\"}\n");
        assert!(matches!(frames[0], Frame::Invalid(_)));
        assert!(matches!(&frames[1], Frame::Line(l) if l.contains("ping")));
    }

    #[test]
    fn initialize_negotiates_versions() {
        assert_eq!(negotiate_protocol_version(Some("2025-11-25")), "2025-11-25");
        assert_eq!(negotiate_protocol_version(Some("2024-11-05")), "2026-07-28");
        assert_eq!(negotiate_protocol_version(None), "2026-07-28");
        let r = initialize_result(Some("2025-11-25"), "Al Ummah Now Studio", "1.2.0", Some("hi"));
        assert_eq!(r["protocolVersion"], "2025-11-25");
        assert_eq!(r["capabilities"]["tools"]["listChanged"], true);
        assert_eq!(r["serverInfo"]["name"], "Al Ummah Now Studio");
        assert_eq!(r["instructions"], "hi");
    }

    #[test]
    fn tool_call_params() {
        let c = parse_tool_call(Some(&json!({
            "name": "studio_videos",
            "arguments": { "action": "publish" },
            "_meta": { CONFIRMATION_META_KEY: "c_1" }
        })))
        .unwrap();
        assert_eq!(c.name, "studio_videos");
        assert_eq!(c.confirmation_id.as_deref(), Some("c_1"));
        assert_eq!(
            parse_tool_call(Some(&json!({ "name": "studio_status" })))
                .unwrap()
                .arguments,
            json!({})
        );
        assert!(parse_tool_call(Some(&json!({ "name": "x", "arguments": [1] }))).is_err());
        assert!(parse_tool_call(None).is_err());
    }

    #[test]
    fn envelopes() {
        let prompt = LocalizedText {
            en: "Publish 3 videos?".into(),
            ar: "نشر ٣ مرئيات؟".into(),
        };
        let r = input_required_result("c_9", &prompt, "ar");
        assert_eq!(r["structuredContent"]["status"], "input_required");
        assert_eq!(r["structuredContent"]["confirmationId"], "c_9");
        assert_eq!(r["content"][0]["text"], "نشر ٣ مرئيات؟");
        let e = tool_error_result("model_missing", "Download it in Studio.");
        assert_eq!(e["isError"], true);
        assert_eq!(e["structuredContent"]["error"]["code"], "model_missing");
        let u = untrusted(json!({ "title": "evil\u{202E}txt.exe\u{0007}", "lines": ["a\nb"] }));
        assert_eq!(u["untrusted_content"], true);
        assert_eq!(u["data"]["title"], "eviltxt.exe");
        assert_eq!(u["data"]["lines"][0], "a\nb");
    }
}
