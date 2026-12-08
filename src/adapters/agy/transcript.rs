//! `agy` (Antigravity CLI) transcript reader and deterministic reducer.
//!
//! Reads `brain/<id>/.system_generated/logs/transcript.jsonl` (which `agy`
//! maintains alongside `conversations/<id>.db` for every conversation) and
//! resolves exact or unique-prefix IDs via `conversation_summaries.db`.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::model::Runtime;
use crate::transcript::{
    Digest, Event, EventKind, ReduceOptions, ReductionStats, ToolEvent, extract_command,
    extract_paths, summarize_input, truncate_chars,
};

use super::workspace_from_uris;

struct ConversationMeta {
    id: String,
    title: Option<String>,
    workspace: Option<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct RawStep {
    step_index: u64,
    #[serde(rename = "type")]
    step_type: String,
    #[serde(default)]
    status: String,
    created_at: Option<String>,
    content: Option<String>,
    thinking: Option<String>,
    #[serde(default)]
    tool_calls: Vec<RawToolCall>,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawToolCall {
    name: String,
    #[serde(default)]
    args: Map<String, Value>,
}

struct PendingTool {
    event_id: String,
    ts: Option<DateTime<Utc>>,
    name: String,
    command: Option<String>,
    paths: Vec<String>,
    input: Option<String>,
}

/// Resolves an exact or unique-prefix agy conversation ID and builds its reduced digest.
pub fn digest_conversation(
    root: &Path,
    id_or_prefix: &str,
    options: ReduceOptions,
) -> Result<Digest> {
    let meta = resolve_conversation(root, id_or_prefix)?;
    let transcript_path = root
        .join("brain")
        .join(&meta.id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");

    if !transcript_path.exists() {
        bail!(
            "no agy transcript at {} (protobuf-only fallback is not implemented)",
            transcript_path.display()
        );
    }

    let raw = std::fs::read_to_string(&transcript_path)
        .with_context(|| format!("reading {}", transcript_path.display()))?;

    reduce_jsonl(&meta, &raw, options)
}

fn resolve_conversation(root: &Path, id_or_prefix: &str) -> Result<ConversationMeta> {
    let db = root.join("conversation_summaries.db");
    if db.exists() {
        let conn = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("opening {}", db.display()))?;

        let exact = conn
            .query_row(
                "select conversation_id, title, workspace_uris
                 from conversation_summaries
                 where conversation_id = ?1",
                [id_or_prefix],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Option<String>>(1)?,
                        row.get::<_, Option<String>>(2)?,
                    ))
                },
            )
            .optional()?;

        if let Some((id, title, uris)) = exact {
            return Ok(to_meta(id, title, uris));
        }

        let mut stmt = conn.prepare(
            "select distinct conversation_id, title, workspace_uris
             from conversation_summaries
             where substr(conversation_id, 1, length(?1)) = ?1
             limit 10",
        )?;
        let mut seen = std::collections::HashSet::new();
        let mut matches = stmt
            .query_map([id_or_prefix], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter(|(id, _, _)| seen.insert(id.clone()))
            .collect::<Vec<_>>();

        match matches.len() {
            0 => bail!("no agy conversation matching '{id_or_prefix}'"),
            1 => {
                let (id, title, uris) = matches.remove(0);
                return Ok(to_meta(id, title, uris));
            }
            _ => {
                let ids: Vec<&str> = matches.iter().map(|(id, _, _)| id.as_str()).collect();
                bail!(
                    "ambiguous agy conversation prefix '{id_or_prefix}' matches: {}",
                    ids.join(", ")
                );
            }
        }
    }

    // Synthetic/minimal test stores without a summaries DB can still be addressed by exact id.
    let direct = root
        .join("brain")
        .join(id_or_prefix)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    if direct.exists() {
        return Ok(ConversationMeta {
            id: id_or_prefix.to_owned(),
            title: None,
            workspace: None,
        });
    }

