//! Read-only view of an agy (Antigravity CLI) store.
//!
//! The store lives in `~/.gemini/antigravity-cli` unless `ARFERRY_AGY_HOME` says
//! otherwise. `conversation_summaries.db` is the authoritative index: it is what
//! the `/resume` picker reads, and it already knows about subagent conversations
//! through `parent_conversation_id`. `cache/last_conversations.json` is consulted
//! only to mark the conversation `agy -c` would resume in each workspace.

pub mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::{Connection, OpenFlags};

use crate::model::{Runtime, Session, Source};
use crate::transcript::{Digest, ReduceOptions};

/// Overrides the agy store root (used by tests, and by anyone with a non-standard layout).
pub const HOME_ENV: &str = "ARFERRY_AGY_HOME";

#[derive(Debug)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// Root from `ARFERRY_AGY_HOME`, falling back to `$HOME/.gemini/antigravity-cli`.
    pub fn from_env() -> Result<Self> {
        let root = match std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            Some(value) => PathBuf::from(value),
            None => crate::paths::home_dir(HOME_ENV)?
                .join(".gemini")
                .join("antigravity-cli"),
        };
        Ok(Self::at(root))
    }

    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    fn summaries_db(&self) -> PathBuf {
        self.root.join("conversation_summaries.db")
    }

    fn last_conversations_json(&self) -> PathBuf {
        self.root.join("cache").join("last_conversations.json")
    }

    pub fn digest(&self, id_or_prefix: &str, options: ReduceOptions) -> Result<Digest> {
        transcript::digest_conversation(&self.root, id_or_prefix, options)
    }

    /// Conversation ids that some workspace would resume with `agy -c`.
    fn last_conversation_ids(&self) -> HashSet<String> {
        let path = self.last_conversations_json();
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return HashSet::new();
        };
        match serde_json::from_str::<HashMap<String, String>>(&raw) {
            Ok(map) => map.into_values().collect(),
            Err(err) => {
                eprintln!("warning: ignoring unreadable {}: {err}", path.display());
                HashSet::new()
            }
        }
    }

    /// Deletes a leaf conversation from disk and from every index agy reads.
    ///
    /// Refuses when agy may still hold it (presence lock, busy WAL) or when it
    /// has child subagent conversations: deleting a parent would take the
    /// children with it, and arferry only deletes what it snapshotted.
    pub fn delete_conversation(&self, id: &str) -> Result<DeleteReport> {
        let mut report = DeleteReport::default();

        let presence = self.root.join("presence").join(format!("{id}.lock"));
        if presence.exists() {
            bail!(
                "refusing to delete {id}: {} exists (close agy first)",
                presence.display()
            );
        }

        let summaries = self.summaries_db();
        if summaries.exists() {
            let conn = Connection::open(&summaries)
                .with_context(|| format!("opening {}", summaries.display()))?;
            let children: Vec<String> = conn
                .prepare(
                    "select conversation_id from conversation_summaries
                     where parent_conversation_id = ?1",
                )?
                .query_map([id], |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            if !children.is_empty() {
                bail!(
                    "refusing to delete {id}: it has {} child conversation(s); delete the subagents first",
                    children.len()
                );
            }
        }

        let metadata = self.root.join("cache").join("conversation_metadata.json");
        if let Some(warning) = cloud_warning(&metadata, id)? {
            report.warnings.push(warning);
        }

        // Checkpoint first: committed data must not hide in a -wal we remove.
        let db = self.root.join("conversations").join(format!("{id}.db"));
        if db.exists() {
            let conn =
                Connection::open(&db).with_context(|| format!("opening {}", db.display()))?;
            let busy: i64 =
                conn.query_row("pragma wal_checkpoint(truncate)", [], |row| row.get(0))?;
            if busy != 0 {
                bail!(
                    "refusing to delete {id}: {} is busy (close agy first)",
                    db.display()
                );
            }
            drop(conn);
        }

        for path in [
            self.root.join("conversations").join(format!("{id}.db")),
            self.root.join("conversations").join(format!("{id}.db-wal")),
            self.root.join("conversations").join(format!("{id}.db-shm")),
            self.root.join("annotations").join(format!("{id}.pbtxt")),
            self.root.join("implicit").join(format!("{id}.pb")),
            presence,
        ] {
            if path.exists() {
                std::fs::remove_file(&path)
                    .with_context(|| format!("removing {}", path.display()))?;
                report.removed.push(path);
            }
        }
        let brain = self.root.join("brain").join(id);
        if brain.exists() {
            std::fs::remove_dir_all(&brain)
                .with_context(|| format!("removing {}", brain.display()))?;
            report.removed.push(brain);
        }

        if summaries.exists() {
            let conn = Connection::open(&summaries)
                .with_context(|| format!("opening {}", summaries.display()))?;
            conn.execute(
                "delete from conversation_summaries where conversation_id = ?1",
                [id],
            )?;
        }

        prune_metadata(&metadata, id)?;
        prune_last_conversations(&self.last_conversations_json(), id)?;
        prune_history(&self.root.join("history.jsonl"), id)?;

        Ok(report)
    }
}

