//! Deterministic handoff artifact: the markdown a returning agent reads.
//!
//! No model is involved. The artifact is the reduced delta timeline wrapped in
//! provenance, with explicit accounting of what was dropped so the reader knows
//! what it does *not* know.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use chrono::{DateTime, Utc};

use crate::model::AgentDetail;
use crate::render::human_bytes;
use crate::transcript::{AgentDigest, Event, EventKind, ToolEvent, fnv1a};

const MAX_INTENT_CHARS: usize = 2000;
const MAX_OPEN_LOOP_CHARS: usize = 400;
const MAX_FILES: usize = 80;

pub struct Context<'a> {
    pub detail: &'a AgentDetail,
    pub digest: &'a AgentDigest,
    pub generated_at: DateTime<Utc>,
    pub max_tool_output: usize,
}

pub struct Rendered {
    pub artifact_id: String,
    pub markdown: String,
}

/// Renders the full handoff document. Deterministic for a fixed input.
pub fn render(ctx: &Context<'_>) -> Rendered {
    let digest = ctx.digest;

    let mut body = String::new();
    body.push_str(
        "A continuous agent that was running in another runtime. Everything below happened \
         since your last handoff; treat it as your past, not as someone else's report.\n\n",
    );

    if digest.total_unseen_events == 0 {
        body.push_str(
            "Nothing unseen: no events happened on the other side since the last handoff.\n\n",
        );
    } else {
        write_last_intent(&mut body, digest);
        write_files(&mut body, digest);
        write_timeline(&mut body, digest);
        write_open_loops(&mut body, digest);
    }
    write_accounting(&mut body, digest, ctx.max_tool_output);

    let mut header = String::new();
    let _ = writeln!(header, "# Handoff · {}", ctx.detail.name);
    header.push('\n');
    let _ = writeln!(
        header,
        "- agent:      {} ({})",
        ctx.detail.name, ctx.detail.id
    );
    if let Some(persona) = &ctx.detail.persona {
        let _ = writeln!(header, "- persona:    {} ({})", persona.name, persona.id);
    }
    let _ = writeln!(
        header,
        "- target:     {}:{}",
        digest.target_runtime, digest.target_session_id
    );
    let _ = writeln!(
        header,
        "- unseen:     {} event(s) across {} hop(s)",
        digest.total_unseen_events,
        digest.hops.len()
    );
    let _ = writeln!(
        header,
        "- generated:  {}",
        ctx.generated_at.format("%Y-%m-%dT%H:%M:%SZ")
    );

    // The id covers everything except the id line itself.
    let artifact_id = format!("hf_{:016x}", fnv1a(format!("{header}{body}").as_bytes()));
    let _ = writeln!(header, "- artifact:   {artifact_id}");
    header.push('\n');

    Rendered {
        artifact_id,
        markdown: format!("{header}{body}"),
    }
}

fn write_last_intent(md: &mut String, digest: &AgentDigest) {
    let last_user = digest
        .hops
        .iter()
        .flat_map(|hop| hop.digest.events.iter())
        .filter(|event| event.kind == EventKind::User)
        .filter_map(|event| event.text.as_deref())
        .next_back();
    md.push_str("## Last intent\n\n");
    match last_user {
        Some(text) => {
            let (short, _) = crate::transcript::truncate_chars(text.trim(), MAX_INTENT_CHARS);
            md.push_str(&short);
            md.push('\n');
        }
        None => md.push_str("(no user message in this delta)\n"),
    }
    md.push('\n');
}

fn write_files(md: &mut String, digest: &AgentDigest) {
    let files: BTreeSet<&str> = digest
        .hops
        .iter()
        .flat_map(|hop| hop.digest.events.iter())
        .filter_map(|event| event.tool.as_ref())
        .flat_map(|tool| tool.paths.iter().map(String::as_str))
        .collect();

    md.push_str("## Files touched\n\n");
    if files.is_empty() {
        md.push_str("(none)\n\n");
        return;
    }
    for path in files.iter().take(MAX_FILES) {
        let _ = writeln!(md, "- {path}");
    }
    if files.len() > MAX_FILES {
        let _ = writeln!(md, "- …(+{} more)", files.len() - MAX_FILES);
    }
    md.push('\n');
}

fn write_timeline(md: &mut String, digest: &AgentDigest) {
    md.push_str("## Timeline\n\n");
    for hop in &digest.hops {
        let _ = writeln!(
            md,
            "### Hop {} · {}:{} · +{} unseen / {} total{}",
            hop.seq,
            hop.digest.runtime.as_str(),
            hop.digest.session_id,
            hop.digest.events.len(),
            hop.total_events,
            if hop.cursor_reset {
                " · cursor reset (source was compacted or rewritten)"
            } else {
                ""
            }
        );
        if let Some(title) = &hop.digest.title {
            let _ = writeln!(md, "\ntitle: {title}");
        }
        md.push('\n');
        if hop.digest.events.is_empty() {
            md.push_str("(no new events)\n\n");
            continue;
        }
        for event in &hop.digest.events {
            write_event(md, event);
        }
    }
}

