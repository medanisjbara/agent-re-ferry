//! Output for the read-only commands: a scannable table, or JSON for scripts.

use std::collections::{HashMap, HashSet};
use std::io::{self, Write};
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::model::{
    AgentDetail, AgentSummary, DeliveryRecord, Persona, PersonaDetail, Runtime, Session,
};
use crate::transcript::{AgentDigest, Digest, Event, EventKind};

const MAX_TITLE: usize = 64;
const MAX_WORKSPACE: usize = 28;
const SHORT_ID: usize = 8;

pub fn json<T: serde::Serialize + ?Sized>(value: &T) -> Result<()> {
    let mut out = io::stdout().lock();
    serde_json::to_writer_pretty(&mut out, value)?;
    writeln!(out)?;
    Ok(())
}

pub fn digest_text(digest: &Digest, filtered: bool) -> Result<()> {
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
    if filtered {
        writeln!(
            out,
            "(filtered view: {} event(s) shown; reduction stats cover the whole session)",
            digest.events.len()
        )?;
        writeln!(out, "{}", "-".repeat(80))?;
    }
    write_events(&mut out, &digest.events)
}

pub fn digest_stat_text(summary: &crate::transcript::DigestSummary) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "session: {} ({})",
        summary.session_id,
        summary.runtime.as_str()
    )?;
    if let Some(title) = &summary.title {
        writeln!(out, "title:   {title}")?;
    }
    writeln!(out, "events:  {}", summary.events)?;
    writeln!(
        out,
        "  user {} · assistant {} · tool {} ({} failed) · errors {} · compaction {} · other {}",
        summary.user,
        summary.assistant,
        summary.tool_calls,
        summary.failed_tools,
        summary.errors,
        summary.compactions,
        summary.other
    )?;
    writeln!(out, "files:   {}", summary.files)?;
    writeln!(
        out,
        "size:    ~{} of reduced text",
        human_bytes(summary.reduced_bytes)
    )?;
    Ok(())
}

pub fn agent_digest_text(digest: &AgentDigest, marked_seen: bool) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "agent:  {} ({})", digest.agent_name, digest.agent_id)?;
    let target = if digest.target_runtime == "*" {
        "global".to_owned()
    } else {
        format!("{}:{}", digest.target_runtime, digest.target_session_id)
    };
    writeln!(
        out,
        "target: {target} · {} unseen event(s) across {} hop(s){}",
        digest.total_unseen_events,
        digest.hops.len(),
        if marked_seen { " · marked seen" } else { "" }
    )?;
    if digest.total_unseen_events == 0 {
        writeln!(out, "\n(up to date — no unseen events)")?;
        return Ok(());
    }

    for hop in &digest.hops {
        writeln!(out, "\n{}", "=".repeat(80))?;
        writeln!(
            out,
            "hop {}: {}:{} (+{} unseen / {} total, skipped {}{})",
            hop.seq,
            hop.digest.runtime.as_str(),
            hop.digest.session_id,
            hop.digest.events.len(),
            hop.total_events,
            hop.skipped_events,
            if hop.cursor_reset {
                ", cursor reset"
            } else {
                ""
            }
        )?;
        if let Some(title) = &hop.digest.title {
            writeln!(out, "title: {title}")?;
        }
        if hop.digest.events.is_empty() {
            writeln!(out, "(no new events)")?;
            continue;
        }
        write_events(&mut out, &hop.digest.events)?;
    }
    Ok(())
}

