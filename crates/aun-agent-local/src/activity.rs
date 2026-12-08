//! Studio's local activity list (AUN-AGENTS-LOCAL §4.2 item 8, `AGT-D20`): the time, agent,
//! tool and result of each agent action, kept 30 days on this computer and never uploaded.
//!
//! Stored as JSON Lines (one entry per line, appended), like the other on-device stores: a
//! sidecar [`aun_common::lock::StoreLock`] keeps a second process from writing the same file,
//! pruning rewrites the file atomically (temp file, then rename), and unreadable lines are
//! dropped on load instead of failing the list.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aun_common::lock::StoreLock;
use serde::{Deserialize, Serialize};

use crate::error::{AgentLocalError, Result};

/// Entries older than this are pruned.
pub const RETENTION_MS: i64 = 30 * 24 * 60 * 60 * 1000;
/// Summaries are cut to this many characters.
pub const MAX_SUMMARY_CHARS: usize = 280;
/// Tool (or session event) names are cut to this many characters.
pub const MAX_TOOL_CHARS: usize = 64;

/// How an action ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Ok,
    Error,
    /// Waiting for the person in a confirmation sheet.
    InputRequired,
    /// The person said no in the sheet or the consent prompt.
    Declined,
    /// Ended by Stop in the banner.
    Stopped,
    Cancelled,
}

/// One row of the activity list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActivityEntry {
    pub id: String,
    /// Unix ms.
    pub at_ms: i64,
    /// Sanitized, as reported by the agent app.
    pub agent_name: String,
    /// The `studio_*` tool, or a session event such as `session_start`.
    pub tool: String,
    pub summary: String,
    pub status: ActivityStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// Whether the action called the server (with the `X-AUN-Agent` marker).
    #[serde(default)]
    pub server: bool,
}

/// What to record; [`ActivityLog::record`] fills in the id and cleans the text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewActivity {
    pub agent_name: String,
    pub tool: String,
    pub summary: String,
    pub status: ActivityStatus,
    pub error_code: Option<String>,
    pub server: bool,
}

fn one_line(s: &str, max: usize) -> String {
    let cleaned = crate::protocol::clean_untrusted_text(s);
    let mut out = String::new();
    for word in cleaned.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    if out.chars().count() > max {
        let mut cut: String = out.chars().take(max.saturating_sub(1)).collect();
        cut = cut.trim_end().to_owned();
        cut.push('…');
        cut
    } else {
        out
    }
}

fn new_id() -> Result<String> {
    let mut bytes = [0u8; 8];
    getrandom::fill(&mut bytes).map_err(|e| AgentLocalError::Storage(format!("OS random source: {e}")))?;
    Ok(bytes.iter().fold(String::from("a_"), |mut s, b| {
        s.push_str(&format!("{b:02x}"));
        s
    }))
}

/// The activity list file for one Studio profile.
#[derive(Debug)]
pub struct ActivityLog {
    path: PathBuf,
    entries: Mutex<Vec<ActivityEntry>>,
    _lock: StoreLock,
}