impl Source for Store {
    fn list(&self) -> Result<Vec<Session>> {
        let db = self.summaries_db();
        if !db.exists() {
            eprintln!(
                "warning: no agy store at {} (set {HOME_ENV} to point at another one)",
                self.root.display()
            );
            return Ok(Vec::new());
        }

        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", db.display()))?;

        let mut stmt = conn
            .prepare(
                "select conversation_id, title, preview, step_count, last_modified_time,
                        workspace_uris, status, parent_conversation_id, nesting_depth
                 from conversation_summaries
                 order by last_modified_time desc",
            )
            .with_context(|| format!("reading {}", db.display()))?;

        let rows = stmt
            .query_map([], |row| {
                Ok(RawRow {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    preview: row.get(2)?,
                    steps: row.get(3)?,
                    updated_at: row.get(4)?,
                    workspace_uris: row.get(5)?,
                    status: row.get(6)?,
                    parent: row.get(7)?,
                    depth: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("reading {}", db.display()))?;

        let last_ids = self.last_conversation_ids();
        let mut seen = HashSet::new();
        Ok(rows
            .into_iter()
            .filter(|row| seen.insert(row.id.clone()))
            .map(|row| row.into_session(&last_ids))
            .collect())
    }
}

/// What a conversation deletion removed, plus anything the user should know.
#[derive(Debug, Default)]
pub struct DeleteReport {
    pub removed: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

fn cloud_warning(path: &Path, id: &str) -> Result<Option<String>> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    let cloud = value["conversations"][id]["summary"]["Cloud"]
        .as_bool()
        .unwrap_or(false);
    Ok(cloud.then(|| {
        format!("{id} is cloud-synced: deleting it locally does not delete the remote conversation")
    }))
}

fn prune_metadata(path: &Path, id: &str) -> Result<()> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let mut value: serde_json::Value = serde_json::from_str(&raw)?;
    if let Some(conversations) = value
        .get_mut("conversations")
        .and_then(|v| v.as_object_mut())
    {
        conversations.remove(id);
    }
    write_json(path, &value)
}

fn prune_last_conversations(path: &Path, id: &str) -> Result<()> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let value: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&raw)?;
    let kept: serde_json::Map<_, _> = value
        .into_iter()
        .filter(|(_, target)| target.as_str() != Some(id))
        .collect();
    write_json(path, &kept)
}

fn prune_history(path: &Path, id: &str) -> Result<()> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(());
    };
    let kept: Vec<&str> = raw
        .lines()
        .filter(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .map(|obj| obj.get("conversationId").and_then(|v| v.as_str()) != Some(id))
                .unwrap_or(true)
        })
        .collect();
    let mut text = kept.join("\n");
    if !kept.is_empty() {
        text.push('\n');
    }
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

fn write_json(path: &Path, value: &impl serde::Serialize) -> Result<()> {
    let mut text = serde_json::to_string_pretty(value)?;
    text.push('\n');
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))
}

struct RawRow {
    id: String,
    title: Option<String>,
    preview: Option<String>,
    steps: Option<i64>,
    updated_at: Option<String>,
    workspace_uris: Option<String>,
    status: Option<String>,
    parent: Option<String>,
    depth: Option<i64>,
}

impl RawRow {
    fn into_session(self, last_ids: &HashSet<String>) -> Session {
        let parent = self.parent.filter(|p| !p.is_empty() && *p != self.id);
        let last_for_workspace = last_ids.contains(&self.id);
        Session {
            runtime: Runtime::Agy,
            title: self.title.filter(|t| !t.trim().is_empty()),
            preview: self.preview.filter(|p| !p.trim().is_empty()),
            workspace: self.workspace_uris.as_deref().and_then(workspace_from_uris),
            updated_at: self.updated_at.as_deref().and_then(parse_timestamp),
            steps: self.steps.unwrap_or(0).max(0) as u32,
            depth: self.depth.unwrap_or(0).max(0) as u32,
            status: self.status.unwrap_or_default(),
            id: self.id,
            parent,
            last_for_workspace,
            owners: Vec::new(),
            archived: false,
            hygiene: None,
        }
    }
}

