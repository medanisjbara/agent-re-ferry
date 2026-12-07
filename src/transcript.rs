//! Runtime-agnostic normalized transcript events and deterministic reduction stats.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;

use crate::model::Runtime;

/// Caps for deterministic reduction across runtimes.
#[derive(Debug, Clone, Copy)]
pub struct ReduceOptions {
    pub max_tool_input_chars: usize,
    pub max_tool_output_chars: usize,
}

impl Default for ReduceOptions {
    fn default() -> Self {
        Self {
            max_tool_input_chars: 280,
            max_tool_output_chars: 400,
        }
    }
}

/// Complete reduced digest of a single session's transcript.
#[derive(Debug, Clone, Serialize)]
pub struct Digest {
    pub runtime: Runtime,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    pub stats: ReductionStats,
    pub events: Vec<Event>,
}

/// Accounting of what was kept, dropped, and truncated so a consumer knows what it is missing.
#[derive(Debug, Clone, Default, Serialize)]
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
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<DateTime<Utc>>,
    pub kind: EventKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<ToolEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
pub struct ToolEvent {
    pub name: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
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
        if matches!(
            key.as_str(),
            "content"
                | "Content"
                | "newString"
                | "oldString"
                | "Replacement"
                | "Target"
                | "CodeContent"
        ) && let Some(text) = value.as_str()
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
}