pub fn handoff_status(detail: &AgentDetail, digest: &AgentDigest) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "agent:  {} ({})", detail.name, detail.id)?;
    let target_hop = detail.hops.iter().find(|h| {
        h.runtime.as_str() == digest.target_runtime && h.session_id == digest.target_session_id
    });
    match target_hop {
        Some(hop) => writeln!(
            out,
            "target: {}:{} (hop {})",
            digest.target_runtime, digest.target_session_id, hop.seq
        )?,
        None => writeln!(
            out,
            "target: {}:{}",
            digest.target_runtime, digest.target_session_id
        )?,
    }
    if let Some(persona) = &detail.persona {
        writeln!(out, "persona: {}", persona.name)?;
    }

    struct Row {
        seq: u32,
        runtime: String,
        session: String,
        unseen: String,
        total: String,
        state: String,
    }
    let rows: Vec<Row> = detail
        .hops
        .iter()
        .map(|hop| {
            let delta = digest.hops.iter().find(|d| d.seq == hop.seq);
            let (unseen, total, state) = match delta {
                Some(d) if d.digest.events.is_empty() => (
                    "+0".to_owned(),
                    d.total_events.to_string(),
                    if d.cursor_reset {
                        "cursor reset"
                    } else {
                        "up to date"
                    }
                    .to_owned(),
                ),
                Some(d) => (
                    format!("+{}", d.digest.events.len()),
                    d.total_events.to_string(),
                    if d.cursor_reset {
                        "cursor reset"
                    } else {
                        "new"
                    }
                    .to_owned(),
                ),
                None => ("(target)".to_owned(), "-".to_owned(), "-".to_owned()),
            };
            Row {
                seq: hop.seq,
                runtime: hop.runtime.as_str().to_owned(),
                session: short_id(&hop.session_id),
                unseen,
                total,
                state,
            }
        })
        .collect();

    let seq_w = rows
        .iter()
        .map(|r| r.seq.to_string().len())
        .max()
        .unwrap_or(1)
        .max("HOP".len());
    let runtime_w = rows
        .iter()
        .map(|r| r.runtime.len())
        .max()
        .unwrap_or(0)
        .max("RUNTIME".len());
    let session_w = rows
        .iter()
        .map(|r| r.session.chars().count())
        .max()
        .unwrap_or(0)
        .max("SESSION".len());
    let unseen_w = rows
        .iter()
        .map(|r| r.unseen.len())
        .max()
        .unwrap_or(0)
        .max("UNSEEN".len());
    let total_w = rows
        .iter()
        .map(|r| r.total.len())
        .max()
        .unwrap_or(0)
        .max("TOTAL".len());

    writeln!(out)?;
    writeln!(
        out,
        "{:>seq_w$}  {:runtime_w$}  {:session_w$}  {:>unseen_w$}  {:>total_w$}  STATE",
        "HOP", "RUNTIME", "SESSION", "UNSEEN", "TOTAL"
    )?;
    for row in &rows {
        writeln!(
            out,
            "{:seq_w$}  {:runtime_w$}  {:session_w$}  {:>unseen_w$}  {:>total_w$}  {}",
            row.seq, row.runtime, row.session, row.unseen, row.total, row.state
        )?;
    }

    writeln!(out)?;
    if digest.total_unseen_events == 0 {
        writeln!(out, "up to date: no unseen events for this target")?;
    } else {
        writeln!(
            out,
            "{} unseen event(s) · 'arferry agent handoff -C {} diff' to read them",
            digest.total_unseen_events, detail.name
        )?;
    }
    Ok(())
}

pub fn agent_diff_stat(digest: &AgentDigest) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "agent:  {} ({})", digest.agent_name, digest.agent_id)?;
    writeln!(
        out,
        "target: {}:{}",
        digest.target_runtime, digest.target_session_id
    )?;
    if digest.total_unseen_events == 0 {
        writeln!(out, "\nnothing unseen")?;
        return Ok(());
    }

    for hop in &digest.hops {
        if hop.digest.events.is_empty() {
            continue;
        }
        let mut user = 0;
        let mut assistant = 0;
        let mut tool = 0;
        let mut failed = 0;
        let mut other = 0;
        let mut files = std::collections::BTreeSet::new();
        let mut bytes = 0;
        for event in &hop.digest.events {
            bytes += serde_json::to_vec(event).map(|v| v.len()).unwrap_or(0);
            match event.kind {
                EventKind::User => user += 1,
                EventKind::Assistant => assistant += 1,
                EventKind::ToolCall => {
                    tool += 1;
                    if let Some(t) = &event.tool {
                        if t.failed() {
                            failed += 1;
                        }
                        files.extend(t.paths.iter().map(String::as_str));
                    }
                }
                _ => other += 1,
            }
        }
        writeln!(
            out,
            "\nhop {} · {}:{} · +{} unseen / {} total{}",
            hop.seq,
            hop.digest.runtime.as_str(),
            hop.digest.session_id,
            hop.digest.events.len(),
            hop.total_events,
            if hop.cursor_reset {
                " · cursor reset"
            } else {
                ""
            }
        )?;
        writeln!(
            out,
            "  user {user} · assistant {assistant} · tool {tool} ({failed} failed) · other {other}"
        )?;
        writeln!(
            out,
            "  files {} · ~{} of reduced text",
            files.len(),
            human_bytes(bytes)
        )?;
    }
    Ok(())
}

