//! Runtime-agnostic normalized transcript events and deterministic reduction stats.

use std::collections::BTreeSet;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::Runtime;

/// Caps for deterministic reduction across runtimes.
#[derive(Debug, Clone, Copy)]
pub struct ReduceOptions {
    pub max_tool_input_chars: usize,
    pub max_tool_output_chars: usize,
    /// Replace large file bodies (`content`, `newString`, ...) with their char count.
    pub compact_file_bodies: bool,
}

impl Default for ReduceOptions {
    fn default() -> Self {
        Self {
            max_tool_input_chars: 280,
            max_tool_output_chars: 400,
            compact_file_bodies: true,
        }
    }
}

impl ReduceOptions {
    /// No display truncation: what a snapshot that may become the only copy keeps.
    pub fn snapshot() -> Self {
        Self {
            max_tool_input_chars: usize::MAX,
            max_tool_output_chars: usize::MAX,
            compact_file_bodies: false,
        }
    }
}

/// Complete reduced digest of a single session's transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Digest {
    pub runtime: Runtime,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    pub stats: ReductionStats,
    pub events: Vec<Event>,
}

/// Accounting of what was kept, dropped, and truncated so a consumer knows what it is missing.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReductionStats {
    pub raw_bytes: usize,
    pub reduced_bytes: usize,
    pub messages_read: usize,
    pub reasoning_dropped: usize,
    pub reasoning_bytes: usize,
    pub idle_dropped: usize,
    pub system_dropped: usize,
    pub meta_dropped: usize,
    pub tool_inputs_truncated: usize,
    pub tool_outputs_truncated: usize,
}

impl ReductionStats {
    /// Percentage of raw bytes removed by deterministic reduction.
    pub fn reduction_percent(&self) -> f64 {
        if self.raw_bytes == 0 || self.reduced_bytes >= self.raw_bytes {
            return 0.0;
        }
        ((self.raw_bytes - self.reduced_bytes) as f64 / self.raw_bytes as f64) * 100.0
    }
}

/// One normalized timeline event from any runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ts: Option<DateTime<Utc>>,
    pub kind: EventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    User,
    Peer,
    Synthetic,
    Assistant,
    ToolCall,
    Compaction,
    LocationSwitch,
    Error,
}

impl EventKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::User => "USER",
            Self::Peer => "PEER",
            Self::Synthetic => "SYNTHETIC",
            Self::Assistant => "ASSISTANT",
            Self::ToolCall => "TOOL",
            Self::Compaction => "COMPACTION",
            Self::LocationSwitch => "LOCATION",
            Self::Error => "ERROR",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolEvent {
    pub name: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ToolEvent {
    /// Whether the call ended in failure, was cancelled, or never finished.
    pub fn failed(&self) -> bool {
        self.error.is_some()
            || self.status.contains("error")
            || self.status.contains("fail")
            || self.status.contains("cancel")
    }
}

/// Counts-only view of a digest, for `session transcript --stat`.
#[derive(Debug, Serialize)]
pub struct DigestSummary {
    pub session_id: String,
    pub runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub events: usize,
    pub user: usize,
    pub assistant: usize,
    pub tool_calls: usize,
    pub failed_tools: usize,
    pub errors: usize,
    pub compactions: usize,
    pub other: usize,
    pub files: usize,
    pub reduced_bytes: usize,
}

impl Digest {
    /// Counts what is in the (possibly filtered) event list, without any payload text.
    pub fn summary(&self) -> DigestSummary {
        let mut summary = DigestSummary {
            session_id: self.session_id.clone(),
            runtime: self.runtime,
            title: self.title.clone(),
            events: self.events.len(),
            user: 0,
            assistant: 0,
            tool_calls: 0,
            failed_tools: 0,
            errors: 0,
            compactions: 0,
            other: 0,
            files: 0,
            reduced_bytes: 0,
        };
        let mut files = BTreeSet::new();
        for event in &self.events {
            summary.reduced_bytes += serde_json::to_vec(event).map(|v| v.len()).unwrap_or(0);
            match event.kind {
                EventKind::User => summary.user += 1,
                EventKind::Assistant => summary.assistant += 1,
                EventKind::ToolCall => {
                    summary.tool_calls += 1;
                    if let Some(tool) = &event.tool {
                        if tool.failed() {
                            summary.failed_tools += 1;
                        }
                        files.extend(tool.paths.iter().cloned());
                    }
                }
                EventKind::Error => summary.errors += 1,
                EventKind::Compaction => summary.compactions += 1,
                _ => summary.other += 1,
            }
        }
        summary.files = files.len();
        summary
    }
}

/// Char-safe truncation returning `(text, was_truncated)`.
pub fn truncate_chars(value: &str, max_chars: usize) -> (String, bool) {
    if max_chars == 0 {
        return (String::new(), !value.is_empty());
    }
    let mut chars = value.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    let remaining = chars.count();
    if remaining > 0 {
        (format!("{head}…(+{remaining} chars)"), true)
    } else {
        (head, false)
    }
}

pub fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}