    bail!("no agy conversation matching '{id_or_prefix}'");
}

fn to_meta(id: String, title: Option<String>, uris: Option<String>) -> ConversationMeta {
    ConversationMeta {
        id,
        title: title.filter(|t| !t.trim().is_empty()),
        workspace: uris.as_deref().and_then(workspace_from_uris),
    }
}

fn reduce_jsonl(meta: &ConversationMeta, raw: &str, options: ReduceOptions) -> Result<Digest> {
    let mut stats = ReductionStats {
        raw_bytes: raw.len(),
        ..Default::default()
    };
    let mut events = Vec::new();
    let mut pending: VecDeque<PendingTool> = VecDeque::new();

    for (line_no, line) in raw.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        stats.messages_read += 1;
        let step: RawStep = serde_json::from_str(line)
            .with_context(|| format!("parsing transcript.jsonl line {}", line_no + 1))?;
        let ts = step
            .created_at
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|dt| dt.with_timezone(&Utc));

        if step.step_type != "GENERIC" {
            flush_pending(&mut pending, &mut events);
        }

        match step.step_type.as_str() {
            "USER_INPUT" => {
                if let Some(raw_text) = step.content.as_deref() {
                    let clean = unwrap_tag(raw_text, "USER_REQUEST")
                        .unwrap_or(raw_text)
                        .trim();
                    if !clean.is_empty() {
                        events.push(Event {
                            id: format!("step-{}", step.step_index),
                            ts,
                            kind: EventKind::User,
                            text: Some(clean.to_owned()),
                            tool: None,
                        });
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(thinking) = &step.thinking {
                    stats.reasoning_dropped += 1;
                    stats.reasoning_bytes += thinking.len();
                }
                if let Some(text) = step
                    .content
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    events.push(Event {
                        id: format!("step-{}#text", step.step_index),
                        ts,
                        kind: EventKind::Assistant,
                        text: Some(text.to_owned()),
                        tool: None,
                    });
                }
                for (idx, tc) in step.tool_calls.iter().enumerate() {
                    let normalized = normalize_args(&tc.args);
                    pending.push_back(PendingTool {
                        event_id: format!("step-{}#tool-{idx}", step.step_index),
                        ts,
                        name: tc.name.clone(),
                        command: extract_command(&normalized),
                        paths: extract_paths(&normalized),
                        input: summarize_input(
                            &normalized,
                            options.max_tool_input_chars,
                            options.compact_file_bodies,
                            &mut stats,
                        ),
                    });
                }
                if let Some(err) = step
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    events.push(Event {
                        id: format!("step-{}#error", step.step_index),
                        ts,
                        kind: EventKind::Error,
                        text: Some(err.to_owned()),
                        tool: None,
                    });
                }
            }
            "GENERIC" => {
                let raw_out = step.content.as_deref().unwrap_or("");
                let cleaned = strip_tool_timestamps(raw_out).trim();
                let is_err = step.status.eq_ignore_ascii_case("ERROR") || command_failed(cleaned);
                let (output, truncated) = if cleaned.is_empty() {
                    (None, false)
                } else {
                    let (short, trunc) = truncate_chars(cleaned, options.max_tool_output_chars);
                    (Some(short), trunc)
                };
                if truncated {
                    stats.tool_outputs_truncated += 1;
                }

                if let Some(call) = pending.pop_front() {
                    events.push(Event {
                        id: call.event_id,
                        ts: call.ts.or(ts),
                        kind: EventKind::ToolCall,
                        text: None,
                        tool: Some(ToolEvent {
                            name: call.name,
                            status: if is_err { "error" } else { "completed" }.to_owned(),
                            command: call.command,
                            paths: call.paths,
                            input: call.input,
                            output,
                            error: None,
                        }),
                    });
                } else if let Some(out_text) = output {
                    events.push(Event {
                        id: format!("step-{}", step.step_index),
                        ts,
                        kind: EventKind::ToolCall,
                        text: None,
                        tool: Some(ToolEvent {
                            name: "tool_result".to_owned(),
                            status: if is_err { "error" } else { "completed" }.to_owned(),
                            command: None,
                            paths: Vec::new(),
                            input: None,
                            output: Some(out_text),
                            error: None,
                        }),
                    });
                }
            }
            "CHECKPOINT" => {
                if let Some(text) = step
                    .content
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    events.push(Event {
                        id: format!("step-{}", step.step_index),
                        ts,
                        kind: EventKind::Compaction,
                        text: Some(text.to_owned()),
                        tool: None,
                    });
                }
            }
            "SYSTEM_MESSAGE" => {
                if let Some(raw_text) = step.content.as_deref() {
                    let body = unwrap_tag(raw_text, "SYSTEM_MESSAGE")
                        .unwrap_or(raw_text)
                        .trim();
                    if !body.is_empty() {
                        let (short, truncated) =
                            truncate_chars(body, options.max_tool_output_chars);
                        if truncated {
                            stats.tool_outputs_truncated += 1;
                        }
                        events.push(Event {
                            id: format!("step-{}", step.step_index),
                            ts,
                            kind: EventKind::Synthetic,
                            text: Some(short),
                            tool: None,
                        });
                    }
                }
            }
            "ERROR_MESSAGE" => {
                let err_text = step
                    .error
                    .as_deref()
                    .or(step.content.as_deref())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                if let Some(text) = err_text {
                    events.push(Event {
                        id: format!("step-{}", step.step_index),
                        ts,
                        kind: EventKind::Error,
                        text: Some(text.to_owned()),
                        tool: None,
                    });
                }
            }
            other => {
                events.push(Event {
                    id: format!("step-{}", step.step_index),
                    ts,
                    kind: EventKind::Synthetic,
                    text: Some(format!("[unknown step_type={other}]")),
                    tool: None,
                });
            }
        }
    }

    flush_pending(&mut pending, &mut events);
    stats.reduced_bytes = serde_json::to_vec(&events)?.len();

    Ok(Digest {
        runtime: Runtime::Agy,
        session_id: meta.id.clone(),
        title: meta.title.clone(),
        workspace: meta.workspace.clone(),
        stats,
        events,
    })
}