pub fn handoff_commit(digest: &AgentDigest, artifact_id: &str) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "agent:  {} ({})", digest.agent_name, digest.agent_id)?;
    writeln!(
        out,
        "target: {}:{}",
        digest.target_runtime, digest.target_session_id
    )?;
    let hops: Vec<_> = digest
        .hops
        .iter()
        .filter(|hop| !hop.digest.events.is_empty())
        .collect();
    writeln!(out, "committed {} hop(s):", hops.len())?;
    for hop in hops {
        writeln!(
            out,
            "  {}:{}  +{} event(s) → {} total",
            hop.digest.runtime.as_str(),
            hop.digest.session_id,
            hop.digest.events.len(),
            hop.total_events
        )?;
    }
    writeln!(
        out,
        "\nartifact: {artifact_id} (arferry agent handoff -C {} show {artifact_id})",
        digest.agent_name
    )?;
    Ok(())
}

pub fn handoff_log(detail: &AgentDetail, deliveries: &[DeliveryRecord]) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "agent:  {} ({})", detail.name, detail.id)?;
    if deliveries.is_empty() {
        writeln!(out, "\nno committed handoffs yet")?;
        return Ok(());
    }

    let now = Utc::now();
    let rows: Vec<(String, String, String, String, String)> = deliveries
        .iter()
        .map(|delivery| {
            (
                delivery.artifact_id.clone(),
                age(Some(delivery.created_at), now),
                format!(
                    "{}:{}",
                    delivery.target_runtime,
                    short_id(&delivery.target_session_id)
                ),
                delivery.hops.len().to_string(),
                delivery.events.to_string(),
            )
        })
        .collect();

    let artifact_w = rows.iter().map(|r| r.0.len()).max().unwrap_or(0).max(8);
    let age_w = rows.iter().map(|r| r.1.len()).max().unwrap_or(0).max(3);
    let target_w = rows.iter().map(|r| r.2.len()).max().unwrap_or(0).max(6);
    let hops_w = rows.iter().map(|r| r.3.len()).max().unwrap_or(0).max(4);
    let events_w = rows.iter().map(|r| r.4.len()).max().unwrap_or(0).max(6);

    writeln!(out)?;
    writeln!(
        out,
        "{:artifact_w$}  {:age_w$}  {:target_w$}  {:>hops_w$}  {:>events_w$}",
        "ARTIFACT", "AGE", "TARGET", "HOPS", "EVENTS"
    )?;
    for (artifact, age, target, hops, events) in &rows {
        writeln!(
            out,
            "{:artifact_w$}  {:age_w$}  {:target_w$}  {:>hops_w$}  {:>events_w$}",
            artifact, age, target, hops, events
        )?;
    }
    writeln!(out, "\n{} delivery(ies)", rows.len())?;
    Ok(())
}

