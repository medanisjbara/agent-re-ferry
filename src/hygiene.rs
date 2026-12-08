//! Read-only detection of aborted retry sessions.
//!
//! agy titles a conversation from its prompt and OpenCode does the same from its
//! first message, so a dozen retries of one task look like a dozen different
//! sessions. This groups sessions by `(runtime, workspace, normalized first
//! prompt)` and only calls a group suspicious when exactly one member finished
//! and the rest stopped mid-tool-call. It never deletes anything; `gc` decides
//! what to do with the suggestions.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use serde::Serialize;

use crate::model::{Runtime, Session};
use crate::transcript::{Digest, EventKind, fnv1a};

/// One group of sessions that started from the same prompt and looks like retries.
#[derive(Debug, Serialize)]
pub struct Suggestion {
    pub runtime: Runtime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    pub prompt_hash: String,
    /// The one member of the group that finished.
    pub completed: String,
    /// Aborted siblings, oldest first.
    pub aborted: Vec<String>,
}

impl Suggestion {
    /// What to print for a member, if anything.
    pub fn mark(&self, id: &str) -> Option<String> {
        if id == self.completed {
            Some(format!("base of {} retry(ies)", self.aborted.len()))
        } else if self.aborted.iter().any(|aborted| aborted == id) {
            Some(format!("aborted retry of {}", short(&self.completed)))
        } else {
            None
        }
    }
}

fn short(id: &str) -> String {
    id.chars().take(12).collect()
}

/// Detects suspicious groups. `digest` supplies the reduced transcript of a
/// session; a session whose digest fails is skipped, never fatal.
pub fn detect<F>(sessions: &[Session], mut digest: F) -> Result<Vec<Suggestion>>
where
    F: FnMut(Runtime, &str) -> Result<Digest>,
{
    struct Member {
        id: String,
        updated: Option<chrono::DateTime<chrono::Utc>>,
        aborted: bool,
    }

    let mut groups: HashMap<(Runtime, Option<PathBuf>, u64), Vec<Member>> = HashMap::new();
    for session in sessions {
        let Ok(reduced) = digest(session.runtime, &session.id) else {
            continue;
        };
        let Some(prompt) = reduced
            .events
            .iter()
            .find(|event| event.kind == EventKind::User)
            .and_then(|event| event.text.as_deref())
        else {
            continue;
        };
        let normalized = normalize_prompt(prompt);
        if normalized.is_empty() {
            continue;
        }
        let key = (
            session.runtime,
            session.workspace.clone(),
            fnv1a(normalized.as_bytes()),
        );
        groups.entry(key).or_default().push(Member {
            id: session.id.clone(),
            updated: session.updated_at,
            aborted: is_aborted(session, &reduced),
        });
    }

    let mut suggestions = Vec::new();
    for ((runtime, workspace, hash), members) in groups {
        let completed: Vec<&Member> = members.iter().filter(|member| !member.aborted).collect();
        let mut aborted: Vec<&Member> = members.iter().filter(|member| member.aborted).collect();
        // Exactly one survivor is what makes it a retry story rather than a fork.
        if completed.len() != 1 || aborted.is_empty() {
            continue;
        }
        let survivor = completed[0];
        // A "retry" that is newer than the survivor is probably a session still
        // running (its last tool call simply has not completed yet).
        aborted.retain(|member| match (member.updated, survivor.updated) {
            (Some(retry), Some(survivor)) => retry <= survivor,
            _ => true,
        });
        if aborted.is_empty() {
            continue;
        }
        aborted.sort_by_key(|member| member.updated);
        suggestions.push(Suggestion {
            runtime,
            workspace: workspace.clone(),
            prompt_hash: format!("{hash:016x}"),
            completed: completed[0].id.clone(),
            aborted: aborted.iter().map(|member| member.id.clone()).collect(),
        });
    }
    suggestions.sort_by(|a, b| {
        a.runtime
            .as_str()
            .cmp(b.runtime.as_str())
            .then(a.completed.cmp(&b.completed))
    });
    Ok(suggestions)
}

/// A session is aborted when the runtime says so, or when its last event is a
/// tool call that never completed (no final assistant text, no tool result).
fn is_aborted(session: &Session, digest: &Digest) -> bool {
    if matches!(session.status.as_str(), "failed" | "interrupted") {
        return true;
    }
    match digest.events.last() {
        Some(event) if event.kind == EventKind::ToolCall => event
            .tool
            .as_ref()
            .is_none_or(|tool| !tool.status.eq_ignore_ascii_case("completed")),
        _ => false,
    }
}

