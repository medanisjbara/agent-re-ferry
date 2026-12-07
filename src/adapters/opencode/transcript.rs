//! OpenCode transcript reader and deterministic reducer.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use chrono::DateTime;
use rusqlite::{Connection, OptionalExtension};
use serde_json::Value;

use crate::model::Runtime;
use crate::transcript::{Digest, Event, EventKind, ReductionStats, ToolEvent, truncate_chars};

/// Caps for deterministic reduction.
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

struct SessionMeta {
    id: String,
    title: Option<String>,
    workspace: Option<PathBuf>,
}

struct RawMessage {
    id: String,
    kind: String,
    time_created: i64,
    data: String,
}

struct RawPart {
    ordinal: i64,
    kind: String,
    data: String,
}

/// Resolves an exact or unique-prefix session id and produces its reduced digest.
pub fn digest_session(
    conn: &Connection,
    id_or_prefix: &str,
    options: ReduceOptions,
) -> Result<Digest> {
    let meta = resolve_session(conn, id_or_prefix)?;
    let messages = load_messages(conn, &meta.id)?;
    let mut parts_by_msg = load_parts(conn, &meta.id)?;

    let mut stats = ReductionStats {
        messages_read: messages.len(),
        ..Default::default()
    };
    let mut events = Vec::new();

    for msg in messages {
        stats.raw_bytes += msg.data.len();
        let data: Value = serde_json::from_str(&msg.data)
            .with_context(|| format!("parsing message {} JSON", msg.id))?;
        let ts = DateTime::from_timestamp_millis(msg.time_created);
        let msg_parts = parts_by_msg.remove(&msg.id).unwrap_or_default();
        for part in &msg_parts {
            stats.raw_bytes += part.data.len();
        }

        reduce_message(&msg, &data, msg_parts, ts, options, &mut stats, &mut events)?;
    }

    stats.reduced_bytes = serde_json::to_vec(&events)?.len();

    Ok(Digest {
        runtime: Runtime::OpenCode,
        session_id: meta.id,
        title: meta.title,
        workspace: meta.workspace,
        stats,
        events,
    })
}