pub fn gc_plan(plan: &crate::gc::Plan) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "GC PLAN (nothing deleted)")?;
    if plan.candidates.is_empty() {
        writeln!(out, "\nno sessions to delete")?;
    } else {
        let now = Utc::now();
        let rows: Vec<(&str, String, String, String, &str)> = plan
            .candidates
            .iter()
            .map(|candidate| {
                (
                    candidate.session.runtime.as_str(),
                    short_id(&candidate.session.id),
                    agent_label(&candidate.owners),
                    age(candidate.session.updated_at, now),
                    candidate.reason,
                )
            })
            .collect();
        let runtime_w = rows.iter().map(|r| r.0.len()).max().unwrap_or(0).max(7);
        let session_w = rows.iter().map(|r| r.1.len()).max().unwrap_or(0).max(7);
        let agent_w = rows.iter().map(|r| r.2.len()).max().unwrap_or(0).max(5);
        let age_w = rows.iter().map(|r| r.3.len()).max().unwrap_or(0).max(3);

        writeln!(out)?;
        writeln!(
            out,
            "{:runtime_w$}  {:session_w$}  {:agent_w$}  {:age_w$}  REASON",
            "RUNTIME", "SESSION", "AGENT", "AGE"
        )?;
        for (runtime, session, agent, age, reason) in &rows {
            writeln!(
                out,
                "{:runtime_w$}  {:session_w$}  {:agent_w$}  {:age_w$}  {reason}",
                runtime, session, agent, age
            )?;
        }
        writeln!(
            out,
            "\n{} session(s) would be deleted. Re-run with --apply to delete them.",
            rows.len()
        )?;
    }
    if plan.skipped_with_children > 0 {
        writeln!(
            out,
            "{} session(s) skipped: they have child sessions (delete the subagents first).",
            plan.skipped_with_children
        )?;
    }
    Ok(())
}

pub fn gc_report(report: &crate::gc::Report) -> Result<()> {
    let mut out = io::stdout().lock();
    for (runtime, id) in &report.deleted {
        writeln!(out, "deleted {} {id}", runtime.as_str())?;
    }
    for warning in &report.warnings {
        writeln!(out, "warning: {warning}")?;
    }
    writeln!(
        out,
        "\n{} session(s) deleted; snapshots stay in the arferry data dir.",
        report.deleted.len()
    )?;
    Ok(())
}