/// Drops per-run boilerplate so retries of one prompt hash the same.
fn normalize_prompt(raw: &str) -> String {
    let mut kept = Vec::new();
    for line in raw.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("the current local time is:")
            || lower.starts_with("created at:")
            || lower.starts_with("completed at:")
            || lower.starts_with("<additional_metadata>")
            || lower.starts_with("</additional_metadata>")
            || lower.starts_with("<user_settings_change>")
            || lower.starts_with("</user_settings_change>")
        {
            continue;
        }
        kept.push(line);
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transcript::{Event, ReductionStats, ToolEvent};

    fn session(id: &str, workspace: &str) -> Session {
        Session {
            runtime: Runtime::Agy,
            id: id.to_owned(),
            title: None,
            preview: None,
            workspace: Some(PathBuf::from(workspace)),
            updated_at: None,
            steps: 1,
            parent: None,
            depth: 0,
            status: String::new(),
            last_for_workspace: false,
            owners: Vec::new(),
            archived: false,
            hygiene: None,
        }
    }

    fn user(text: &str) -> Event {
        Event {
            id: "u1".to_owned(),
            ts: None,
            kind: EventKind::User,
            text: Some(text.to_owned()),
            tool: None,
        }
    }

    fn assistant(text: &str) -> Event {
        Event {
            id: "a1".to_owned(),
            ts: None,
            kind: EventKind::Assistant,
            text: Some(text.to_owned()),
            tool: None,
        }
    }

    fn tool(status: &str) -> Event {
        Event {
            id: "t1".to_owned(),
            ts: None,
            kind: EventKind::ToolCall,
            text: None,
            tool: Some(ToolEvent {
                name: "run_command".to_owned(),
                status: status.to_owned(),
                command: Some("cargo test".to_owned()),
                paths: Vec::new(),
                input: None,
                output: None,
                error: None,
            }),
        }
    }

    fn digest(events: Vec<Event>) -> Digest {
        Digest {
            runtime: Runtime::Agy,
            session_id: "s".to_owned(),
            title: None,
            workspace: None,
            stats: ReductionStats::default(),
            events,
        }
    }

    #[test]
    fn one_finished_sibling_makes_the_aborted_ones_retries() {
        let sessions = vec![
            session("aborted-1", "/repo"),
            session("aborted-2", "/repo"),
            session("done", "/repo"),
        ];
        let transcripts: HashMap<&str, Digest> = HashMap::from([
            (
                "aborted-1",
                digest(vec![user("build the thing"), tool("running")]),
            ),
            (
                "aborted-2",
                digest(vec![user("build the thing"), tool("running")]),
            ),
            (
                "done",
                digest(vec![user("build the thing"), assistant("built")]),
            ),
        ]);

        let suggestions = detect(&sessions, |_, id| Ok(transcripts[id].clone())).expect("detect");

        assert_eq!(suggestions.len(), 1);
        let suggestion = &suggestions[0];
        assert_eq!(suggestion.completed, "done");
        assert_eq!(suggestion.aborted, ["aborted-1", "aborted-2"]);
        assert!(
            suggestion
                .mark("aborted-1")
                .unwrap()
                .contains("aborted retry")
        );
        assert!(suggestion.mark("done").unwrap().contains("base of 2"));
    }

    #[test]
    fn two_finished_forks_are_not_a_retry_story() {
        let sessions = vec![session("a", "/repo"), session("b", "/repo")];
        let transcripts: HashMap<&str, Digest> = HashMap::from([
            ("a", digest(vec![user("same prompt"), assistant("one way")])),
            (
                "b",
                digest(vec![user("same prompt"), assistant("another way")]),
            ),
        ]);

        let suggestions = detect(&sessions, |_, id| Ok(transcripts[id].clone())).expect("detect");
        assert!(suggestions.is_empty());
    }

    #[test]
    fn different_workspaces_never_group_together() {
        let sessions = vec![session("aborted", "/repo/a"), session("done", "/repo/b")];
        let transcripts: HashMap<&str, Digest> = HashMap::from([
            (
                "aborted",
                digest(vec![user("same prompt"), tool("running")]),
            ),
            ("done", digest(vec![user("same prompt"), assistant("ok")])),
        ]);

        let suggestions = detect(&sessions, |_, id| Ok(transcripts[id].clone())).expect("detect");
        assert!(suggestions.is_empty());
    }

    #[test]
    fn per_run_boilerplate_does_not_split_a_group() {
        let sessions = vec![session("aborted", "/repo"), session("done", "/repo")];
        let transcripts: HashMap<&str, Digest> = HashMap::from([
            (
                "aborted",
                digest(vec![
                    user("fix it\nThe current local time is: 10:00"),
                    tool("running"),
                ]),
            ),
            (
                "done",
                digest(vec![
                    user("fix it\nThe current local time is: 11:30"),
                    assistant("fixed"),
                ]),
            ),
        ]);

        let suggestions = detect(&sessions, |_, id| Ok(transcripts[id].clone())).expect("detect");
        assert_eq!(suggestions.len(), 1);
    }

    #[test]
    fn a_digest_error_only_skips_that_session() {
        let sessions = vec![session("broken", "/repo"), session("done", "/repo")];
        let transcripts: HashMap<&str, Digest> =
            HashMap::from([("done", digest(vec![user("x"), assistant("ok")]))]);

        let suggestions = detect(&sessions, |_, id| {
            transcripts
                .get(id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("boom"))
        })
        .expect("detect");
        assert!(suggestions.is_empty());
    }
}