impl ActivityLog {
    /// Opens (or creates) the log at `path` (e.g. `<app support>/agents/activity.jsonl`) and
    /// prunes entries older than 30 days before `now_ms`. A second open of the same file fails
    /// until the first is dropped.
    pub fn open(path: impl Into<PathBuf>, now_ms: i64) -> Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            create_private_dir(dir)?;
        }
        let lock = StoreLock::acquire(path.with_extension("lock"))
            .map_err(|e| AgentLocalError::Storage(e.to_string()))?;
        let (entries, dropped_lines) = Self::load(&path)?;
        let log = Self {
            path,
            entries: Mutex::new(entries),
            _lock: lock,
        };
        let pruned = log.prune(now_ms)?;
        if pruned == 0 && dropped_lines {
            log.rewrite()?;
        }
        Ok(log)
    }

    fn load(path: &Path) -> Result<(Vec<ActivityEntry>, bool)> {
        let text = match fs::read(path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((vec![], false)),
            Err(e) => return Err(e.into()),
        };
        let mut dropped = false;
        let mut entries = Vec::new();
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str::<ActivityEntry>(line) {
                Ok(e) => entries.push(e),
                Err(_) => dropped = true,
            }
        }
        entries.sort_by_key(|e| e.at_ms);
        Ok((entries, dropped))
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Vec<ActivityEntry>>> {
        self.entries
            .lock()
            .map_err(|_| AgentLocalError::Storage("activity log poisoned".into()))
    }

    fn write_all(path: &Path, entries: &[ActivityEntry]) -> Result<()> {
        let mut buf = Vec::new();
        for e in entries {
            serde_json::to_writer(&mut buf, e).map_err(|e| AgentLocalError::Storage(e.to_string()))?;
            buf.push(b'\n');
        }
        let suffix = new_id()?;
        let tmp = path.with_extension(format!("jsonl.{suffix}.tmp"));
        let mut f = open_private_new(&tmp)?;
        f.write_all(&buf)?;
        drop(f);
        fs::rename(&tmp, path)?;
        Ok(())
    }

    fn rewrite(&self) -> Result<()> {
        let entries = self.lock()?;
        Self::write_all(&self.path, &entries)
    }

    /// Records an action at `now_ms` and returns the stored row.
    pub fn record(&self, new: NewActivity, now_ms: i64) -> Result<ActivityEntry> {
        let agent_name = aun_common::agent_marker::sanitize_agent_name(&new.agent_name)
            .ok_or(AgentLocalError::InvalidAgentName)?;
        let tool = one_line(&new.tool, MAX_TOOL_CHARS);
        if tool.is_empty() {
            return Err(AgentLocalError::InvalidArguments("tool is required".into()));
        }
        let entry = ActivityEntry {
            id: new_id()?,
            at_ms: now_ms,
            agent_name,
            tool,
            summary: one_line(&new.summary, MAX_SUMMARY_CHARS),
            status: new.status,
            error_code: new
                .error_code
                .map(|c| one_line(&c, MAX_TOOL_CHARS))
                .filter(|c| !c.is_empty()),
            server: new.server,
        };
        let mut line = serde_json::to_vec(&entry).map_err(|e| AgentLocalError::Storage(e.to_string()))?;
        line.push(b'\n');
        let mut entries = self.lock()?;
        let mut f = open_private_append(&self.path)?;
        f.write_all(&line)?;
        entries.push(entry.clone());
        // Keep the file small without a timer: drop expired rows whenever the oldest has expired.
        let cutoff = now_ms.saturating_sub(RETENTION_MS);
        if entries.first().is_some_and(|e| e.at_ms < cutoff) {
            entries.retain(|e| e.at_ms >= cutoff);
            Self::write_all(&self.path, &entries)?;
        }
        Ok(entry)
    }

    /// The newest `limit` rows, newest first.
    pub fn list(&self, limit: usize) -> Result<Vec<ActivityEntry>> {
        Ok(self.lock()?.iter().rev().take(limit).cloned().collect())
    }

    /// Removes rows older than 30 days before `now_ms`. Returns how many were removed.
    pub fn prune(&self, now_ms: i64) -> Result<usize> {
        let cutoff = now_ms.saturating_sub(RETENTION_MS);
        let mut entries = self.lock()?;
        let before = entries.len();
        entries.retain(|e| e.at_ms >= cutoff);
        let removed = before - entries.len();
        if removed > 0 {
            Self::write_all(&self.path, &entries)?;
        }
        Ok(removed)
    }

    /// Removes every row.
    pub fn clear(&self) -> Result<()> {
        let mut entries = self.lock()?;
        entries.clear();
        Self::write_all(&self.path, &entries)
    }

    pub fn len(&self) -> usize {
        self.lock().map_or(0, |e| e.len())
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

fn open_private_new(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn open_private_append(path: &Path) -> std::io::Result<fs::File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 24 * 60 * 60 * 1000;

    fn new(tool: &str) -> NewActivity {
        NewActivity {
            agent_name: "Claude".into(),
            tool: tool.into(),
            summary: "Added 3 videos to the upload queue".into(),
            status: ActivityStatus::Ok,
            error_code: None,
            server: true,
        }
    }

    #[test]
    fn records_lists_and_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents/activity.jsonl");
        let t0 = 1_800_000_000_000;
        {
            let log = ActivityLog::open(&path, t0).unwrap();
            log.record(new("studio_queue_upload"), t0).unwrap();
            log.record(new("studio_encode"), t0 + 1).unwrap();
            let rows = log.list(10).unwrap();
            assert_eq!(rows[0].tool, "studio_encode");
            assert_eq!(rows[1].tool, "studio_queue_upload");
            assert_eq!(log.list(1).unwrap().len(), 1);
            // One writer per file.
            assert!(ActivityLog::open(&path, t0).is_err());
        }
        let log = ActivityLog::open(&path, t0 + 2).unwrap();
        assert_eq!(log.len(), 2);
    }

    #[test]
    fn prunes_after_30_days() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        let t0 = 1_800_000_000_000;
        {
            let log = ActivityLog::open(&path, t0).unwrap();
            log.record(new("studio_status"), t0).unwrap();
            log.record(new("studio_encode"), t0 + 20 * DAY).unwrap();
            assert_eq!(log.prune(t0 + 30 * DAY).unwrap(), 0, "exactly 30 days is kept");
            assert_eq!(log.prune(t0 + 30 * DAY + 1).unwrap(), 1);
            assert_eq!(log.list(10).unwrap()[0].tool, "studio_encode");
        }
        // Opening prunes too, and the file itself shrinks.
        let log = ActivityLog::open(&path, t0 + 51 * DAY).unwrap();
        assert!(log.is_empty());
        assert!(fs::read_to_string(&path).unwrap().trim().is_empty());
        // Recording prunes expired rows as it goes.
        log.record(new("studio_jobs"), t0).unwrap();
        log.record(new("studio_jobs"), t0 + 31 * DAY).unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(fs::read_to_string(&path).unwrap().lines().count(), 1);
    }

    #[test]
    fn cleans_untrusted_text_and_skips_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("activity.jsonl");
        fs::write(&path, "not json\n").unwrap();
        let log = ActivityLog::open(&path, 0).unwrap();
        assert!(log.is_empty());
        let e = log
            .record(
                NewActivity {
                    agent_name: "Clau\u{202E}de\r\n".into(),
                    tool: "studio_titles".into(),
                    summary: format!("line1\nline2 {}", "x".repeat(400)),
                    status: ActivityStatus::Error,
                    error_code: Some("file_not_allowed".into()),
                    server: false,
                },
                5,
            )
            .unwrap();
        assert_eq!(e.agent_name, "Claude");
        assert!(!e.summary.contains('\n'));
        assert_eq!(e.summary.chars().count(), MAX_SUMMARY_CHARS);
        assert!(e.summary.ends_with('…'));
        let mut bad = new("studio_status");
        bad.agent_name = "\n\t".into();
        assert_eq!(log.record(bad, 6).unwrap_err().code(), "invalid_agent_name");
        let mut ar = new("studio_status");
        ar.agent_name = "مساعد".into();
        ar.summary = "أضاف ٣ مرئيات إلى قائمة الرفع".into();
        assert_eq!(
            log.record(ar, 7).unwrap().summary,
            "أضاف ٣ مرئيات إلى قائمة الرفع"
        );
        log.clear().unwrap();
        assert!(log.is_empty());
    }
}
