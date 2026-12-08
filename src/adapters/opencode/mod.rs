//! Read-only view of an OpenCode store.
//!
//! The store lives in `$XDG_DATA_HOME/opencode` (or `$HOME/.local/share/opencode`)
//! unless `ARFERRY_OPENCODE_HOME` overrides it. Unlike `opencode session list`,
//! which only shows top-level sessions for the current project, reading
//! `opencode.db` directly works globally, includes subagent/child sessions, and
//! does not require an OpenCode server to be running.

pub mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use chrono::DateTime;
use rusqlite::{Connection, OpenFlags};

use crate::model::{Runtime, Session, Source};
use crate::transcript::{Digest, ReduceOptions};

/// Overrides the OpenCode data root (used by tests and custom setups).
pub const HOME_ENV: &str = "ARFERRY_OPENCODE_HOME";

/// Deletes a native session through the supported CLI. OpenCode cascades into
/// child sessions, so callers must only pass leaves they have snapshotted.
pub fn delete_session(id: &str) -> Result<()> {
    let status = std::process::Command::new("opencode")
        .args(["session", "delete", id])
        .status()
        .context("running 'opencode session delete' (is opencode on PATH?)")?;
    if !status.success() {
        bail!("'opencode session delete {id}' exited with {status}");
    }
    Ok(())
}

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Root from `ARFERRY_OPENCODE_HOME`, then `$XDG_DATA_HOME/opencode`, then
    /// `$HOME/.local/share/opencode`.
    pub fn from_env() -> Result<Self> {
        Ok(Self::at(crate::paths::xdg_data_dir(HOME_ENV, "opencode")?))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("opencode.db")
    }

    pub fn digest(&self, id_or_prefix: &str, options: ReduceOptions) -> Result<Digest> {
        let db = self.db_path();
        if !db.exists() {
            bail!(
                "no opencode store at {} (set {HOME_ENV} to point at another one)",
                self.root.display()
            );
        }
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", db.display()))?;
        transcript::digest_session(&conn, id_or_prefix, options)
    }
}

impl Source for Store {
    fn list(&self) -> Result<Vec<Session>> {
        self.list_impl(false)
    }
}

impl Store {
    /// Every session including runtime-archived ones (`archived: true`), for `session ls --archived`.
    pub fn list_including_archived(&self) -> Result<Vec<Session>> {
        self.list_impl(true)
    }