fn write_events(out: &mut impl Write, events: &[Event]) -> Result<()> {
    for event in events {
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

pub(crate) fn human_bytes(bytes: usize) -> String {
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
            id: format!(
                "{}{}{}",
                indent(*depth, &session.id),
                last_marker(session),
                if session.archived { "~" } else { "" }
            ),
            agent: agent_label(&session.owners),
            state: session.hygiene.clone().unwrap_or_default(),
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
    let agent_width = width(&rows, |row| &row.agent).max("AGENT".len());
    let workspace_width = width(&rows, |row| &row.workspace).max("WORKSPACE".len());
    let show_state = rows.iter().any(|row| !row.state.is_empty());
    let state_width = rows
        .iter()
        .map(|row| row.state.chars().count())
        .max()
        .unwrap_or(0)
        .max("STATE".len());

    write!(
        out,
        "{:runtime_width$}  {:age_width$}  {:>steps_width$}  {:id_width$}  {:agent_width$}  {:workspace_width$}  TITLE",
        "RUNTIME", "AGE", "STEPS", "ID", "AGENT", "WORKSPACE"
    )?;
    if show_state {
        write!(out, "  {:state_width$}", "STATE")?;
    }
    writeln!(out)?;
    for row in &rows {
        write!(
            out,
            "{:runtime_width$}  {:age_width$}  {:>steps_width$}  {:id_width$}  {:agent_width$}  {:workspace_width$}  {}",
            row.runtime, row.age, row.steps, row.id, row.agent, row.workspace, row.title
        )?;
        if show_state {
            write!(out, "  {:state_width$}", row.state)?;
        }
        writeln!(out)?;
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
    if sessions.iter().any(|session| session.archived) {
        write!(out, " · ~ = archived")?;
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

pub fn agent_ids(agents: &[AgentSummary]) -> Result<()> {
    let mut out = io::stdout().lock();
    for agent in agents {
        writeln!(out, "{}", agent.id)?;
    }
    Ok(())
}

pub fn agents_table(agents: &[AgentSummary]) -> Result<()> {
    let mut out = io::stdout().lock();
    if agents.is_empty() {
        writeln!(out, "no agents")?;
        return Ok(());
    }

    let now = Utc::now();
    struct AgentRow {
        name: String,
        status: &'static str,
        persona: String,
        hops: String,
        latest: String,
        age: String,
        id: String,
    }

    let rows: Vec<AgentRow> = agents
        .iter()
        .map(|a| {
            let latest = match (a.latest_runtime, a.latest_session.as_deref()) {
                (Some(rt), Some(sid)) => format!("{}:{}", rt.as_str(), short_id(sid)),
                _ => "-".to_owned(),
            };
            AgentRow {
                name: truncate(&a.name, 28),
                status: a.status.as_str(),
                persona: a.persona.clone().unwrap_or_else(|| "-".to_owned()),
                hops: a.hop_count.to_string(),
                latest,
                age: age(Some(a.updated_at), now),
                id: short_id(&a.id),
            }
        })
        .collect();

    let name_w = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    let status_w = rows
        .iter()
        .map(|r| r.status.len())
        .max()
        .unwrap_or(0)
        .max(6);
    let persona_w = rows
        .iter()
        .map(|r| r.persona.chars().count())
        .max()
        .unwrap_or(0)
        .max(7);
    let hops_w = rows.iter().map(|r| r.hops.len()).max().unwrap_or(0).max(4);
    let latest_w = rows
        .iter()
        .map(|r| r.latest.chars().count())
        .max()
        .unwrap_or(0)
        .max(6);
    let age_w = rows.iter().map(|r| r.age.len()).max().unwrap_or(0).max(3);

    writeln!(
        out,
        "{:name_w$}  {:status_w$}  {:persona_w$}  {:>hops_w$}  {:latest_w$}  {:age_w$}  ID",
        "NAME", "STATUS", "PERSONA", "HOPS", "LATEST", "AGE"
    )?;
    for row in &rows {
        writeln!(
            out,
            "{:name_w$}  {:status_w$}  {:persona_w$}  {:>hops_w$}  {:latest_w$}  {:age_w$}  {}",
            row.name, row.status, row.persona, row.hops, row.latest, row.age, row.id
        )?;
    }
    writeln!(out, "\n{} agents", agents.len())?;
    Ok(())
}

pub fn agent_show(detail: &AgentDetail) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "agent:   {} ({})", detail.name, detail.id)?;
    writeln!(out, "status:  {}", detail.status.as_str())?;
    match &detail.persona {
        Some(p) => writeln!(out, "persona: {} ({})", p.name, p.id)?,
        None => writeln!(out, "persona: -")?,
    }
    match &detail.current_target {
        Some(t) => writeln!(out, "target:  {}:{}", t.runtime.as_str(), t.session_id)?,
        None => writeln!(out, "target:  - (latest hop)")?,
    }
    if !detail.parent_ids.is_empty() {
        writeln!(out, "parents: {}", detail.parent_ids.join(", "))?;
    }
    writeln!(
        out,
        "updated: {}",
        detail.updated_at.format("%Y-%m-%d %H:%M:%S UTC")
    )?;
    writeln!(out, "\ntimeline ({} hop(s)):", detail.hops.len())?;
    if detail.hops.is_empty() {
        writeln!(out, "  (no sessions attached)")?;
        return Ok(());
    }
    for hop in &detail.hops {
        let ws = short_workspace(hop.workspace.as_deref());
        writeln!(
            out,
            "  {}. {:8}  {}  [{}]",
            hop.seq,
            hop.runtime.as_str(),
            hop.session_id,
            ws
        )?;
    }
    if !detail.cursors.is_empty() {
        writeln!(out, "\ncursors ({}):", detail.cursors.len())?;
        for c in &detail.cursors {
            let target = if c.target_runtime == "*" {
                "global".to_owned()
            } else {
                format!("{}:{}", c.target_runtime, short_id(&c.target_session_id))
            };
            writeln!(
                out,
                "  {}:{} -> {target}  ({} seen, last={})",
                c.source_runtime.as_str(),
                short_id(&c.source_session_id),
                c.events_seen,
                c.last_event_id
            )?;
        }
    }
    Ok(())
}

pub fn persona_ids(personas: &[Persona]) -> Result<()> {
    let mut out = io::stdout().lock();
    for persona in personas {
        writeln!(out, "{}", persona.id)?;
    }
    Ok(())
}

pub fn personas_table(personas: &[Persona]) -> Result<()> {
    let mut out = io::stdout().lock();
    if personas.is_empty() {
        writeln!(out, "no personas")?;
        return Ok(());
    }

    let now = Utc::now();
    struct PersonaRow {
        name: String,
        age: String,
        id: String,
        prompt: String,
        notes: String,
    }

    let rows: Vec<PersonaRow> = personas
        .iter()
        .map(|p| PersonaRow {
            name: truncate(&p.name, 28),
            age: age(Some(p.updated_at), now),
            id: short_id(&p.id),
            prompt: p
                .prompt_path
                .as_ref()
                .map(|path| truncate(&path.display().to_string(), 32))
                .unwrap_or_else(|| "-".to_owned()),
            notes: truncate(&p.notes, 48),
        })
        .collect();

    let name_w = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0)
        .max(4);
    let age_w = rows.iter().map(|r| r.age.len()).max().unwrap_or(0).max(3);
    let id_w = rows.iter().map(|r| r.id.len()).max().unwrap_or(0).max(2);
    let prompt_w = rows
        .iter()
        .map(|r| r.prompt.chars().count())
        .max()
        .unwrap_or(0)
        .max(6);

    writeln!(
        out,
        "{:name_w$}  {:age_w$}  {:id_w$}  {:prompt_w$}  NOTES",
        "NAME", "AGE", "ID", "PROMPT"
    )?;
    for row in &rows {
        writeln!(
            out,
            "{:name_w$}  {:age_w$}  {:id_w$}  {:prompt_w$}  {}",
            row.name, row.age, row.id, row.prompt, row.notes
        )?;
    }
    writeln!(out, "\n{} personas", personas.len())?;
    Ok(())
}

pub fn persona_show(detail: &PersonaDetail) -> Result<()> {
    let mut out = io::stdout().lock();
    let p = &detail.persona;
    writeln!(out, "persona: {} ({})", p.name, p.id)?;
    if let Some(prompt) = &p.prompt_path {
        writeln!(out, "prompt:  {}", prompt.display())?;
    }
    if !p.notes.trim().is_empty() {
        writeln!(out, "notes:   {}", p.notes)?;
    }
    writeln!(
        out,
        "updated: {}",
        p.updated_at.format("%Y-%m-%d %H:%M:%S UTC")
    )?;
    writeln!(out, "\nagents ({}):", detail.agents.len())?;
    if detail.agents.is_empty() {
        writeln!(out, "  (none)")?;
    } else {
        for a in &detail.agents {
            writeln!(
                out,
                "  {} ({}, {}, {} hop(s))",
                a.name,
                a.id,
                a.status.as_str(),
                a.hop_count
            )?;
        }
    }
    Ok(())
}

struct Row {
    runtime: &'static str,
    age: String,
    steps: String,
    id: String,
    agent: String,
    state: String,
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
    let take = if id.starts_with("ses_") || id.starts_with("per_") {
        SHORT_ID + 4
    } else if id.starts_with("ag_") {
        SHORT_ID + 3
    } else {
        SHORT_ID
    };
    id.chars().take(take).collect()
}

fn last_marker(session: &Session) -> &'static str {
    if session.last_for_workspace { "*" } else { "" }
}

/// First owning agent plus a `+N` when a session belongs to several.
fn agent_label(owners: &[String]) -> String {
    match owners {
        [] => "-".to_owned(),
        [one] => truncate(one, 20),
        [first, ..] => format!("{}+{}", truncate(first, 18), owners.len() - 1),
    }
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
            owners: Vec::new(),
            archived: false,
            hygiene: None,
        }
    }

    #[test]
    fn agent_labels_show_the_first_owner_and_a_count() {
        assert_eq!(agent_label(&[]), "-");
        assert_eq!(agent_label(&["ferry".to_owned()]), "ferry");
        assert_eq!(
            agent_label(&["ferry".to_owned(), "kobo".to_owned(), "infinity".to_owned()]),
            "ferry+2"
        );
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
