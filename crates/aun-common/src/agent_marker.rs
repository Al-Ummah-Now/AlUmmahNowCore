//! The `X-AUN-Agent` marker (AUN-AGENTS-LOCAL §4.3, `AGT-D17`).
//!
//! When an agent session on this computer asked desktop Studio for an action, Studio adds
//! `X-AUN-Agent: <approved agent name>` to that server request, next to `X-AUN-Client`. The name
//! is reported by the agent app itself, so it is untrusted: [`sanitize_agent_name`] strips
//! anything that could forge a header, break a log line or spoof text direction before it is
//! shown in Studio's activity list or sent to the server.

/// The header name.
pub const AGENT_HEADER: &str = "X-AUN-Agent";

/// At most this many characters (Unicode scalar values) of an agent name are kept.
pub const MAX_AGENT_NAME_CHARS: usize = 64;

/// Characters that are not `char::is_control` but still must not reach a header or a label:
/// zero-width and joiner marks, directional marks, embeddings, overrides and isolates (bidi
/// spoofing), line and paragraph separators, the BOM, interlinear annotation marks and the
/// replacement/object marks.
pub fn is_invisible_or_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FEFF}'
            | '\u{FFA0}'
            | '\u{FFF9}'..='\u{FFFC}'
            | '\u{E0000}'..='\u{E007F}'
    )
}

/// Cleans an agent-reported name for display and for the `X-AUN-Agent` header.
///
/// Control characters (including CR, LF, tab, DEL and C1), invisible and bidi-override
/// characters are removed, runs of whitespace become one space, the result is trimmed and cut to
/// [`MAX_AGENT_NAME_CHARS`] characters. Letters in any script (Arabic included) are kept.
/// Returns `None` when nothing printable is left.
pub fn sanitize_agent_name(raw: &str) -> Option<String> {
    let mut out = String::with_capacity(raw.len().min(MAX_AGENT_NAME_CHARS * 4));
    let mut count = 0usize;
    let mut pending_space = false;
    for c in raw.chars() {
        if c.is_whitespace() {
            // CR/LF and tabs count as whitespace; they collapse into a single space at most.
            pending_space = count > 0;
            continue;
        }
        if c.is_control() || is_invisible_or_bidi(c) || (c as u32) & 0xFFFE == 0xFFFE {
            continue;
        }
        if pending_space {
            if count + 1 >= MAX_AGENT_NAME_CHARS {
                break;
            }
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        if count >= MAX_AGENT_NAME_CHARS {
            break;
        }
        out.push(c);
        count += 1;
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// The wire form of a sanitized name: visible ASCII is sent as is, and every other byte of the
/// UTF-8 encoding (and `%` itself) is percent-encoded, because HTTP header values are ASCII.
/// `Claude` stays `Claude`; `مساعد` becomes `%D9%85%D8%B3%D8%A7%D8%B9%D8%AF`. The server
/// percent-decodes it.
pub fn agent_header_value(sanitized: &str) -> String {
    let mut out = String::with_capacity(sanitized.len());
    for b in sanitized.bytes() {
        if (0x20..0x7F).contains(&b) && b != b'%' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_plain_names() {
        assert_eq!(sanitize_agent_name("Claude").as_deref(), Some("Claude"));
        assert_eq!(
            sanitize_agent_name("  Claude   Code  ").as_deref(),
            Some("Claude Code")
        );
    }

    #[test]
    fn strips_crlf_injection_and_controls() {
        assert_eq!(
            sanitize_agent_name("Claude\r\nAuthorization: Bearer x").as_deref(),
            Some("Claude Authorization: Bearer x")
        );
        assert_eq!(
            sanitize_agent_name("a\u{0}b\u{7F}c\u{9B}d").as_deref(),
            Some("abcd")
        );
        assert_eq!(sanitize_agent_name("\r\n\t "), None);
        assert_eq!(sanitize_agent_name(""), None);
    }

    #[test]
    fn strips_bidi_and_invisible_spoofing() {
        assert_eq!(
            sanitize_agent_name("Cl\u{202E}edua\u{200B}\u{FEFF}").as_deref(),
            Some("Cledua")
        );
        assert_eq!(sanitize_agent_name("\u{2066}\u{2069}\u{200F}"), None);
    }

    #[test]
    fn caps_at_64_chars() {
        let long = "x".repeat(200);
        assert_eq!(sanitize_agent_name(&long).map(|s| s.chars().count()), Some(64));
        let arabic = "مساعد".repeat(20);
        let s = sanitize_agent_name(&arabic).unwrap_or_default();
        assert_eq!(s.chars().count(), 64);
        // A space is never left dangling at the cut.
        let spaced = format!("{} tail", "y".repeat(63));
        assert_eq!(sanitize_agent_name(&spaced), Some("y".repeat(63)));
    }

    #[test]
    fn keeps_arabic_and_encodes_it_for_the_header() {
        let s = sanitize_agent_name(" مساعد  الاستوديو ").unwrap_or_default();
        assert_eq!(s, "مساعد الاستوديو");
        let v = agent_header_value(&s);
        assert!(v.is_ascii());
        assert!(v.starts_with("%D9%85"));
        assert_eq!(agent_header_value("Claude 100%"), "Claude 100%25");
    }
}