    fn list_impl(&self, include_archived: bool) -> Result<Vec<Session>> {
        let db = self.db_path();
        if !db.exists() {
            eprintln!(
                "warning: no opencode store at {} (set {HOME_ENV} to point at another one)",
                self.root.display()
            );
            return Ok(Vec::new());
        }

        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", db.display()))?;

        let mut stmt = conn
            .prepare(
                "select s.id, s.title, s.directory, s.time_updated, s.parent_id,
                        s.idle_outcome, coalesce(m.msg_count, 0) as steps,
                        s.time_archived is not null as archived
                 from session_v2 s
                 left join (
                     select session_id, count(*) as msg_count
                     from session_message
                     group by session_id
                 ) m on m.session_id = s.id
                 where ?1 or s.time_archived is null
                 order by s.time_updated desc",
            )
            .with_context(|| format!("reading {}", db.display()))?;

        let rows = stmt
            .query_map([include_archived], |row| {
                Ok(RawRow {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    directory: row.get(2)?,
                    time_updated: row.get(3)?,
                    parent_id: row.get(4)?,
                    idle_outcome: row.get(5)?,
                    steps: row.get(6)?,
                    archived: row.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("reading {}", db.display()))?;

        let mut sessions: Vec<Session> = rows.into_iter().map(RawRow::into_session).collect();
        assign_depths(&mut sessions);
        Ok(sessions)
    }
}

struct RawRow {
    id: String,
    title: Option<String>,
    directory: String,
    time_updated: i64,
    parent_id: Option<String>,
    idle_outcome: Option<String>,
    steps: i64,
    archived: bool,
}

impl RawRow {
    fn into_session(self) -> Session {
        let parent = self
            .parent_id
            .filter(|parent| !parent.is_empty() && *parent != self.id);
        let workspace = (!self.directory.trim().is_empty()).then(|| PathBuf::from(self.directory));
        Session {
            runtime: Runtime::OpenCode,
            id: self.id,
            title: self.title.filter(|t| !t.trim().is_empty()),
            preview: None,
            workspace,
            updated_at: DateTime::from_timestamp_millis(self.time_updated),
            steps: self.steps.max(0) as u32,
            parent,
            depth: 0,
            status: self.idle_outcome.unwrap_or_default(),
            last_for_workspace: false,
            owners: Vec::new(),
            archived: self.archived,
            hygiene: None,
        }
    }
}

/// Computes `depth` from `parent` links so JSON consumers see the same hierarchy as the table.
fn assign_depths(sessions: &mut [Session]) {
    let parents: HashMap<String, Option<String>> = sessions
        .iter()
        .map(|s| (s.id.clone(), s.parent.clone()))
        .collect();

    for session in sessions {
        let mut depth = 0u32;
        let mut seen = HashSet::new();
        seen.insert(session.id.as_str());
        let mut cursor = session.parent.as_deref();
        while let Some(parent_id) = cursor {
            if !seen.insert(parent_id) {
                break;
            }
            match parents.get(parent_id) {
                Some(next) => {
                    depth += 1;
                    cursor = next.as_deref();
                }
                None => break,
            }
        }
        session.depth = depth;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::path::Path;

    struct Row<'a> {
        id: &'a str,
        title: Option<&'a str>,
        directory: &'a str,
        updated_ms: i64,
        parent_id: Option<&'a str>,
        idle_outcome: Option<&'a str>,
        archived_ms: Option<i64>,
        messages: usize,
    }

    fn store_with(rows: &[Row<'_>]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("opencode.db");
        let conn = Connection::open(db).expect("create db");
        conn.execute_batch(
            "create table session_v2 (
                id text primary key,
                project_id text not null default 'p1',
                parent_id text,
                slug text not null default 'slug',
                directory text not null,
                title text,
                version text not null default '2.4.4',
                time_created integer not null default 0,
                time_updated integer not null,
                idle_outcome text,
                time_archived integer
            );
            create table session_message (
                id text primary key,
                session_id text not null,
                type text not null default 'user',
                seq integer not null default 0,
                time_created integer not null default 0,
                time_updated integer not null default 0,
                data text not null default '{}'
            );
            create table session_part (
                message_id text not null,
                session_id text not null,
                ordinal integer not null,
                type text not null,
                call_id text,
                time_created integer not null default 0,
                time_updated integer not null default 0,
                data text not null,
                primary key (message_id, ordinal)
            );",
        )
        .expect("schema");

        for row in rows {
            conn.execute(
                "insert into session_v2
                 (id, parent_id, directory, title, time_updated, idle_outcome, time_archived)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    row.id,
                    row.parent_id,
                    row.directory,
                    row.title,
                    row.updated_ms,
                    row.idle_outcome,
                    row.archived_ms,
                ],
            )
            .expect("insert session");
            for idx in 0..row.messages {
                conn.execute(
                    "insert into session_message (id, session_id, seq) values (?1, ?2, ?3)",
                    params![format!("{}-msg-{idx}", row.id), row.id, idx as i64],
                )
                .expect("insert message");
            }
        }
        dir
    }

    #[test]
    fn lists_active_sessions_newest_first_with_message_counts() {
        let dir = store_with(&[
            Row {
                id: "ses_older",
                title: Some("Older"),
                directory: "/home/u/repos/a",
                updated_ms: 1_796_600_000_000,
                parent_id: None,
                idle_outcome: Some("succeeded"),
                archived_ms: None,
                messages: 3,
            },
            Row {
                id: "ses_archived",
                title: Some("Archived"),
                directory: "/home/u/repos/a",
                updated_ms: 1_796_700_000_000,
                parent_id: None,
                idle_outcome: Some("succeeded"),
                archived_ms: Some(1_796_700_000_001),
                messages: 10,
            },
            Row {
                id: "ses_newer",
                title: Some("Newer"),
                directory: "/home/u/repos/b",
                updated_ms: 1_796_680_000_000,
                parent_id: None,
                idle_outcome: Some("failed"),
                archived_ms: None,
                messages: 12,
            },
        ]);

        let sessions = Store::at(dir.path()).list().expect("list");

        assert_eq!(
            sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["ses_newer", "ses_older"]
        );
        assert_eq!(sessions[0].runtime, Runtime::OpenCode);
        assert_eq!(sessions[0].steps, 12);
        assert_eq!(sessions[0].status, "failed");
        assert_eq!(
            sessions[0].workspace.as_deref(),
            Some(Path::new("/home/u/repos/b"))
        );
        assert!(sessions[0].updated_at.is_some());
        assert!(sessions.iter().all(|s| !s.archived));

        let all = Store::at(dir.path())
            .list_including_archived()
            .expect("list all");
        assert_eq!(
            all.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["ses_archived", "ses_newer", "ses_older"]
        );
        let archived = all
            .iter()
            .find(|s| s.id == "ses_archived")
            .expect("archived");
        assert!(archived.archived);
        assert!(
            all.iter()
                .filter(|s| s.id != "ses_archived")
                .all(|s| !s.archived)
        );
    }

    #[test]
    fn keeps_parent_links_and_computes_depth() {
        let dir = store_with(&[
            Row {
                id: "ses_root",
                title: Some("Root"),
                directory: "/home/u/repos/proj",
                updated_ms: 1_796_650_000_000,
                parent_id: None,
                idle_outcome: Some("succeeded"),
                archived_ms: None,
                messages: 5,
            },
            Row {
                id: "ses_child",
                title: None,
                directory: "/home/u/repos/proj",
                updated_ms: 1_796_660_000_000,
                parent_id: Some("ses_root"),
                idle_outcome: Some("succeeded"),
                archived_ms: None,
                messages: 2,
            },
        ]);

        let sessions = Store::at(dir.path()).list().expect("list");
        let child = sessions
            .iter()
            .find(|s| s.id == "ses_child")
            .expect("child");

        assert_eq!(child.parent.as_deref(), Some("ses_root"));
        assert_eq!(child.depth, 1);
        assert_eq!(child.label(), "(subagent)");
    }

    #[test]
    fn a_missing_store_is_empty_not_fatal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = Store::at(dir.path()).list().expect("list");
        assert!(sessions.is_empty());
    }

    #[test]
    fn digest_drops_reasoning_and_reduces_both_part_layouts() {
        use crate::transcript::EventKind;
        use serde_json::json;

        let dir = store_with(&[Row {
            id: "ses_abc123456789",
            title: Some("Demo"),
            directory: "/home/u/repos/proj",
            updated_ms: 1_796_660_000_000,
            parent_id: None,
            idle_outcome: Some("succeeded"),
            archived_ms: None,
            messages: 0,
        }]);
        let conn = Connection::open(dir.path().join("opencode.db")).expect("open");

        let msgs = [
            ("m1", "user", 1, json!({"text": "fix the bug"}).to_string()),
            (
                "m2",
                "system",
                2,
                json!({"text": "<env>noise</env>"}).to_string(),
            ),
            (
                "m3",
                "synthetic",
                3,
                json!({
                    "metadata": {"peerMessage": {"fromEndpointId": "ses_peer"}},
                    "text": "[peer] heads up"
                })
                .to_string(),
            ),
            // Older inline assistant message
            (
                "m4",
                "assistant",
                4,
                json!({
                    "content": [
                        {"type": "reasoning", "text": "a".repeat(500)},
                        {"type": "tool", "name": "read", "state": {
                            "status": "completed",
                            "input": {"path": "/tmp/foo.rs"},
                            "content": [{"type": "text", "text": "x".repeat(300)}]
                        }},
                        {"type": "text", "text": "read it"}
                    ]
                })
                .to_string(),
            ),
            // Newer session_part assistant message + error
            (
                "m5",
                "assistant",
                5,
                json!({"error": {"type": "provider.free-limit", "message": "limit reached"}})
                    .to_string(),
            ),
            ("m6", "idle", 6, json!({"outcome": "failed"}).to_string()),
            (
                "m7",
                "compaction",
                7,
                json!({"summary": "## Objective\nFixed it"}).to_string(),
            ),
        ];

        for (id, kind, seq, data) in msgs {
            conn.execute(
                "insert into session_message (id, session_id, type, seq, time_created, data)
                 values (?1, 'ses_abc123456789', ?2, ?3, 1796660000000, ?4)",
                params![id, kind, seq, data],
            )
            .expect("insert msg");
        }
        conn.execute(
            "insert into session_part (message_id, session_id, ordinal, type, data)
             values ('m5', 'ses_abc123456789', 0, 'reasoning', ?1)",
            params![json!({"type": "reasoning", "text": "hidden thought"}).to_string()],
        )
        .expect("insert part 0");
        conn.execute(
            "insert into session_part (message_id, session_id, ordinal, type, data)
             values ('m5', 'ses_abc123456789', 1, 'text', ?1)",
            params![json!({"type": "text", "text": "working on it"}).to_string()],
        )
        .expect("insert part 1");

        let digest = Store::at(dir.path())
            .digest(
                "ses_abc123",
                ReduceOptions {
                    max_tool_input_chars: 200,
                    max_tool_output_chars: 40,
                    compact_file_bodies: true,
                },
            )
            .expect("digest");

        assert_eq!(digest.session_id, "ses_abc123456789");
        assert_eq!(digest.stats.reasoning_dropped, 2);
        assert_eq!(digest.stats.system_dropped, 1);
        assert_eq!(digest.stats.idle_dropped, 1);
        assert_eq!(digest.stats.tool_outputs_truncated, 1);
        assert!(digest.stats.reduced_bytes < digest.stats.raw_bytes);

        let kinds: Vec<EventKind> = digest.events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [
                EventKind::User,
                EventKind::Peer,
                EventKind::ToolCall,
                EventKind::Assistant,
                EventKind::Assistant,
                EventKind::Error,
                EventKind::Compaction,
            ]
        );
        let tool = digest.events[2].tool.as_ref().expect("tool");
        assert_eq!(tool.paths, ["/tmp/foo.rs"]);
        assert!(tool.output.as_deref().unwrap().contains("…(+260 chars)"));
    }

    #[test]
    fn digest_rejects_missing_or_ambiguous_prefixes() {
        let dir = store_with(&[
            Row {
                id: "ses_aaa111",
                title: Some("A"),
                directory: "/tmp",
                updated_ms: 100,
                parent_id: None,
                idle_outcome: None,
                archived_ms: None,
                messages: 0,
            },
            Row {
                id: "ses_aaa222",
                title: Some("B"),
                directory: "/tmp",
                updated_ms: 200,
                parent_id: None,
                idle_outcome: None,
                archived_ms: None,
                messages: 0,
            },
        ]);

        let store = Store::at(dir.path());
        let missing = store
            .digest("ses_zzz", ReduceOptions::default())
            .unwrap_err();
        assert!(missing.to_string().contains("no opencode session"));

        let ambig = store
            .digest("ses_aaa", ReduceOptions::default())
            .unwrap_err();
        assert!(ambig.to_string().contains("ambiguous session prefix"));
    }
}