pub fn extract_command(input: &Value) -> Option<String> {
    for key in ["command", "CommandLine"] {
        if let Some(cmd) = non_empty_str(input.get(key)) {
            return Some(cmd.to_owned());
        }
    }
    None
}

pub fn extract_paths(input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for key in [
        "path",
        "filePath",
        "Path",
        "TargetFile",
        "AbsolutePath",
        "DirectoryPath",
    ] {
        if let Some(path) = non_empty_str(input.get(key))
            && !paths.iter().any(|existing| existing == path)
        {
            paths.push(path.to_owned());
        }
    }
    paths
}

pub fn summarize_input(
    input: &Value,
    max_chars: usize,
    compact_file_bodies: bool,
    stats: &mut ReductionStats,
) -> Option<String> {
    let Value::Object(map) = input else {
        let raw = input.to_string();
        if raw == "null" {
            return None;
        }
        let (short, truncated) = truncate_chars(&raw, max_chars);
        if truncated {
            stats.tool_inputs_truncated += 1;
        }
        return Some(short);
    };

    if map.is_empty() {
        return None;
    }

    // Replace large file-body fields with a char count so write/edit calls don't embed
    // entire source files into the reduced timeline.
    let mut compact = serde_json::Map::with_capacity(map.len());
    for (key, value) in map {
        if compact_file_bodies
            && matches!(
                key.as_str(),
                "content"
                    | "Content"
                    | "newString"
                    | "oldString"
                    | "Replacement"
                    | "Target"
                    | "CodeContent"
            )
            && let Some(text) = value.as_str()
            && text.len() > 80
        {
            stats.tool_inputs_truncated += 1;
            compact.insert(
                key.clone(),
                Value::String(format!("<{} chars>", text.chars().count())),
            );
            continue;
        }
        compact.insert(key.clone(), value.clone());
    }

    let serialized = Value::Object(compact).to_string();
    let (short, truncated) = truncate_chars(&serialized, max_chars);
    if truncated {
        stats.tool_inputs_truncated += 1;
    }
    Some(short)
}

/// Deterministic 64-bit FNV-1a fingerprint over raw bytes.
pub fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Deterministic 64-bit FNV-1a content fingerprint for cursor verification across runs.
pub fn event_hash(event: &Event) -> String {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    fn feed(state: &mut u64, bytes: &[u8]) {
        for &b in bytes {
            *state ^= u64::from(b);
            *state = state.wrapping_mul(PRIME);
        }
        *state ^= 0xff;
        *state = state.wrapping_mul(PRIME);
    }

    let mut hash = OFFSET;
    feed(&mut hash, event.id.as_bytes());
    feed(&mut hash, event.kind.label().as_bytes());
    if let Some(text) = &event.text {
        feed(&mut hash, text.as_bytes());
    }
    if let Some(tool) = &event.tool {
        feed(&mut hash, tool.name.as_bytes());
        feed(&mut hash, tool.status.as_bytes());
        if let Some(cmd) = &tool.command {
            feed(&mut hash, cmd.as_bytes());
        }
        for path in &tool.paths {
            feed(&mut hash, path.as_bytes());
        }
        if let Some(input) = &tool.input {
            feed(&mut hash, input.as_bytes());
        }
        if let Some(output) = &tool.output {
            feed(&mut hash, output.as_bytes());
        }
        if let Some(error) = &tool.error {
            feed(&mut hash, error.as_bytes());
        }
    }
    format!("{hash:016x}")
}

