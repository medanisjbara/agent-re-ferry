//! Runtime-agnostic view of a native session.

use std::path::PathBuf;

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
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

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "agy" => Ok(Self::Agy),
            "opencode" => Ok(Self::OpenCode),
            other => bail!("unknown runtime '{other}'"),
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
    /// Names of the ledger agents that own this session (empty when unlinked).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub owners: Vec<String>,
    /// Hidden from the default listing by the runtime (`--archived` shows it).
    #[serde(skip_serializing_if = "is_false")]
    pub archived: bool,
    /// Retry/hygiene marker, computed on demand (`session ls --duplicates`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hygiene: Option<String>,
}

fn is_false(value: &bool) -> bool {
    !*value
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

/// Resolves an exact or unique-prefix session ID from a `Source`.
pub fn resolve_in_source(source: &dyn Source, id_or_prefix: &str) -> Result<Session> {
    let sessions = source.list()?;
    if let Some(exact) = sessions.iter().find(|s| s.id == id_or_prefix) {
        return Ok(exact.clone());
    }
    let matches: Vec<Session> = sessions
        .into_iter()
        .filter(|s| s.id.starts_with(id_or_prefix))
        .collect();
    match matches.len() {
        0 => bail!("no session matching '{id_or_prefix}'"),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => {
            let ids: Vec<&str> = matches.iter().take(5).map(|s| s.id.as_str()).collect();
            bail!(
                "ambiguous session prefix '{id_or_prefix}' matches: {}",
                ids.join(", ")
            );
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentStatus {
    Active,
    Parked,
    Archived,
}

impl AgentStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Parked => "parked",
            Self::Archived => "archived",
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "active" => Ok(Self::Active),
            "parked" => Ok(Self::Parked),
            "archived" => Ok(Self::Archived),
            other => bail!("unknown agent status '{other}'"),
        }
    }
}

/// Reusable identity/instruction template (optional for an agent).
#[derive(Debug, Clone, Serialize)]
pub struct Persona {
    pub id: String,
    pub name: String,
    pub notes: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_path: Option<PathBuf>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// One session hop in an agent's ordered continuity timeline.
#[derive(Debug, Clone, Serialize)]
pub struct AgentHop {
    pub seq: u32,
    pub runtime: Runtime,
    pub session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    pub added_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentSummary {
    pub id: String,
    pub name: String,
    pub status: AgentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    pub hop_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_runtime: Option<Runtime>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub latest_session: Option<String>,
    pub updated_at: DateTime<Utc>,
}

/// One hop covered by a handoff delivery.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeliveryHop {
    pub source_runtime: Runtime,
    pub source_session_id: String,
    pub skipped_events: usize,
    pub delivered_events: usize,
    pub total_events: usize,
    pub cursor_reset: bool,
}

/// A committed handoff: the artifact a target agent was handed.
#[derive(Debug, Clone, Serialize)]
pub struct DeliveryRecord {
    pub artifact_id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub target_runtime: String,
    pub target_session_id: String,
    pub hops: Vec<DeliveryHop>,
    pub events: usize,
    pub markdown_file: String,
    pub created_at: DateTime<Utc>,
}

/// Index entry for a stored, full-fidelity snapshot of a native session.
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotRecord {
    pub runtime: Runtime,
    pub session_id: String,
    pub last_event_id: String,
    pub last_event_hash: String,
    pub events_seen: usize,
    /// File name under `$XDG_DATA_HOME/arferry/snapshots/`.
    pub file: String,
    pub captured_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CursorRecord {
    pub agent_id: String,
    pub target_runtime: String,
    pub target_session_id: String,
    pub source_runtime: Runtime,
    pub source_session_id: String,
    pub last_event_id: String,
    pub last_event_hash: String,
    pub events_seen: usize,
    pub updated_at: DateTime<Utc>,
}

/// The hop an agent is currently "on": its HEAD, like a checked-out branch.
#[derive(Debug, Clone, Serialize)]
pub struct AgentTarget {
    pub runtime: Runtime,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct AgentDetail {
    pub id: String,
    pub name: String,
    pub status: AgentStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub persona: Option<Persona>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_target: Option<AgentTarget>,
    pub parent_ids: Vec<String>,
    pub hops: Vec<AgentHop>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cursors: Vec<CursorRecord>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonaDetail {
    pub persona: Persona,
    pub agents: Vec<AgentSummary>,
}

#[derive(Debug, Clone, Serialize)]
pub struct LedgerDump {
    pub schema_version: u32,
    pub personas: Vec<Persona>,
    pub agents: Vec<AgentDetail>,
    pub cursors: Vec<CursorRecord>,
    pub snapshots: Vec<SnapshotRecord>,
}
