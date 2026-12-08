//! Output for the read-only commands: a scannable table, or JSON for scripts.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::model::{Runtime, Session};
use crate::transcript::{Digest, EventKind};

const MAX_TITLE: usize = 64;
const MAX_WORKSPACE: usize = 28;
const SHORT_ID: usize = 8;

pub fn json<T: serde::Serialize + ?Sized>(value: &T) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

pub fn digest_text(digest: &Digest) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "session: {} ({})",
        digest.session_id,
        digest.runtime.as_str()
    )?;
    if let Some(title) = &digest.title {
        writeln!(out, "title:   {title}")?;
    }
    if let Some(workspace) = &digest.workspace {
        writeln!(out, "workdir: {}", workspace.display())?;
    }
    let stats = &digest.stats;
    writeln!(
        out,
        "reduced: {} -> {} (-{:.1}%) · {} events · dropped {} reasoning ({}), {} idle, {} system · truncated {} tool inputs, {} tool outputs",
        human_bytes(stats.raw_bytes),
        human_bytes(stats.reduced_bytes),
        stats.reduction_percent(),
        digest.events.len(),
        stats.reasoning_dropped,
        human_bytes(stats.reasoning_bytes),
        stats.idle_dropped,
        stats.system_dropped,
        stats.tool_inputs_truncated,
        stats.tool_outputs_truncated,
    )?;
    writeln!(out, "{}", "-".repeat(80))?;

    for event in &digest.events {
        let ts = event
            .ts
            .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "-".to_owned());
        match event.kind {
            EventKind::ToolCall => {
                if let Some(tool) = &event.tool {
                    writeln!(out, "\n[{ts}] [TOOL {} ({})]", tool.name, tool.status)?;
                    if let Some(cmd) = &tool.command {
                        writeln!(out, "  cmd: {cmd}")?;
                    }
                    if !tool.paths.is_empty() {
                        writeln!(out, "  paths: {}", tool.paths.join(", "))?;
                    }
                    if let Some(input) = &tool.input
                        && tool.command.is_none()
                    {
                        writeln!(out, "  input: {input}")?;
                    }
                    if let Some(err) = &tool.error {
                        writeln!(out, "  error: {err}")?;
                    }
                    if let Some(output) = &tool.output {
                        for line in output.lines() {
                            writeln!(out, "  | {line}")?;
                        }
                    }
                }
            }
            _ => {
                writeln!(out, "\n[{ts}] [{}]", event.kind.label())?;
                if let Some(text) = &event.text {
                    writeln!(out, "{text}")?;
                }
            }
        }
    }
    Ok(())
}

fn human_bytes(bytes: usize) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn ids(sessions: &[Session]) -> Result<()> {
    let mut out = io::stdout().lock();
    let (ordered, _) = order_tree(sessions);
    for (_, session) in ordered {
        writeln!(out, "{}", session.id)?;
    }
    Ok(())
}

