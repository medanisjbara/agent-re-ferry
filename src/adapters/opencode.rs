//! Read-only view of an OpenCode store.
//!
//! The store lives in `$XDG_DATA_HOME/opencode` (or `$HOME/.local/share/opencode`)
//! unless `ARFERRY_OPENCODE_HOME` overrides it. Unlike `opencode session list`,
//! which only shows top-level sessions for the current project, reading
//! `opencode.db` directly works globally, includes subagent/child sessions, and
//! does not require an OpenCode server to be running.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::DateTime;
use rusqlite::{Connection, OpenFlags};

use crate::model::{Runtime, Session, Source};

/// Overrides the OpenCode data root (used by tests and custom setups).
pub const HOME_ENV: &str = "ARFERRY_OPENCODE_HOME";

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Root from `ARFERRY_OPENCODE_HOME`, then `$XDG_DATA_HOME/opencode`, then
    /// `$HOME/.local/share/opencode`.
    pub fn from_env() -> Result<Self> {
        let root = if let Some(value) = std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            PathBuf::from(value)
        } else if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
            PathBuf::from(xdg).join("opencode")
        } else {
            super::home_dir(HOME_ENV)?
                .join(".local")
                .join("share")
                .join("opencode")
        };
        Ok(Self::at(root))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("opencode.db")
    }
}

impl Source for Store {
    fn list(&self) -> Result<Vec<Session>> {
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
                        s.idle_outcome, coalesce(m.msg_count, 0) as steps
                 from session_v2 s
                 left join (
                     select session_id, count(*) as msg_count
                     from session_message
                     group by session_id
                 ) m on m.session_id = s.id
                 where s.time_archived is null
                 order by s.time_updated desc",
            )
            .with_context(|| format!("reading {}", db.display()))?;

        let rows = stmt
            .query_map([], |row| {
                Ok(RawRow {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    directory: row.get(2)?,
                    time_updated: row.get(3)?,
                    parent_id: row.get(4)?,
                    idle_outcome: row.get(5)?,
                    steps: row.get(6)?,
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
}