fn write_event(md: &mut String, event: &Event) {
    let ts = event
        .ts
        .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_else(|| "-".to_owned());

    match event.kind {
        EventKind::ToolCall => {
            let Some(tool) = &event.tool else {
                return;
            };
            let _ = writeln!(md, "[TOOL {}] {} · {ts}", tool.name, tool.status);
            if let Some(cmd) = &tool.command {
                let _ = writeln!(md, "cmd: {cmd}");
            }
            if !tool.paths.is_empty() {
                let _ = writeln!(md, "paths: {}", tool.paths.join(", "));
            }
            if let Some(input) = &tool.input
                && tool.command.is_none()
            {
                let _ = writeln!(md, "input: {input}");
            }
            if let Some(err) = &tool.error {
                let _ = writeln!(md, "error: {err}");
            }
            if let Some(output) = &tool.output {
                md.push_str("output:\n");
                for line in output.lines() {
                    let _ = writeln!(md, "  {line}");
                }
            }
            md.push('\n');
        }
        kind => {
            let _ = writeln!(md, "[{}] {ts}", kind.label());
            if let Some(text) = &event.text {
                md.push_str(text.trim_end());
                md.push('\n');
            }
            md.push('\n');
        }
    }
}

fn write_open_loops(md: &mut String, digest: &AgentDigest) {
    md.push_str("## Open loops\n\n");
    let mut any = false;
    for hop in &digest.hops {
        for event in &hop.digest.events {
            if !is_open_loop(event) {
                continue;
            }
            any = true;
            match (&event.tool, event.kind) {
                (Some(tool), _) => {
                    let detail = match (&tool.command, &tool.error) {
                        (Some(cmd), Some(err)) => format!("`{cmd}` → {err}"),
                        (Some(cmd), None) => format!("`{cmd}`"),
                        (None, Some(err)) => err.clone(),
                        (None, None) => "(no detail)".to_owned(),
                    };
                    let (short, _) =
                        crate::transcript::truncate_chars(&detail, MAX_OPEN_LOOP_CHARS);
                    let _ = writeln!(
                        md,
                        "- [TOOL {} ({})] {}:{}: {short}",
                        tool.name,
                        tool.status,
                        hop.digest.runtime.as_str(),
                        hop.digest.session_id
                    );
                }
                (None, _) => {
                    let text = event.text.as_deref().unwrap_or("(no detail)");
                    let (short, _) = crate::transcript::truncate_chars(text, MAX_OPEN_LOOP_CHARS);
                    let _ = writeln!(
                        md,
                        "- [{}] {}:{}: {short}",
                        event.kind.label(),
                        hop.digest.runtime.as_str(),
                        hop.digest.session_id
                    );
                }
            }
        }
    }
    if !any {
        md.push_str("(no failures in this delta)\n");
    }
    md.push('\n');
}

fn is_open_loop(event: &Event) -> bool {
    match event.kind {
        EventKind::Error => true,
        EventKind::ToolCall => event.tool.as_ref().is_some_and(ToolEvent::failed),
        _ => false,
    }
}