pub fn table(sessions: &[Session], hidden_subagents: usize) -> Result<()> {
    let mut out = io::stdout().lock();
    if sessions.is_empty() {
        if hidden_subagents > 0 {
            writeln!(
                out,
                "no root sessions ({hidden_subagents} subagents hidden; pass -a to show)"
            )?;
        } else {
            writeln!(out, "no sessions")?;
        }
        return Ok(());
    }

    let now = Utc::now();
    let (ordered, root_count) = order_tree(sessions);

    let rows: Vec<Row> = ordered
        .iter()
        .map(|(depth, session)| Row {
            runtime: session.runtime.as_str(),
            age: age(session.updated_at, now),
            steps: session.steps.to_string(),
            id: format!("{}{}", indent(*depth, &session.id), last_marker(session)),
            workspace: truncate(
                &short_workspace(session.workspace.as_deref()),
                MAX_WORKSPACE,
            ),
            title: truncate(&session.label(), MAX_TITLE),
        })
        .collect();

    let runtime_width = rows
        .iter()
        .map(|row| row.runtime.len())
        .max()
        .unwrap_or(0)
        .max("RUNTIME".len());
    let age_width = width(&rows, |row| &row.age).max("AGE".len());
    let steps_width = width(&rows, |row| &row.steps).max("STEPS".len());
    let id_width = width(&rows, |row| &row.id).max("ID".len());
    let workspace_width = width(&rows, |row| &row.workspace).max("WORKSPACE".len());

    writeln!(
        out,
        "{:runtime_width$}  {:age_width$}  {:>steps_width$}  {:id_width$}  {:workspace_width$}  TITLE",
        "RUNTIME", "AGE", "STEPS", "ID", "WORKSPACE"
    )?;
    for row in &rows {
        writeln!(
            out,
            "{:runtime_width$}  {:age_width$}  {:>steps_width$}  {:id_width$}  {:workspace_width$}  {}",
            row.runtime, row.age, row.steps, row.id, row.workspace, row.title
        )?;
    }

    let subagents = sessions.len() - root_count;
    if hidden_subagents > 0 {
        write!(
            out,
            "\n{} sessions ({hidden_subagents} subagents hidden; pass -a to show)",
            sessions.len()
        )?;
    } else {
        write!(
            out,
            "\n{} sessions · {root_count} roots · {subagents} subagent",
            sessions.len()
        )?;
    }
    if sessions.iter().any(|session| session.last_for_workspace) {
        write!(out, " · * = last in workspace")?;
    }
    writeln!(out)?;
    Ok(())
}

fn order_tree(sessions: &[Session]) -> (Vec<(u32, &Session)>, usize) {
    let known: HashSet<(Runtime, &str)> = sessions
        .iter()
        .map(|session| (session.runtime, session.id.as_str()))
        .collect();
    let mut children: HashMap<(Runtime, &str), Vec<&Session>> = HashMap::new();
    let mut roots: Vec<&Session> = Vec::new();
    for session in sessions {
        match session.parent.as_deref() {
            Some(parent) if known.contains(&(session.runtime, parent)) => {
                children
                    .entry((session.runtime, parent))
                    .or_default()
                    .push(session);
            }
            _ => roots.push(session),
        }
    }

    let root_count = roots.len();
    let mut ordered = Vec::with_capacity(sessions.len());
    for root in roots {
        push_tree(root, 0, &children, &mut ordered);
    }
    (ordered, root_count)
}

struct Row {
    runtime: &'static str,
    age: String,
    steps: String,
    id: String,
    workspace: String,
    title: String,
}

fn push_tree<'a>(
    session: &'a Session,
    depth: u32,
    children: &HashMap<(Runtime, &'a str), Vec<&'a Session>>,
    ordered: &mut Vec<(u32, &'a Session)>,
) {
    ordered.push((depth, session));
    if let Some(kids) = children.get(&(session.runtime, session.id.as_str())) {
        for kid in kids {
            push_tree(kid, depth + 1, children, ordered);
        }
    }
}

fn width<F>(rows: &[Row], field: F) -> usize
where
    F: Fn(&Row) -> &String,
{
    rows.iter()
        .map(|row| field(row).chars().count())
        .max()
        .unwrap_or(0)
}

fn indent(depth: u32, id: &str) -> String {
    if depth == 0 {
        return short_id(id);
    }
    format!("{}{}", "  ".repeat(depth as usize), render_glyph(id))
}

/// Kept as a free function so `indent` stays testable without a clock.
fn render_glyph(id: &str) -> String {
    format!("└ {}", short_id(id))
}

fn short_id(id: &str) -> String {
    let take = if id.starts_with("ses_") {
        SHORT_ID + 4
    } else {
        SHORT_ID
    };
    id.chars().take(take).collect()
}

fn last_marker(session: &Session) -> &'static str {
    if session.last_for_workspace { "*" } else { "" }
}

