//! `schema/tools.json` is valid JSON Schema 2020-12 and its examples validate.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use aun_agent_local::{Catalog, TOOLS_JSON};
use serde_json::{Value, json};

#[test]
fn every_input_schema_is_valid_2020_12() {
    let c = Catalog::embedded().unwrap();
    for t in &c.tools {
        assert!(
            jsonschema::meta::is_valid(&t.input_schema),
            "{} inputSchema is not a valid JSON Schema",
            t.name
        );
        jsonschema::draft202012::new(&t.input_schema).unwrap_or_else(|e| panic!("{}: {e}", t.name));
    }
}

#[test]
fn file_is_stable_pretty_json() {
    let v: Value = serde_json::from_str(TOOLS_JSON).unwrap();
    assert!(TOOLS_JSON.trim_end().ends_with('}'));
    assert!(TOOLS_JSON.ends_with('\n'));
    assert_eq!(v["version"], 1);
}

fn validator(name: &str) -> jsonschema::Validator {
    let c = Catalog::embedded().unwrap();
    jsonschema::draft202012::new(&c.tool(name).unwrap().input_schema).unwrap()
}

#[test]
fn example_calls_validate() {
    let h = format!("m_{}", "0123456789abcdef".repeat(2));
    let ok = [
        ("studio_status", json!({})),
        (
            "studio_queue_upload",
            json!({ "channel_id": "ch1", "items": [{ "handle": h, "title": "درس الجمعة", "title_localized": { "ar": "درس", "en": "Lesson" } }], "pre_encode": true }),
        ),
        (
            "studio_editor_apply",
            json!({ "ops": [{ "op": "split", "clip_id": "c1", "at_ms": 1000 }, { "op": "append", "handle": h }] }),
        ),
        (
            "studio_titles",
            json!({ "action": "add", "style": "bar", "lines": [{ "text": "الشيخ", "lang": "ar" }, { "text": "Sheikh", "lang": "en" }], "start_ms": 0, "duration_ms": 4000 }),
        ),
        (
            "studio_captions_file",
            json!({ "action": "import", "handle": h, "format": "srt", "language": "ar" }),
        ),
        (
            "studio_analytics_export",
            json!({ "channel_id": "ch1", "from": "2026-11-01", "to": "2026-11-30" }),
        ),
        (
            "studio_videos",
            json!({ "action": "schedule", "channel_id": "ch1", "video_ids": ["v1"], "publish_at": "2026-12-11T12:00:00Z" }),
        ),
    ];
    for (name, args) in ok {
        let v = validator(name);
        assert!(
            v.is_valid(&args),
            "{name}: {:?}",
            v.iter_errors(&args).map(|e| e.to_string()).collect::<Vec<_>>()
        );
    }
    let bad = [
        ("studio_status", json!({ "x": 1 })),
        ("studio_encode", json!({ "handle": "/Users/me/secret.mp4" })),
        (
            "studio_editor_apply",
            json!({ "ops": [{ "op": "split", "clip_id": "c1" }] }),
        ),
        (
            "studio_editor_apply",
            json!({ "ops": [{ "op": "rm_rf", "clip_id": "c1" }] }),
        ),
        (
            "studio_analytics_export",
            json!({ "channel_id": "ch1", "from": "Nov 1", "to": "2026-11-30" }),
        ),
        ("studio_editor_export", json!({ "output_name": "../../etc/x" })),
        ("studio_queue_upload", json!({ "channel_id": "ch1", "items": [] })),
    ];
    for (name, args) in bad {
        assert!(!validator(name).is_valid(&args), "{name} accepted {args}");
    }
}