/// First `file://` entry of the JSON `workspace_uris` column, as a path.
fn workspace_from_uris(raw: &str) -> Option<PathBuf> {
    let uris: Vec<String> = serde_json::from_str(raw).ok()?;
    let uri = uris.first()?;
    let path = uri.strip_prefix("file://")?;
    Some(PathBuf::from(percent_decode(path)))
}

/// agy writes `2026-12-07 20:42:18.34241773+00:00`; be lenient about the rest.
fn parse_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Some(parsed.with_timezone(&Utc));
    }
    if let Ok(parsed) = DateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f%:z") {
        return Some(parsed.with_timezone(&Utc));
    }
    NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f")
        .ok()
        .map(|naive| naive.and_utc())
}

/// Minimal percent-decoding for `file://` URIs: only `%XX` sequences appear in paths.
fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let (Some(high), Some(low)) =
                (hex_value(bytes[index + 1]), hex_value(bytes[index + 2]))
        {
            out.push(high * 16 + low);
            index += 3;
            continue;
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::path::Path;

    struct Row<'a> {
        id: &'a str,
        title: &'a str,
        steps: i64,
        updated: &'a str,
        workspace: &'a str,
        parent: &'a str,
        depth: i64,
    }

    fn store_with(rows: &[Row<'_>]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = dir.path().join("conversation_summaries.db");
        let conn = Connection::open(db).expect("create db");
        conn.execute_batch(
            "create table conversation_summaries (
                conversation_id text primary key,
                title text not null default '',
                preview text not null default '',
                step_count integer not null default 0,
                last_modified_time datetime not null,
                workspace_uris text not null,
                status text not null default '',
                parent_conversation_id text not null default '',
                nesting_depth integer not null default 0
            );",
        )
        .expect("schema");
        for row in rows {
            conn.execute(
                "insert into conversation_summaries
                 (conversation_id, title, preview, step_count, last_modified_time,
                  workspace_uris, status, parent_conversation_id, nesting_depth)
                 values (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    row.id,
                    row.title,
                    "",
                    row.steps,
                    row.updated,
                    row.workspace,
                    "CASCADE_RUN_STATUS_IDLE",
                    row.parent,
                    row.depth,
                ],
            )
            .expect("insert");
        }
        dir
    }

    fn store_with_last(rows: &[Row<'_>], last: &str) -> tempfile::TempDir {
        let dir = store_with(rows);
        std::fs::create_dir_all(dir.path().join("cache")).expect("cache dir");
        std::fs::write(dir.path().join("cache/last_conversations.json"), last).expect("last json");
        dir
    }

    #[test]
    fn lists_sessions_newest_first() {
        let dir = store_with(&[
            Row {
                id: "older",
                title: "Older",
                steps: 10,
                updated: "2026-12-01 10:00:00+00:00",
                workspace: "[\"file:///home/u/proj\"]",
                parent: "",
                depth: 0,
            },
            Row {
                id: "newer",
                title: "Newer",
                steps: 20,
                updated: "2026-12-07 10:00:00+00:00",
                workspace: "[\"file:///home/u/proj\"]",
                parent: "",
                depth: 0,
            },
        ]);

        let sessions = Store::at(dir.path()).list().expect("list");

        assert_eq!(
            sessions.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["newer", "older"]
        );
        assert_eq!(sessions[0].steps, 20);
        assert_eq!(
            sessions[0].workspace.as_deref(),
            Some(Path::new("/home/u/proj"))
        );
        assert!(sessions[0].updated_at.is_some());
    }

    #[test]
    fn keeps_parent_links_and_marks_the_workspace_last() {
        let dir = store_with_last(
            &[
                Row {
                    id: "root",
                    title: "Root",
                    steps: 100,
                    updated: "2026-12-02 10:00:00+00:00",
                    workspace: "[\"file:///home/u/proj\"]",
                    parent: "",
                    depth: 0,
                },
                Row {
                    id: "child",
                    title: "",
                    steps: 5,
                    updated: "2026-12-03 10:00:00+00:00",
                    workspace: "[\"file:///home/u/proj\"]",
                    parent: "root",
                    depth: 1,
                },
            ],
            r#"{"/home/u/proj": "child"}"#,
        );

        let sessions = Store::at(dir.path()).list().expect("list");
        let child = sessions.iter().find(|s| s.id == "child").expect("child");

        assert_eq!(child.parent.as_deref(), Some("root"));
        assert_eq!(child.depth, 1);
        assert!(child.last_for_workspace);
        assert_eq!(child.label(), "(subagent)");
        assert!(
            !sessions
                .iter()
                .find(|s| s.id == "root")
                .unwrap()
                .last_for_workspace
        );
    }

    #[test]
    fn a_missing_store_is_empty_not_fatal() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sessions = Store::at(dir.path()).list().expect("list");
        assert!(sessions.is_empty());
    }

    #[test]
    fn an_unreadable_last_map_only_loses_the_marker() {
        let dir = store_with_last(
            &[Row {
                id: "root",
                title: "Root",
                steps: 1,
                updated: "2026-12-02 10:00:00+00:00",
                workspace: "[\"file:///home/u/proj\"]",
                parent: "",
                depth: 0,
            }],
            "not json at all",
        );

        let sessions = Store::at(dir.path()).list().expect("list");
        assert_eq!(sessions.len(), 1);
        assert!(!sessions[0].last_for_workspace);
    }

    #[test]
    fn decodes_percent_encoded_workspaces() {
        assert_eq!(
            workspace_from_uris("[\"file:///home/u/my%20proj\"]").as_deref(),
            Some(Path::new("/home/u/my proj"))
        );
        assert_eq!(workspace_from_uris("[\"https://example.com\"]"), None);
        assert_eq!(workspace_from_uris("[]"), None);
    }

    #[test]
    fn digest_decodes_user_tool_thinking_checkpoint_and_errors() {
        use crate::transcript::EventKind;
        use serde_json::json;

        let dir = store_with(&[Row {
            id: "2e0b8152-905d-4dfb-bf54-c2bb35a346cd",
            title: "Cloudflare CLI",
            steps: 6,
            updated: "2026-12-07 10:00:00+00:00",
            workspace: "[\"file:///home/u/proj\"]",
            parent: "",
            depth: 0,
        }]);
        let logs = dir
            .path()
            .join("brain/2e0b8152-905d-4dfb-bf54-c2bb35a346cd/.system_generated/logs");
        std::fs::create_dir_all(&logs).expect("logs dir");

        let lines = [
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-12-07T10:00:00Z",
                "content": "<USER_REQUEST>\ncan you use `cf` ?\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nnow\n</ADDITIONAL_METADATA>"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-07T10:00:01Z",
                "thinking": "secret internal reasoning ".repeat(20),
                "tool_calls": [{
                    "name": "run_command",
                    "args": {"CommandLine": "\"which cf\"", "WaitMsBeforeAsync": "5000"}
                }]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "status": "DONE",
                "created_at": "2026-12-07T10:00:02Z",
                "content": "Created At: 2026-12-07T10:00:02Z\nCompleted At: 2026-12-07T10:00:02Z\nCommand exited with code 1.\n\nnot found"
            }),
            json!({
                "step_index": 3,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-07T10:00:03Z",
                "content": "cf is not installed."
            }),
            json!({
                "step_index": 4,
                "type": "CHECKPOINT",
                "created_at": "2026-12-07T10:00:04Z",
                "content": "# Resuming from a compaction\nSummary here"
            }),
            json!({
                "step_index": 5,
                "type": "ERROR_MESSAGE",
                "created_at": "2026-12-07T10:00:05Z",
                "error": "API error: offline"
            }),
            json!({
                "step_index": 6,
                "type": "FUTURE_STEP_TYPE",
                "created_at": "2026-12-07T10:00:06Z"
            }),
        ];
        let body = lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(logs.join("transcript.jsonl"), body).expect("write transcript");

        let digest = Store::at(dir.path())
            .digest("2e0b8152", ReduceOptions::default())
            .expect("digest");

        assert_eq!(digest.session_id, "2e0b8152-905d-4dfb-bf54-c2bb35a346cd");
        assert_eq!(digest.stats.reasoning_dropped, 1);
        assert_eq!(digest.events.len(), 6);
        assert_eq!(digest.events[0].kind, EventKind::User);
        assert_eq!(digest.events[0].text.as_deref(), Some("can you use `cf` ?"));

        let tool = digest.events[1].tool.as_ref().expect("tool");
        assert_eq!(tool.name, "run_command");
        assert_eq!(tool.status, "error");
        assert_eq!(tool.command.as_deref(), Some("which cf"));
        assert!(!tool.output.as_deref().unwrap().contains("Created At:"));

        assert_eq!(digest.events[2].kind, EventKind::Assistant);
        assert_eq!(digest.events[3].kind, EventKind::Compaction);
        assert_eq!(digest.events[4].kind, EventKind::Error);
        assert_eq!(
            digest.events[5].text.as_deref(),
            Some("[unknown step_type=FUTURE_STEP_TYPE]")
        );
    }

    #[test]
    fn digest_rejects_missing_and_ambiguous_agy_prefixes() {
        let dir = store_with(&[
            Row {
                id: "aaaa1111-0000",
                title: "A",
                steps: 1,
                updated: "2026-12-01 10:00:00+00:00",
                workspace: "[]",
                parent: "",
                depth: 0,
            },
            Row {
                id: "aaaa2222-0000",
                title: "B",
                steps: 1,
                updated: "2026-12-02 10:00:00+00:00",
                workspace: "[]",
                parent: "",
                depth: 0,
            },
        ]);

        let store = Store::at(dir.path());
        assert!(
            store
                .digest("bbbb", ReduceOptions::default())
                .unwrap_err()
                .to_string()
                .contains("no agy conversation")
        );
        assert!(
            store
                .digest("aaaa", ReduceOptions::default())
                .unwrap_err()
                .to_string()
                .contains("ambiguous agy conversation prefix")
        );
    }

    fn delete_fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("cache")).expect("cache");
        std::fs::create_dir_all(root.join("conversations")).expect("conversations");
        std::fs::create_dir_all(root.join("brain/conv-1")).expect("brain");

        let db = root.join("conversation_summaries.db");
        let conn = Connection::open(&db).expect("summaries");
        conn.execute_batch(
            "create table conversation_summaries (
                conversation_id text, parent_conversation_id text
             );
             insert into conversation_summaries values ('conv-1', '');",
        )
        .expect("schema");
        drop(conn);
        Connection::open(root.join("conversations/conv-1.db")).expect("conversation db");

        std::fs::write(
            root.join("cache/conversation_metadata.json"),
            r#"{"conversations":{"conv-1":{"summary":{"Cloud":false}}}}"#,
        )
        .expect("metadata");
        std::fs::write(
            root.join("cache/last_conversations.json"),
            r#"{"/work":"conv-1","/other":"conv-2"}"#,
        )
        .expect("last");
        std::fs::write(
            root.join("history.jsonl"),
            "{\"conversationId\":\"conv-1\"}\n{\"conversationId\":\"conv-2\"}\n",
        )
        .expect("history");
        dir
    }

    #[test]
    fn delete_conversation_removes_files_and_indexes() {
        let dir = delete_fixture();
        let root = dir.path();

        let report = Store::at(root)
            .delete_conversation("conv-1")
            .expect("delete");

        assert!(report.warnings.is_empty());
        assert!(report.removed.iter().any(|p| p.ends_with("conv-1.db")));
        assert!(!root.join("conversations/conv-1.db").exists());
        assert!(!root.join("brain/conv-1").exists());

        let metadata: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("cache/conversation_metadata.json")).expect("read"),
        )
        .expect("json");
        assert!(metadata["conversations"].get("conv-1").is_none());

        let last: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("cache/last_conversations.json")).expect("read"),
        )
        .expect("json");
        assert!(last.get("/work").is_none());
        assert_eq!(last["/other"], "conv-2");

        let history = std::fs::read_to_string(root.join("history.jsonl")).expect("read");
        assert!(!history.contains("conv-1"));
        assert!(history.contains("conv-2"));

        let conn = Connection::open(root.join("conversation_summaries.db")).expect("summaries");
        let rows: i64 = conn
            .query_row("select count(*) from conversation_summaries", [], |r| {
                r.get(0)
            })
            .expect("count");
        assert_eq!(rows, 0);
    }

    #[test]
    fn delete_conversation_refuses_parents_and_live_locks() {
        let dir = delete_fixture();
        let root = dir.path();

        let conn = Connection::open(root.join("conversation_summaries.db")).expect("summaries");
        conn.execute(
            "insert into conversation_summaries values ('conv-1-child', 'conv-1')",
            [],
        )
        .expect("child");
        drop(conn);
        let refused = Store::at(root)
            .delete_conversation("conv-1")
            .expect_err("parent refused");
        assert!(refused.to_string().contains("child conversation"));

        std::fs::create_dir_all(root.join("presence")).expect("presence");
        std::fs::write(root.join("presence/conv-9.lock"), "").expect("lock");
        let locked = Store::at(root)
            .delete_conversation("conv-9")
            .expect_err("lock refused");
        assert!(locked.to_string().contains("close agy first"));
    }
}