fn age(updated: Option<DateTime<Utc>>, now: DateTime<Utc>) -> String {
    let Some(then) = updated else {
        return "-".to_owned();
    };
    let seconds = (now - then).num_seconds().max(0);
    match seconds {
        0..=59 => "now".to_owned(),
        60..=3_599 => format!("{}m", seconds / 60),
        3_600..=86_399 => format!("{}h", seconds / 3_600),
        86_400..=2_591_999 => format!("{}d", seconds / 86_400),
        _ => format!("{}mo", seconds / 2_592_000),
    }
}

/// Last two path components: `repos/kobo` rather than the whole absolute path.
fn short_workspace(workspace: Option<&Path>) -> String {
    let Some(path) = workspace else {
        return "-".to_owned();
    };
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    match parts.len() {
        0 => path.display().to_string(),
        1 => parts[0].clone(),
        n => format!("{}/{}", parts[n - 2], parts[n - 1]),
    }
}

fn truncate(value: &str, max: usize) -> String {
    let mut chars = value.chars();
    let head: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Runtime;
    use chrono::TimeZone;

    fn session(id: &str, parent: Option<&str>, last: bool) -> Session {
        Session {
            runtime: Runtime::Agy,
            id: id.to_owned(),
            title: Some(format!("title {id}")),
            preview: None,
            workspace: Some(Path::new("/home/u/repos/proj").to_path_buf()),
            updated_at: None,
            steps: 1,
            parent: parent.map(str::to_owned),
            depth: u32::from(parent.is_some()),
            status: String::new(),
            last_for_workspace: last,
        }
    }

    #[test]
    fn ages_read_like_a_person_wrote_them() {
        let now = Utc.with_ymd_and_hms(2026, 12, 7, 12, 0, 0).unwrap();
        let at = |seconds: i64| Some(now - chrono::Duration::seconds(seconds));

        assert_eq!(age(at(0), now), "now");
        assert_eq!(age(at(59), now), "now");
        assert_eq!(age(at(60), now), "1m");
        assert_eq!(age(at(3_600), now), "1h");
        assert_eq!(age(at(86_400), now), "1d");
        assert_eq!(age(at(2_592_000), now), "1mo");
        assert_eq!(age(None, now), "-");
    }

    #[test]
    fn workspaces_keep_the_last_two_components() {
        assert_eq!(
            short_workspace(Some(Path::new("/home/u/workdir/repos/kobo"))),
            "repos/kobo"
        );
        assert_eq!(short_workspace(Some(Path::new("/home/u"))), "home/u");
        assert_eq!(short_workspace(None), "-");
    }

    #[test]
    fn truncation_is_char_safe_and_marks_the_cut() {
        assert_eq!(truncate("short", 10), "short");
        assert_eq!(truncate("abcdef", 3), "abc…");
        assert_eq!(truncate("héllo wörld", 5), "héllo…");
    }

    #[test]
    fn children_carry_their_parent_above_them() {
        let parent = session("aaaaaaaa-1111", None, true);
        let child = session("bbbbbbbb-2222", Some("aaaaaaaa-1111"), false);
        let sessions = vec![parent, child];

        let known: HashSet<(Runtime, &str)> = sessions
            .iter()
            .map(|s| (s.runtime, s.id.as_str()))
            .collect();
        let mut children: HashMap<(Runtime, &str), Vec<&Session>> = HashMap::new();
        let mut roots = Vec::new();
        for session in &sessions {
            match session.parent.as_deref() {
                Some(parent) if known.contains(&(session.runtime, parent)) => children
                    .entry((session.runtime, parent))
                    .or_default()
                    .push(session),
                _ => roots.push(session),
            }
        }

        let mut ordered = Vec::new();
        for root in roots {
            push_tree(root, 0, &children, &mut ordered);
        }

        assert_eq!(ordered.len(), 2);
        assert_eq!(ordered[0].1.id, "aaaaaaaa-1111");
        assert_eq!(ordered[1].0, 1);
        assert_eq!(ordered[1].1.id, "bbbbbbbb-2222");
        assert_eq!(indent(1, "bbbbbbbb-2222"), "  └ bbbbbbbb");
        assert_eq!(short_id("ses_daed8e465ffecmAKPGJ34yUN56"), "ses_daed8e46");
    }
}
