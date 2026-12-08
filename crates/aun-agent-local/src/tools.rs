//! The canonical `studio_*` tool list (`schema/tools.json`, AUN-AGENTS-LOCAL §5).
//!
//! Studio owns the tool list: on connect, `aun` asks for `tools/list` and Studio answers with the
//! tools its OS build supports, localized. The file is embedded here once so Windows, Linux and
//! Mac Studio serve the same names and schemas.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::error::{AgentLocalError, Result};

/// The raw catalog file.
pub const TOOLS_JSON: &str = include_str!("../schema/tools.json");

/// Tool names are at most this long (MCP clients cap names at 64).
pub const MAX_TOOL_NAME_LEN: usize = 64;

/// Text in English and Arabic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalizedText {
    pub en: String,
    pub ar: String,
}

impl LocalizedText {
    /// The Arabic text for `ar`/`ar-*` locales, English otherwise.
    pub fn get(&self, locale: &str) -> &str {
        let l = locale.trim().to_ascii_lowercase();
        if l == "ar" || l.starts_with("ar-") || l.starts_with("ar_") {
            &self.ar
        } else {
            &self.en
        }
    }
}

/// Whether and how a tool calls the server (with Studio's own sign-in, `AGT-D17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerUse {
    /// Local only: recorded only in Studio's activity list.
    None,
    /// Reads from the server.
    Read,
    /// Writes to the server (marked with `X-AUN-Agent`).
    Write,
    /// Writes only for some arguments (e.g. export straight into the upload queue).
    Optional,
}

/// One `studio_*` tool.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDef {
    pub name: String,
    /// The Studio capability the tool needs; `tools/list` leaves the tool out when the OS build
    /// doesn't have it.
    pub capability: String,
    pub server: ServerUse,
    pub title: LocalizedText,
    pub description: LocalizedText,
    pub read_only: bool,
    pub destructive: bool,
    /// The tool can return `input_required` while Studio asks the person in a sheet.
    pub requires_confirmation: bool,
    /// JSON Schema 2020-12.
    pub input_schema: Value,
}

/// The parsed catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    pub version: u32,
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub reserved: Vec<String>,
    pub tools: Vec<ToolDef>,
}

impl Catalog {
    /// The embedded catalog (parsed once).
    pub fn embedded() -> Result<&'static Catalog> {
        static CATALOG: OnceLock<std::result::Result<Catalog, String>> = OnceLock::new();
        CATALOG
            .get_or_init(|| serde_json::from_str(TOOLS_JSON).map_err(|e| e.to_string()))
            .as_ref()
            .map_err(|e| AgentLocalError::Storage(format!("tools.json: {e}")))
    }

    pub fn tool(&self, name: &str) -> Option<&ToolDef> {
        self.tools.iter().find(|t| t.name == name)
    }

    /// The tools whose capability is in `capabilities`, in catalog order.
    pub fn available<'a>(&'a self, capabilities: &'a [String]) -> impl Iterator<Item = &'a ToolDef> + 'a {
        self.tools
            .iter()
            .filter(move |t| capabilities.iter().any(|c| c == &t.capability))
    }

    /// The MCP `tools/list` result for this OS build, localized for `locale`.
    pub fn tools_list_result(&self, locale: &str, capabilities: &[String]) -> Value {
        let tools: Vec<Value> = self
            .available(capabilities)
            .map(|t| {
                json!({
                    "name": t.name,
                    "title": t.title.get(locale),
                    "description": t.description.get(locale),
                    "inputSchema": t.input_schema,
                    "annotations": {
                        "title": t.title.get(locale),
                        "readOnlyHint": t.read_only,
                        "destructiveHint": t.destructive,
                        "openWorldHint": t.server != ServerUse::None,
                    },
                    "_meta": {
                        "net.alummahnow/requiresConfirmation": t.requires_confirmation,
                        "net.alummahnow/capability": t.capability,
                    },
                })
            })
            .collect();
        json!({ "tools": tools })
    }

    /// Checks a `tools/call` before Studio runs it: the tool exists and is available on this
    /// computer, and `arguments` is an object whose keys and required keys match the tool's
    /// top-level schema, with the right JSON type for each. Studio validates deeper values
    /// itself; this keeps unknown or missing arguments out of every app the same way.
    pub fn check_call(&self, name: &str, arguments: &Value, capabilities: &[String]) -> Result<&ToolDef> {
        let tool = self
            .tool(name)
            .filter(|t| capabilities.iter().any(|c| c == &t.capability))
            .ok_or_else(|| AgentLocalError::UnknownTool(name.to_owned()))?;
        let empty = Map::new();
        let args = match arguments {
            Value::Object(m) => m,
            Value::Null => &empty,
            _ => {
                return Err(AgentLocalError::InvalidArguments(
                    "arguments must be an object".into(),
                ));
            }
        };
        let schema = &tool.input_schema;
        let props = schema.get("properties").and_then(Value::as_object);
        for req in schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !args.contains_key(req) {
                return Err(AgentLocalError::InvalidArguments(format!("missing {req}")));
            }
        }
        for (key, value) in args {
            let Some(prop) = props.and_then(|p| p.get(key)) else {
                return Err(AgentLocalError::InvalidArguments(format!(
                    "unknown argument {key}"
                )));
            };
            check_value(key, prop, value)?;
        }
        Ok(tool)
    }

    /// Tool names by capability (for `studio_status` and docs).
    pub fn by_capability(&self) -> BTreeMap<&str, Vec<&str>> {
        let mut out: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for t in &self.tools {
            out.entry(t.capability.as_str())
                .or_default()
                .push(t.name.as_str());
        }
        out
    }
}