fn write_accounting(md: &mut String, digest: &AgentDigest, max_tool_output: usize) {
    md.push_str(
        "## Reduction accounting (whole source transcript per hop, not only this delta)\n\n",
    );
    for hop in &digest.hops {
        let stats = &hop.digest.stats;
        let _ = writeln!(
            md,
            "- {}:{}: {} → {} (-{:.1}%) · dropped {} reasoning ({}), {} idle, {} system · truncated {} tool inputs, {} tool outputs",
            hop.digest.runtime.as_str(),
            hop.digest.session_id,
            human_bytes(stats.raw_bytes),
            human_bytes(stats.reduced_bytes),
            stats.reduction_percent(),
            stats.reasoning_dropped,
            human_bytes(stats.reasoning_bytes),
            stats.idle_dropped,
            stats.system_dropped,
            stats.tool_inputs_truncated,
            stats.tool_outputs_truncated,
        );
    }
    let _ = writeln!(md, "- tool output cap: {max_tool_output} chars per block");
    md.push_str(
        "- anything marked `…(+N chars)` above was cut; the full text stays in the native session\n",
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{AgentHop, AgentStatus, Runtime};
    use crate::transcript::{Digest, HopDelta, ReductionStats, ToolEvent};

    fn event(id: &str, kind: EventKind, text: &str) -> Event {
        Event {
            id: id.to_owned(),
            ts: None,
            kind,
            text: Some(text.to_owned()),
            tool: None,
        }
    }

    fn hop(seq: u32, events: Vec<Event>) -> HopDelta {
        HopDelta {
            seq,
            total_events: events.len(),
            skipped_events: 0,
            cursor_reset: false,
            digest: Digest {
                runtime: Runtime::Agy,
                session_id: format!("agy-session-{seq}"),
                title: Some("Worked on arferry".to_owned()),
                workspace: None,
                stats: ReductionStats {
                    raw_bytes: 1000,
                    reduced_bytes: 250,
                    reasoning_dropped: 3,
                    ..Default::default()
                },
                events,
            },
        }
    }

    fn detail() -> AgentDetail {
        AgentDetail {
            id: "ag_test".to_owned(),
            name: "ferry-dev".to_owned(),
            status: AgentStatus::Active,
            persona: None,
            current_target: None,
            parent_ids: Vec::new(),
            hops: vec![AgentHop {
                seq: 1,
                runtime: Runtime::OpenCode,
                session_id: "ses_target".to_owned(),
                workspace: None,
                added_at: Utc::now(),
            }],
            cursors: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    fn digest(hops: Vec<HopDelta>, total: usize) -> AgentDigest {
        AgentDigest {
            agent_id: "ag_test".to_owned(),
            agent_name: "ferry-dev".to_owned(),
            target_runtime: "opencode".to_owned(),
            target_session_id: "ses_target".to_owned(),
            total_unseen_events: total,
            hops,
        }
    }

    #[test]
    fn artifact_has_provenance_and_is_deterministic() {
        let d = detail();
        let dig = digest(
            vec![hop(2, vec![event("e1", EventKind::User, "do the thing")])],
            1,
        );
        let ctx = Context {
            detail: &d,
            digest: &dig,
            generated_at: Utc::now(),
            max_tool_output: 400,
        };

        let first = render(&ctx);
        let second = render(&ctx);

        assert_eq!(
            first.markdown, second.markdown,
            "same input must render identically"
        );
        assert_eq!(first.artifact_id, second.artifact_id);
        assert!(first.markdown.starts_with("# Handoff · ferry-dev\n"));
        assert!(first.markdown.contains("- target:     opencode:ses_target"));
        assert!(
            first
                .markdown
                .contains(&format!("- artifact:   {}", first.artifact_id))
        );
        assert!(first.markdown.contains("## Last intent"));
        assert!(first.markdown.contains("do the thing"));
    }

    #[test]
    fn artifact_id_changes_when_the_delta_changes() {
        let d = detail();
        let render_with = |text: &str| {
            let dig = digest(vec![hop(2, vec![event("e1", EventKind::User, text)])], 1);
            render(&Context {
                detail: &d,
                digest: &dig,
                generated_at: Utc::now(),
                max_tool_output: 400,
            })
        };

        let a = render_with("one");
        let b = render_with("two");
        assert_ne!(a.artifact_id, b.artifact_id);
        assert_ne!(a.markdown, b.markdown);
    }

    #[test]
    fn empty_delta_says_so_and_still_renders() {
        let d = detail();
        let dig = digest(vec![hop(2, vec![])], 0);
        let rendered = render(&Context {
            detail: &d,
            digest: &dig,
            generated_at: Utc::now(),
            max_tool_output: 400,
        });
        assert!(rendered.markdown.contains("Nothing unseen"));
        assert!(!rendered.markdown.contains("## Timeline"));
    }

    #[test]
    fn failed_tools_become_open_loops_and_successful_ones_do_not() {
        let d = detail();
        let failed = Event {
            id: "t1".to_owned(),
            ts: None,
            kind: EventKind::ToolCall,
            text: None,
            tool: Some(ToolEvent {
                name: "run_command".to_owned(),
                status: "error".to_owned(),
                command: Some("cargo test".to_owned()),
                paths: Vec::new(),
                input: None,
                output: None,
                error: Some("exit code 101".to_owned()),
            }),
        };
        let ok = Event {
            id: "t2".to_owned(),
            ts: None,
            kind: EventKind::ToolCall,
            text: None,
            tool: Some(ToolEvent {
                name: "run_command".to_owned(),
                status: "completed".to_owned(),
                command: Some("cargo build".to_owned()),
                paths: vec!["/repo/src/main.rs".to_owned()],
                input: None,
                output: Some("ok".to_owned()),
                error: None,
            }),
        };
        let dig = digest(vec![hop(2, vec![failed, ok])], 2);
        let md = render(&Context {
            detail: &d,
            digest: &dig,
            generated_at: Utc::now(),
            max_tool_output: 400,
        })
        .markdown;

        let loops = md
            .split("## Open loops")
            .nth(1)
            .expect("open loops section");
        assert!(loops.contains("cargo test"));
        assert!(!loops.contains("cargo build"));
        assert!(md.contains("## Files touched"));
        assert!(md.contains("- /repo/src/main.rs"));
    }
}