#[derive(Debug, Clone)]
pub struct Watermark {
    pub event_id: String,
    pub event_hash: String,
    pub events_seen: usize,
}

#[derive(Debug, Clone)]
pub struct DeltaSlice {
    pub total_events: usize,
    pub skipped_events: usize,
    pub cursor_reset: bool,
    pub watermark: Option<Watermark>,
    pub digest: Digest,
}

#[derive(Debug, Clone, Serialize)]
pub struct HopDelta {
    pub seq: u32,
    pub total_events: usize,
    pub skipped_events: usize,
    pub cursor_reset: bool,
    pub digest: Digest,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentDigest {
    pub agent_id: String,
    pub agent_name: String,
    pub target_runtime: String,
    pub target_session_id: String,
    pub total_unseen_events: usize,
    pub hops: Vec<HopDelta>,
}

/// Slices a reduced `Digest` to only events unseen since `cursor = (last_event_id, last_event_hash)`.
///
/// If the previous cursor event vanished or changed (e.g. after compaction/rewriting),
/// slices from the newest `Compaction` event onward (inclusive) or resets from the start
/// with `cursor_reset = true` so history is never silently skipped.
pub fn slice_delta(mut digest: Digest, cursor: Option<(&str, &str)>) -> DeltaSlice {
    let total_events = digest.events.len();
    let watermark = event_watermark(&digest.events);

    let (start_idx, cursor_reset) = match cursor {
        None => (0, false),
        Some((last_id, last_hash)) => {
            if let Some(pos) = digest.events.iter().position(|e| e.id == last_id) {
                if event_hash(&digest.events[pos]) == last_hash {
                    (pos + 1, false)
                } else {
                    (fallback_compaction_start(&digest.events[..=pos]), true)
                }
            } else {
                (fallback_compaction_start(&digest.events), true)
            }
        }
    };

    if start_idx > 0 {
        digest.events = digest.events.split_off(start_idx);
    }

    DeltaSlice {
        total_events,
        skipped_events: start_idx,
        cursor_reset,
        watermark,
        digest,
    }
}

/// Cursor watermark for a reduced timeline: the last event and its fingerprint.
pub fn event_watermark(events: &[Event]) -> Option<Watermark> {
    let last = events.last()?;
    Some(Watermark {
        event_id: last.id.clone(),
        event_hash: event_hash(last),
        events_seen: events.len(),
    })
}

fn fallback_compaction_start(events: &[Event]) -> usize {
    events
        .iter()
        .rposition(|e| e.kind == EventKind::Compaction)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_chars_is_utf8_safe_and_reports_remaining() {
        assert_eq!(truncate_chars("hello", 10), ("hello".to_owned(), false));
        assert_eq!(
            truncate_chars("héllo wörld", 5),
            ("héllo…(+6 chars)".to_owned(), true)
        );
        assert_eq!(truncate_chars("abc", 0), (String::new(), true));
        assert_eq!(truncate_chars("", 0), (String::new(), false));
    }

    #[test]
    fn reduction_percent_handles_zero_and_growth() {
        let stats = ReductionStats {
            raw_bytes: 1000,
            reduced_bytes: 250,
            ..Default::default()
        };
        assert!((stats.reduction_percent() - 75.0).abs() < 1e-6);
        assert_eq!(ReductionStats::default().reduction_percent(), 0.0);
    }

    fn text_event(id: &str, kind: EventKind, text: &str) -> Event {
        Event {
            id: id.to_owned(),
            ts: None,
            kind,
            text: Some(text.to_owned()),
            tool: None,
        }
    }

    fn make_digest(events: Vec<Event>) -> Digest {
        Digest {
            runtime: Runtime::OpenCode,
            session_id: "ses_test".to_owned(),
            title: None,
            workspace: None,
            stats: ReductionStats::default(),
            events,
        }
    }

    #[test]
    fn summary_counts_kinds_failures_and_files() {
        let tool = |id: &str, status: &str, paths: &[&str]| Event {
            id: id.to_owned(),
            ts: None,
            kind: EventKind::ToolCall,
            text: None,
            tool: Some(ToolEvent {
                name: "edit".to_owned(),
                status: status.to_owned(),
                command: None,
                paths: paths.iter().map(|p| (*p).to_owned()).collect(),
                input: None,
                output: None,
                error: (status == "error").then(|| "boom".to_owned()),
            }),
        };
        let digest = make_digest(vec![
            text_event("e1", EventKind::User, "hi"),
            text_event("e2", EventKind::Assistant, "hello"),
            tool("t1", "completed", &["/a.rs", "/b.rs"]),
            tool("t2", "error", &["/a.rs"]),
            text_event("e3", EventKind::Compaction, "summary"),
            text_event("e4", EventKind::Error, "failed"),
        ]);

        let summary = digest.summary();
        assert_eq!(summary.events, 6);
        assert_eq!(summary.user, 1);
        assert_eq!(summary.assistant, 1);
        assert_eq!(summary.tool_calls, 2);
        assert_eq!(summary.failed_tools, 1);
        assert_eq!(summary.compactions, 1);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.files, 2);
        assert!(summary.reduced_bytes > 0);
    }

