//! Runtime-agnostic view of a native session.

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Agy,
    OpenCode,
}

impl Runtime {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::OpenCode => "opencode",
        }
    }
}

/// One native session, normalised just far enough to be listed.
#[derive(Debug, Clone, Serialize)]
pub struct Session {
    pub runtime: Runtime,
    pub id: String,
    pub title: Option<String>,
    pub preview: Option<String>,
    pub workspace: Option<PathBuf>,
    pub updated_at: Option<DateTime<Utc>>,
    pub steps: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub depth: u32,
    pub status: String,
    /// The workspace's most recent conversation: what `agy -c` would resume.
    pub last_for_workspace: bool,
}

impl Session {
    /// Title, falling back to preview, then to a placeholder that says what it is.
    pub fn label(&self) -> String {
        let title = self.title.as_deref().unwrap_or("").trim();
        if !title.is_empty() {
            return title.to_owned();
        }
        let preview = self.preview.as_deref().unwrap_or("").trim();
        if !preview.is_empty() {
            return preview.to_owned();
        }
        if self.parent.is_some() {
            "(subagent)".to_owned()
        } else {
            "(untitled)".to_owned()
        }
    }
}

/// A runtime that can enumerate its native sessions.
pub trait Source {
    fn list(&self) -> anyhow::Result<Vec<Session>>;
}