/// Shallow checks of one argument against its property schema: `type`, `enum`, `const`,
/// string `maxLength`/`pattern`-free bounds, integer bounds and array `maxItems`.
fn check_value(key: &str, prop: &Value, value: &Value) -> Result<()> {
    let bad = |why: &str| Err(AgentLocalError::InvalidArguments(format!("{key}: {why}")));
    if let Some(t) = prop.get("type").and_then(Value::as_str) {
        let ok = match t {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "number" => value.is_number(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            "null" => value.is_null(),
            _ => true,
        };
        if !ok {
            return bad(&format!("expected {t}"));
        }
    }
    if let Some(allowed) = prop.get("enum").and_then(Value::as_array)
        && !allowed.contains(value)
    {
        return bad("not an allowed value");
    }
    if let Some(s) = value.as_str() {
        let len = s.chars().count() as u64;
        if prop
            .get("maxLength")
            .and_then(Value::as_u64)
            .is_some_and(|m| len > m)
        {
            return bad("too long");
        }
        if prop
            .get("minLength")
            .and_then(Value::as_u64)
            .is_some_and(|m| len < m)
        {
            return bad("too short");
        }
    }
    if let Some(n) = value.as_i64() {
        if prop.get("minimum").and_then(Value::as_i64).is_some_and(|m| n < m) {
            return bad("too small");
        }
        if prop.get("maximum").and_then(Value::as_i64).is_some_and(|m| n > m) {
            return bad("too large");
        }
    }
    if let Some(a) = value.as_array() {
        let len = a.len() as u64;
        if prop
            .get("maxItems")
            .and_then(Value::as_u64)
            .is_some_and(|m| len > m)
        {
            return bad("too many items");
        }
        if prop
            .get("minItems")
            .and_then(Value::as_u64)
            .is_some_and(|m| len < m)
        {
            return bad("too few items");
        }
    }
    Ok(())
}

/// Whether `name` is a well-formed Studio tool name: `studio_` then snake_case, ≤ 64 bytes.
pub fn is_valid_tool_name(name: &str) -> bool {
    name.len() <= MAX_TOOL_NAME_LEN
        && name.starts_with("studio_")
        && name.len() > "studio_".len()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        && !name.ends_with('_')
        && !name.contains("__")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all_caps(c: &Catalog) -> Vec<String> {
        c.capabilities.clone()
    }

    #[test]
    fn embedded_catalog_parses() {
        let c = Catalog::embedded().unwrap();
        assert_eq!(c.version, 1);
        assert!(c.tools.len() >= 21);
    }

    #[test]
    fn names_are_unique_prefixed_snake_case() {
        let c = Catalog::embedded().unwrap();
        let mut seen = std::collections::HashSet::new();
        for t in &c.tools {
            assert!(is_valid_tool_name(&t.name), "{}", t.name);
            assert!(seen.insert(&t.name), "duplicate {}", t.name);
            assert!(!t.name.starts_with("studio_live_"), "{} is reserved", t.name);
        }
        assert!(!is_valid_tool_name("aun_whoami"));
        assert!(!is_valid_tool_name("studio_"));
        assert!(!is_valid_tool_name("studio_Upload"));
        assert!(!is_valid_tool_name(&format!("studio_{}", "x".repeat(60))));
    }

    #[test]
    fn spec_tools_are_all_present() {
        let c = Catalog::embedded().unwrap();
        for name in [
            "studio_status",
            "studio_list_media",
            "studio_queue_upload",
            "studio_uploads",
            "studio_encode",
            "studio_pre_encode",
            "studio_jobs",
            "studio_editor_open",
            "studio_editor_apply",
            "studio_editor_undo",
            "studio_editor_redo",
            "studio_editor_export",
            "studio_titles",
            "studio_transcribe_on_device",
            "studio_captions_edit",
            "studio_captions_file",
            "studio_thumbnail_from_frame",
            "studio_analytics_export",
            "studio_videos",
            "studio_playlists",
            "studio_captions_publish",
        ] {
            assert!(c.tool(name).is_some(), "{name} missing");
        }
    }

    #[test]
    fn capabilities_are_declared_and_used() {
        let c = Catalog::embedded().unwrap();
        for t in &c.tools {
            assert!(
                c.capabilities.contains(&t.capability),
                "{} has unknown capability",
                t.name
            );
        }
        for cap in &c.capabilities {
            assert!(c.tools.iter().any(|t| &t.capability == cap), "{cap} unused");
        }
    }

    #[test]
    fn every_tool_has_english_and_arabic_text() {
        let c = Catalog::embedded().unwrap();
        let has_arabic = |s: &str| s.chars().any(|ch| ('\u{0600}'..='\u{06FF}').contains(&ch));
        // Arabic copy uses Arabic-Indic digits; ASCII digits may only appear inside Latin
        // tokens kept as written (MP4, UTF-8).
        let stray_digit = |s: &str| {
            s.split(|ch: char| ch.is_whitespace() || "()«»،.,:;".contains(ch))
                .any(|tok| {
                    tok.chars().any(|ch| ch.is_ascii_digit())
                        && !tok.chars().any(|ch| ch.is_ascii_alphabetic())
                })
        };
        for t in &c.tools {
            for text in [&t.title, &t.description] {
                assert!(!text.en.trim().is_empty(), "{} en", t.name);
                assert!(!text.ar.trim().is_empty(), "{} ar", t.name);
                assert!(has_arabic(&text.ar), "{} ar is not Arabic", t.name);
                assert!(!has_arabic(&text.en), "{} en has Arabic", t.name);
                assert!(
                    !stray_digit(&text.ar),
                    "{} ar has ASCII digits: {}",
                    t.name,
                    text.ar
                );
            }
            assert!(t.title.en.chars().count() <= 60, "{} title too long", t.name);
        }
    }

    #[test]
    fn annotations_are_consistent() {
        let c = Catalog::embedded().unwrap();
        for t in &c.tools {
            assert!(!(t.read_only && t.destructive), "{}", t.name);
            if t.destructive {
                assert!(
                    t.requires_confirmation,
                    "{} destructive without confirmation",
                    t.name
                );
            }
        }
        assert!(c.tool("studio_status").unwrap().read_only);
        assert!(c.tool("studio_videos").unwrap().requires_confirmation);
        assert!(c.tool("studio_queue_upload").unwrap().requires_confirmation);
    }

    #[test]
    fn input_schemas_are_closed_objects() {
        let c = Catalog::embedded().unwrap();
        for t in &c.tools {
            let s = &t.input_schema;
            assert_eq!(s["type"], "object", "{}", t.name);
            assert_eq!(s["additionalProperties"], false, "{}", t.name);
            assert_eq!(
                s["$schema"], "https://json-schema.org/draft/2020-12/schema",
                "{}",
                t.name
            );
            let props = s["properties"].as_object().unwrap();
            for r in s.get("required").and_then(Value::as_array).into_iter().flatten() {
                assert!(
                    props.contains_key(r.as_str().unwrap()),
                    "{} requires unknown {r}",
                    t.name
                );
            }
        }
    }

    #[test]
    fn tools_list_filters_by_capability_and_localizes() {
        let c = Catalog::embedded().unwrap();
        let caps = vec!["session".to_owned(), "upload".to_owned()];
        let list = c.tools_list_result("ar-EG", &caps);
        let tools = list["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"studio_status"));
        assert!(names.contains(&"studio_queue_upload"));
        assert!(!names.contains(&"studio_editor_open"));
        assert_eq!(tools[0]["title"], "حالة الاستوديو");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        let en = c.tools_list_result("en-US", &all_caps(c));
        assert_eq!(en["tools"].as_array().unwrap().len(), c.tools.len());
        assert_eq!(en["tools"][0]["title"], "Studio status");
        assert!(
            c.tools_list_result("en", &[])["tools"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn check_call_validates_top_level_arguments() {
        let c = Catalog::embedded().unwrap();
        let caps = all_caps(c);
        let h = format!("m_{}", "a".repeat(32));
        assert!(c.check_call("studio_status", &Value::Null, &caps).is_ok());
        assert!(c.check_call("studio_status", &json!({}), &caps).is_ok());
        assert_eq!(
            c.check_call("studio_status", &json!([]), &caps)
                .unwrap_err()
                .code(),
            "invalid_arguments"
        );
        assert_eq!(
            c.check_call("studio_nope", &json!({}), &caps).unwrap_err().code(),
            "unknown_tool"
        );
        assert_eq!(
            c.check_call("studio_encode", &json!({ "handle": h }), &["session".into()])
                .unwrap_err()
                .code(),
            "unknown_tool"
        );
        assert!(
            c.check_call("studio_encode", &json!({ "handle": h }), &caps)
                .is_ok()
        );
        assert!(c.check_call("studio_encode", &json!({}), &caps).is_err());
        assert!(
            c.check_call(
                "studio_encode",
                &json!({ "handle": h, "path": "/etc/passwd" }),
                &caps
            )
            .is_err()
        );
        assert!(
            c.check_call("studio_encode", &json!({ "handle": 7 }), &caps)
                .is_err()
        );
        assert!(
            c.check_call("studio_encode", &json!({ "handle": h, "codec": "av1" }), &caps)
                .is_err()
        );
        assert!(
            c.check_call("studio_editor_undo", &json!({ "steps": 201 }), &caps)
                .is_err()
        );
        assert!(
            c.check_call("studio_editor_undo", &json!({ "steps": 3 }), &caps)
                .is_ok()
        );
    }
}