    #[test]
    fn digest_round_trips_through_json_with_omitted_optionals() {
        let digest = make_digest(vec![Event {
            id: "t1".to_owned(),
            ts: None,
            kind: EventKind::ToolCall,
            text: None,
            tool: Some(ToolEvent {
                name: "edit".to_owned(),
                status: "completed".to_owned(),
                command: None,
                paths: Vec::new(),
                input: None,
                output: None,
                error: None,
            }),
        }]);

        let json = serde_json::to_vec(&digest).expect("serialize");
        let back: Digest = serde_json::from_slice(&json).expect("deserialize");

        assert_eq!(back.events.len(), 1);
        assert!(back.events[0].tool.as_ref().expect("tool").paths.is_empty());
        assert!(back.events[0].text.is_none());
    }

    #[test]
    fn slice_delta_advances_cleanly_and_returns_empty_on_second_pass() {
        let ev1 = text_event("e1", EventKind::User, "hello");
        let ev2 = text_event("e2", EventKind::Assistant, "hi");
        let ev3 = text_event("e3", EventKind::User, "next");

        let first = slice_delta(make_digest(vec![ev1.clone(), ev2.clone()]), None);
        assert_eq!(first.digest.events.len(), 2);
        assert_eq!(first.skipped_events, 0);
        assert!(!first.cursor_reset);
        let wm = first.watermark.expect("watermark");
        assert_eq!(wm.event_id, "e2");

        // Re-running at same state yields empty delta.
        let second = slice_delta(
            make_digest(vec![ev1.clone(), ev2.clone()]),
            Some((&wm.event_id, &wm.event_hash)),
        );
        assert!(second.digest.events.is_empty());
        assert_eq!(second.skipped_events, 2);
        assert!(!second.cursor_reset);

        // Appending e3 yields only e3.
        let third = slice_delta(
            make_digest(vec![ev1, ev2, ev3]),
            Some((&wm.event_id, &wm.event_hash)),
        );
        assert_eq!(third.digest.events.len(), 1);
        assert_eq!(third.digest.events[0].id, "e3");
        assert!(!third.cursor_reset);
    }

    #[test]
    fn slice_delta_resumes_from_compaction_if_cursor_disappears() {
        let comp = text_event("c1", EventKind::Compaction, "summary");
        let after = text_event("e5", EventKind::User, "continue");

        let sliced = slice_delta(
            make_digest(vec![text_event("e0", EventKind::User, "old"), comp, after]),
            Some(("gone_id", "0000000000000000")),
        );
        assert!(sliced.cursor_reset);
        assert_eq!(sliced.skipped_events, 1);
        assert_eq!(
            sliced
                .digest
                .events
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["c1", "e5"]
        );
    }
}