fn flush_pending(pending: &mut VecDeque<PendingTool>, events: &mut Vec<Event>) {
    while let Some(call) = pending.pop_front() {
        events.push(Event {
            id: call.event_id,
            ts: call.ts,
            kind: EventKind::ToolCall,
            text: None,
            tool: Some(ToolEvent {
                name: call.name,
                status: "pending".to_owned(),
                command: call.command,
                paths: call.paths,
                input: call.input,
                output: None,
                error: None,
            }),
        });
    }
}

/// `transcript.jsonl` stores tool arg values as JSON-encoded strings (e.g. `"\"git status\""`).
fn normalize_args(args: &Map<String, Value>) -> Value {
    let mut out = Map::with_capacity(args.len());
    for (k, v) in args {
        let decoded = match v {
            Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or_else(|_| v.clone()),
            _ => v.clone(),
        };
        out.insert(k.clone(), decoded);
    }
    Value::Object(out)
}

fn unwrap_tag<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    Some(&text[start..end])
}

fn strip_tool_timestamps(text: &str) -> &str {
    let mut rest = text;
    for prefix in ["Created At:", "Completed At:"] {
        if rest.starts_with(prefix)
            && let Some(idx) = rest.find('\n')
        {
            rest = &rest[idx + 1..];
        }
    }
    rest
}

fn command_failed(text: &str) -> bool {
    for line in text.lines().take(4) {
        if let Some(code_str) = line.strip_prefix("Command exited with code ") {
            let code = code_str.trim_end_matches('.').trim();
            if code != "0" {
                return true;
            }
        }
    }
    false
}