fn resolve_session(conn: &Connection, id_or_prefix: &str) -> Result<SessionMeta> {
    let exact = conn
        .query_row(
            "select id, title, directory from session_v2 where id = ?1",
            [id_or_prefix],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;

    if let Some((id, title, directory)) = exact {
        return Ok(to_session_meta(id, title, directory));
    }

    let mut stmt = conn.prepare(
        "select id, title, directory from session_v2
         where substr(id, 1, length(?1)) = ?1
         order by time_updated desc
         limit 10",
    )?;
    let mut matches = stmt
        .query_map([id_or_prefix], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    match matches.len() {
        0 => bail!("no opencode session matching '{id_or_prefix}'"),
        1 => {
            let (id, title, directory) = matches.remove(0);
            Ok(to_session_meta(id, title, directory))
        }
        _ => {
            let ids: Vec<&str> = matches.iter().map(|(id, _, _)| id.as_str()).collect();
            bail!(
                "ambiguous session prefix '{id_or_prefix}' matches: {}",
                ids.join(", ")
            );
        }
    }
}

fn to_session_meta(id: String, title: Option<String>, directory: String) -> SessionMeta {
    SessionMeta {
        id,
        title: title.filter(|t| !t.trim().is_empty()),
        workspace: (!directory.trim().is_empty()).then(|| PathBuf::from(directory)),
    }
}

fn load_messages(conn: &Connection, session_id: &str) -> Result<Vec<RawMessage>> {
    let mut stmt = conn.prepare(
        "select id, type, time_created, data
         from session_message
         where session_id = ?1
         order by seq asc, time_created asc, id asc",
    )?;
    let rows = stmt
        .query_map([session_id], |row| {
            Ok(RawMessage {
                id: row.get(0)?,
                kind: row.get(1)?,
                time_created: row.get(2)?,
                data: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

fn load_parts(conn: &Connection, session_id: &str) -> Result<HashMap<String, Vec<RawPart>>> {
    let mut stmt = conn.prepare(
        "select message_id, ordinal, type, data
         from session_part
         where session_id = ?1
         order by message_id asc, ordinal asc",
    )?;
    let mut by_msg: HashMap<String, Vec<RawPart>> = HashMap::new();
    let rows = stmt.query_map([session_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            RawPart {
                ordinal: row.get(1)?,
                kind: row.get(2)?,
                data: row.get(3)?,
            },
        ))
    })?;
    for row in rows {
        let (msg_id, part) = row?;
        by_msg.entry(msg_id).or_default().push(part);
    }
    Ok(by_msg)
}

fn reduce_message(
    msg: &RawMessage,
    data: &Value,
    parts: Vec<RawPart>,
    ts: Option<DateTime<chrono::Utc>>,
    options: ReduceOptions,
    stats: &mut ReductionStats,
    events: &mut Vec<Event>,
) -> Result<()> {
    match msg.kind.as_str() {
        "idle" | "model-switched" | "agent-switched" => {
            stats.idle_dropped += 1;
        }
        "system" => {
            stats.system_dropped += 1;
        }
        "user" => {
            if let Some(text) = non_empty_str(data.get("text")) {
                events.push(Event {
                    id: msg.id.clone(),
                    ts,
                    kind: EventKind::User,
                    text: Some(text.to_owned()),
                    tool: None,
                });
            }
        }
        "synthetic" => {
            if let Some(text) = non_empty_str(data.get("text")) {
                let is_peer = data
                    .get("metadata")
                    .and_then(|m| m.get("peerMessage"))
                    .is_some();
                events.push(Event {
                    id: msg.id.clone(),
                    ts,
                    kind: if is_peer {
                        EventKind::Peer
                    } else {
                        EventKind::Synthetic
                    },
                    text: Some(text.to_owned()),
                    tool: None,
                });
            }
        }
        "compaction" => {
            if let Some(summary) = non_empty_str(data.get("summary")) {
                events.push(Event {
                    id: msg.id.clone(),
                    ts,
                    kind: EventKind::Compaction,
                    text: Some(summary.to_owned()),
                    tool: None,
                });
            }
        }
        "location-switched" => {
            let prev = data
                .get("previous")
                .and_then(|p| p.get("location"))
                .and_then(|l| l.get("directory"))
                .and_then(Value::as_str);
            let next = data
                .get("location")
                .and_then(|l| l.get("directory"))
                .and_then(Value::as_str);
            if let Some(dir) = next {
                let text = match prev {
                    Some(p) if !p.is_empty() => format!("{p} -> {dir}"),
                    _ => dir.to_owned(),
                };
                events.push(Event {
                    id: msg.id.clone(),
                    ts,
                    kind: EventKind::LocationSwitch,
                    text: Some(text),
                    tool: None,
                });
            } else {
                stats.meta_dropped += 1;
            }
        }
        "assistant" => {
            reduce_assistant(msg, data, parts, ts, options, stats, events)?;
        }
        _ => {
            stats.meta_dropped += 1;
        }
    }
    Ok(())
}

fn reduce_assistant(
    msg: &RawMessage,
    data: &Value,
    parts: Vec<RawPart>,
    ts: Option<DateTime<chrono::Utc>>,
    options: ReduceOptions,
    stats: &mut ReductionStats,
    events: &mut Vec<Event>,
) -> Result<()> {
    // Newer OpenCode stores parts in `session_part`; older versions stored them inline in `data.content`.
    if !parts.is_empty() {
        for part in parts {
            let part_val: Value = serde_json::from_str(&part.data)
                .with_context(|| format!("parsing part {}#{} JSON", msg.id, part.ordinal))?;
            let event_id = format!("{}#{}", msg.id, part.ordinal);
            reduce_part(
                &event_id,
                &part.kind,
                &part_val,
                part.data.len(),
                ts,
                options,
                stats,
                events,
            );
        }
    } else if let Some(inline) = data.get("content").and_then(Value::as_array) {
        for (idx, part_val) in inline.iter().enumerate() {
            let kind = part_val
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let raw_len = serde_json::to_vec(part_val).map(|v| v.len()).unwrap_or(0);
            let event_id = format!("{}#{idx}", msg.id);
            reduce_part(
                &event_id, kind, part_val, raw_len, ts, options, stats, events,
            );
        }
    }

    if let Some(err) = data.get("error").filter(|e| !e.is_null()) {
        let err_type = err.get("type").and_then(Value::as_str).unwrap_or("error");
        let message = err
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| err.to_string());
        events.push(Event {
            id: format!("{}#error", msg.id),
            ts,
            kind: EventKind::Error,
            text: Some(format!("{err_type}: {message}")),
            tool: None,
        });
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn reduce_part(
    event_id: &str,
    kind: &str,
    part: &Value,
    raw_len: usize,
    ts: Option<DateTime<chrono::Utc>>,
    options: ReduceOptions,
    stats: &mut ReductionStats,
    events: &mut Vec<Event>,
) {
    match kind {
        "reasoning" => {
            stats.reasoning_dropped += 1;
            stats.reasoning_bytes += raw_len;
        }
        "text" => {
            if let Some(text) = non_empty_str(part.get("text")) {
                events.push(Event {
                    id: event_id.to_owned(),
                    ts,
                    kind: EventKind::Assistant,
                    text: Some(text.to_owned()),
                    tool: None,
                });
            }
        }
        "tool" => {
            let tool = reduce_tool_part(part, options, stats);
            events.push(Event {
                id: event_id.to_owned(),
                ts,
                kind: EventKind::ToolCall,
                text: None,
                tool: Some(tool),
            });
        }
        _ => {
            stats.meta_dropped += 1;
        }
    }
}

fn reduce_tool_part(part: &Value, options: ReduceOptions, stats: &mut ReductionStats) -> ToolEvent {
    let name = part
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let state = part.get("state").unwrap_or(&Value::Null);
    let status = state
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_owned();
    let error = non_empty_str(state.get("error")).map(str::to_owned);

    let raw_input = state.get("input");
    let command = raw_input.and_then(extract_command);
    let paths = raw_input.map(extract_paths).unwrap_or_default();
    let input = raw_input.and_then(|val| summarize_input(val, options.max_tool_input_chars, stats));

    let raw_output = extract_tool_output(state);
    let output = raw_output.map(|text| {
        let (short, truncated) = truncate_chars(&text, options.max_tool_output_chars);
        if truncated {
            stats.tool_outputs_truncated += 1;
        }
        short
    });

    ToolEvent {
        name,
        status,
        command,
        paths,
        input,
        output,
        error,
    }
}

fn extract_command(input: &Value) -> Option<String> {
    for key in ["command", "CommandLine"] {
        if let Some(cmd) = non_empty_str(input.get(key)) {
            return Some(cmd.to_owned());
        }
    }
    None
}

fn extract_paths(input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for key in ["path", "filePath", "Path", "TargetFile", "AbsolutePath"] {
        if let Some(path) = non_empty_str(input.get(key))
            && !paths.iter().any(|existing| existing == path)
        {
            paths.push(path.to_owned());
        }
    }
    paths
}

fn summarize_input(input: &Value, max_chars: usize, stats: &mut ReductionStats) -> Option<String> {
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

    // Replace large file-body fields (`content`, `newString`, `oldString`) with a byte/char count
    // so edit/write calls don't embed entire source files into the reduced timeline.
    let mut compact = serde_json::Map::with_capacity(map.len());
    for (key, value) in map {
        if matches!(
            key.as_str(),
            "content" | "newString" | "oldString" | "Replacement" | "Target" | "CodeContent"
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

fn extract_tool_output(state: &Value) -> Option<String> {
    let content = state.get("content")?.as_array()?;
    let mut chunks = Vec::new();
    for item in content {
        if item.get("type").and_then(Value::as_str) == Some("text")
            && let Some(text) = non_empty_str(item.get("text"))
        {
            chunks.push(text);
        }
    }
    if chunks.is_empty() {
        None
    } else {
        Some(chunks.join("\n"))
    }
}

fn non_empty_str(val: Option<&Value>) -> Option<&str> {
    val.and_then(Value::as_str).filter(|s| !s.trim().is_empty())
}
