//! arferry — move an agent's continuity across runtimes.

mod adapters;
mod artifact;
mod gc;
mod handoff;
mod hygiene;
mod ledger;
mod model;
mod paths;
mod render;
mod snapshot;
mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, CommandFactory, Parser, Subcommand, ValueEnum};
use model::{AgentStatus, Runtime, Session, Source, resolve_in_source};

#[derive(Debug, Parser)]
#[command(name = "arferry", version, about, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// List agents in the ledger (shortcut for `arferry agent ls`).
    Ls(AgentListArgs),
    /// Manage continuity agents and their ordered session timelines.
    Agent {
        #[command(subcommand)]
        command: AgentCommand,
    },
    /// Manage reusable persona templates.
    Persona {
        #[command(subcommand)]
        command: PersonaCommand,
    },
    /// Inspect native runtime sessions.
    Session {
        #[command(subcommand)]
        command: SessionCommand,
    },
    /// Debugging and ledger inspection utilities.
    Debug {
        #[command(subcommand)]
        command: DebugCommand,
    },
    /// Reclaim native sessions, keeping a snapshot of everything deleted.
    Gc {
        /// Delete the planned sessions after a Y/N confirmation.
        #[arg(long)]
        apply: bool,
        /// Only include sessions from this runtime.
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Also target sessions no agent owns.
        #[arg(long)]
        unlinked: bool,
        /// Also target runtime-archived sessions.
        #[arg(long)]
        archived: bool,
        /// Also target sessions still attached to an agent (snapshot first).
        #[arg(long)]
        include_active: bool,
        /// Also target aborted retries of a completed session.
        #[arg(long)]
        duplicates: bool,
        /// Emit the plan as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Print a shell completion script.
    Completion {
        /// Shell to generate completions for.
        #[arg(value_enum)]
        shell: ShellArg,
    },
}

#[derive(Debug, Args)]
struct AgentListArgs {
    /// Only include agents with this status.
    #[arg(long, value_enum)]
    status: Option<AgentStatus>,
    /// Print full agent IDs only, one per line.
    #[arg(short, long, conflicts_with = "json")]
    quiet: bool,
    /// Emit JSON on stdout instead of a table.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// List agents in the ledger.
    Ls(AgentListArgs),
    /// Inspect an agent, its persona, and its session timeline.
    Show {
        /// Agent name, id, or unique id prefix.
        agent: String,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Create a new agent (with an optional persona and initial session hops).
    Create {
        /// Unique agent name.
        name: String,
        /// Optional persona name or id to attach.
        #[arg(long)]
        persona: Option<String>,
        /// Native session id or prefix to attach in order (repeatable).
        #[arg(long = "session")]
        sessions: Vec<String>,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Attach a native session to an agent's timeline (or move it with --at).
    Attach {
        /// Agent name, id, or unique id prefix.
        agent: String,
        /// Native session id or unique prefix.
        session: String,
        /// Runtime owning the session (inferred from id format when omitted).
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// 1-based position in the timeline (appends when omitted).
        #[arg(long)]
        at: Option<usize>,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Detach a session from an agent's timeline.
    Detach {
        /// Agent name, id, or unique id prefix.
        agent: String,
        /// Session id or unique prefix among attached hops.
        session: String,
        /// Restrict matching to this runtime.
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Rearrange an agent's attached session hops into a new order.
    Reorder {
        /// Agent name, id, or unique id prefix.
        agent: String,
        /// All attached session ids (or unique prefixes) in the desired order.
        #[arg(required = true)]
        sessions: Vec<String>,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Attach or clear the persona on an existing agent.
    SetPersona {
        /// Agent name, id, or unique id prefix.
        agent: String,
        /// Persona name or id to attach.
        persona: Option<String>,
        /// Remove any attached persona.
        #[arg(long, conflicts_with = "persona")]
        clear: bool,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Rename an agent.
    Rename {
        /// Current agent name, id, or unique id prefix.
        agent: String,
        /// New unique agent name.
        new_name: String,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Update an agent's status (`active`, `parked`, or `archived`).
    Status {
        /// Agent name, id, or unique id prefix.
        agent: String,
        /// New status.
        #[arg(value_enum)]
        status: AgentStatus,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Move continuity across an agent's session timeline: inspect, brief, commit.
    Handoff(HandoffArgs),
    /// Combine agents into a new one (sources survive).
    Merge {
        /// Source agents (2 or more): names, ids, or unique id prefixes.
        #[arg(required = true, num_args = 2..)]
        sources: Vec<String>,
        /// Name for the new agent.
        #[arg(long)]
        name: String,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Fold one agent's timeline onto another (absorb by default, --fork keeps both).
    Rebase {
        /// Agent whose timeline is folded in.
        child: String,
        /// Agent that becomes the parent.
        #[arg(long)]
        onto: String,
        /// Keep both: prepend the parent's hops to the child instead of absorbing it.
        #[arg(long)]
        fork: bool,
        /// Do not ask for confirmation when absorbing.
        #[arg(long)]
        yes: bool,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Args)]
struct HandoffArgs {
    /// Agent name, id, or unique id prefix.
    #[arg(short = 'C', long = "agent")]
    agent: String,
    #[command(subcommand)]
    command: HandoffCommand,
}

#[derive(Debug, Subcommand)]
enum HandoffCommand {
    /// Show or change the agent's current target hop (HEAD).
    Switch {
        /// Session id/prefix or runtime name to switch to.
        session: Option<String>,
        /// Clear the stored target and fall back to the latest hop.
        #[arg(long)]
        clear: bool,
    },
    /// Show what is unseen relative to the current target.
    Status,
    /// Show the unseen delta (or a per-hop summary with --stat).
    Diff {
        /// Print counts instead of the transcript.
        #[arg(long)]
        stat: bool,
        /// Filter by runtime (`agy`|`opencode`) or start from a specific session id/prefix.
        #[arg(long)]
        since: Option<String>,
        /// Maximum characters kept per tool output block.
        #[arg(long, default_value_t = 400)]
        max_tool_output: usize,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Emit the markdown handoff briefing.
    Brief {
        /// Write the briefing to this file instead of stdout.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Filter by runtime (`agy`|`opencode`) or start from a specific session id/prefix.
        #[arg(long)]
        since: Option<String>,
        /// Maximum characters kept per tool output block.
        #[arg(long, default_value_t = 400)]
        max_tool_output: usize,
    },
    /// Accept the current state: advance cursors to the end of each hop.
    Commit,
    /// List committed handoffs for this agent.
    Log {
        /// Emit JSON on stdout instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Print a stored handoff artifact by id or prefix.
    Show {
        /// Artifact id or unique prefix (see 'log').
        artifact: String,
    },
}

#[derive(Debug, Subcommand)]
enum PersonaCommand {
    /// List personas in the ledger.
    Ls {
        /// Print full persona IDs only, one per line.
        #[arg(short, long, conflicts_with = "json")]
        quiet: bool,
        /// Emit JSON on stdout instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a persona and the agents using it.
    Show {
        /// Persona name, id, or unique id prefix.
        persona: String,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Create a reusable persona record.
    Create {
        /// Unique persona name.
        name: String,
        /// Short notes describing the persona.
        #[arg(long, default_value = "")]
        notes: String,
        /// Optional path to standing instructions or prompt file.
        #[arg(long)]
        prompt: Option<PathBuf>,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Update an existing persona's notes or prompt path.
    Update {
        /// Persona name, id, or unique id prefix.
        persona: String,
        /// Replace notes.
        #[arg(long)]
        notes: Option<String>,
        /// Replace prompt file path.
        #[arg(long, conflicts_with = "clear_prompt")]
        prompt: Option<PathBuf>,
        /// Remove prompt file path.
        #[arg(long)]
        clear_prompt: bool,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Rename a persona.
    Rename {
        /// Current persona name, id, or unique id prefix.
        persona: String,
        /// New unique persona name.
        new_name: String,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// List native sessions across runtimes.
    Ls {
        /// Only include sessions from this runtime.
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Include subagent sessions (hidden by default).
        #[arg(short, long)]
        all: bool,
        /// Show at most N top-level sessions.
        #[arg(short = 'n', long)]
        limit: Option<usize>,
        /// Only include sessions for this workspace directory.
        #[arg(short, long)]
        workspace: Option<PathBuf>,
        /// Only include sessions that no agent owns.
        #[arg(short = 'u', long)]
        unlinked: bool,
        /// Only include sessions owned by this agent (name).
        #[arg(long, conflicts_with = "unlinked")]
        agent: Option<String>,
        /// Include sessions the runtime has archived.
        #[arg(long)]
        archived: bool,
        /// Mark aborted retry sessions (reads every listed transcript).
        #[arg(long)]
        duplicates: bool,
        /// Print full session IDs only, one per line.
        #[arg(short, long, conflicts_with = "json")]
        quiet: bool,
        /// Emit JSON on stdout instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Emit a deterministically reduced transcript for a session.
    Transcript {
        /// Session id or unique prefix.
        id: String,
        /// Runtime owning the session (inferred from id format when omitted).
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Maximum characters kept per tool output block.
        #[arg(long, default_value_t = 400)]
        max_tool_output: usize,
        /// Print counts instead of the transcript.
        #[arg(long)]
        stat: bool,
        /// Only tool events.
        #[arg(long)]
        tools: bool,
        /// Only errors and failed tool calls.
        #[arg(long)]
        errors: bool,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
    /// Launch a session's runtime in this terminal.
    Exec {
        /// Session id or unique prefix.
        id: String,
        /// Runtime owning the session (inferred from id format when omitted).
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Move the owning agent's HEAD to this session first.
        #[arg(long)]
        switch: bool,
        /// Arguments passed through to the runtime (after --).
        #[arg(last = true)]
        args: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum DebugCommand {
    /// Dump the entire global ledger as JSON.
    Dump,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ShellArg {
    Bash,
    Zsh,
    Fish,
    Elvish,
    #[value(name = "powershell")]
    PowerShell,
}

impl From<ShellArg> for clap_complete::Shell {
    fn from(arg: ShellArg) -> Self {
        match arg {
            ShellArg::Bash => Self::Bash,
            ShellArg::Zsh => Self::Zsh,
            ShellArg::Fish => Self::Fish,
            ShellArg::Elvish => Self::Elvish,
            ShellArg::PowerShell => Self::PowerShell,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RuntimeArg {
    Agy,
    #[value(name = "opencode")]
    OpenCode,
}

impl From<RuntimeArg> for Runtime {
    fn from(arg: RuntimeArg) -> Self {
        match arg {
            RuntimeArg::Agy => Self::Agy,
            RuntimeArg::OpenCode => Self::OpenCode,
        }
    }
}

fn main() -> Result<()> {
    restore_sigpipe();

    match Cli::parse().command {
        Command::Ls(args)
        | Command::Agent {
            command: AgentCommand::Ls(args),
        } => {
            let agents = ledger::Store::from_env()?.list_agents(args.status)?;
            if args.json {
                render::json(&agents)
            } else if args.quiet {
                render::agent_ids(&agents)
            } else {
                render::agents_table(&agents)
            }
        }
        Command::Agent { command } => run_agent(command),
        Command::Persona { command } => run_persona(command),
        Command::Session { command } => run_session(command),
        Command::Debug {
            command: DebugCommand::Dump,
        } => {
            let dump = ledger::Store::from_env()?.dump()?;
            render::json(&dump)
        }
        Command::Gc {
            apply,
            runtime,
            unlinked,
            archived,
            include_active,
            duplicates,
            json,
        } => run_gc(
            apply,
            runtime.map(Into::into),
            unlinked,
            archived,
            include_active,
            duplicates,
            json,
        ),
        Command::Completion { shell } => {
            let mut command = Cli::command();
            let shell: clap_complete::Shell = shell.into();
            clap_complete::generate(shell, &mut command, "arferry", &mut std::io::stdout());
            Ok(())
        }
    }
}

fn run_agent(command: AgentCommand) -> Result<()> {
    let store = ledger::Store::from_env()?;
    match command {
        AgentCommand::Ls(_) => unreachable!("handled in main"),
        AgentCommand::Show { agent, json } => {
            let detail = store.show_agent(&agent)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Create {
            name,
            persona,
            sessions,
            json,
        } => {
            let mut resolved = Vec::with_capacity(sessions.len());
            for id_ref in &sessions {
                let session = resolve_native_session(None, id_ref)?;
                resolved.push((session.runtime, session.id, session.workspace));
            }
            let detail = store.create_agent(&name, persona.as_deref(), &resolved)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Attach {
            agent,
            session,
            runtime,
            at,
            json,
        } => {
            let native = resolve_native_session(runtime, &session)?;
            let detail = store.attach_session(
                &agent,
                native.runtime,
                &native.id,
                native.workspace.as_deref(),
                at,
            )?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Detach {
            agent,
            session,
            runtime,
            json,
        } => {
            let detail = store.detach_session(&agent, runtime.map(Into::into), &session)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Reorder {
            agent,
            sessions,
            json,
        } => {
            let detail = store.reorder_sessions(&agent, &sessions)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::SetPersona {
            agent,
            persona,
            clear,
            json,
        } => {
            let target = if clear {
                None
            } else if persona.is_some() {
                persona.as_deref()
            } else {
                bail!("pass a <persona> name/id or --clear");
            };
            let detail = store.set_agent_persona(&agent, target)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Rename {
            agent,
            new_name,
            json,
        } => {
            let detail = store.rename_agent(&agent, &new_name)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Status {
            agent,
            status,
            json,
        } => {
            let detail = store.set_agent_status(&agent, status)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Handoff(args) => run_handoff(&store, args),
        AgentCommand::Merge {
            sources,
            name,
            json,
        } => {
            let detail = store.merge_agents(&sources, &name)?;
            render_agent_detail(&detail, json)
        }
        AgentCommand::Rebase {
            child,
            onto,
            fork,
            yes,
            json,
        } => {
            if !fork && !yes {
                confirm(&format!(
                    "absorb '{child}' into '{onto}' and delete agent '{child}'? (Y/N) "
                ))?;
            }
            let detail = store.rebase_agent(&child, &onto, fork)?;
            render_agent_detail(&detail, json)
        }
    }
}

fn run_gc(
    apply: bool,
    runtime: Option<Runtime>,
    unlinked: bool,
    archived: bool,
    include_active: bool,
    duplicates: bool,
    json: bool,
) -> Result<()> {
    let plan = gc::plan(&gc::Options {
        runtime,
        unlinked,
        archived,
        include_active,
        duplicates,
    })?;
    if !apply {
        return if json {
            render::json(&plan)
        } else {
            render::gc_plan(&plan)
        };
    }
    if json {
        bail!("--json describes the plan; --apply asks for confirmation instead");
    }
    if plan.candidates.is_empty() {
        println!("nothing to delete");
        return Ok(());
    }
    confirm(&format!(
        "delete {} native session(s)? Their snapshots are kept, the native sessions are not. (Y/N) ",
        plan.candidates.len()
    ))?;
    let report = gc::apply(&plan.candidates)?;
    render::gc_report(&report)
}

/// Asks a yes/no question with no preselected answer; anything but yes aborts.
fn confirm(prompt: &str) -> Result<()> {
    use std::io::Write as _;
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => Ok(()),
        _ => bail!("aborted"),
    }
}

/// One pass over an agent's hops: the per-hop deltas plus the watermarks to persist.
struct AgentDelta {
    digest: transcript::AgentDigest,
    watermarks: Vec<(Runtime, String, transcript::Watermark)>,
}

fn collect_agent_delta(
    store: &ledger::Store,
    detail: &model::AgentDetail,
    target: (Runtime, &str),
    since: Option<&str>,
    options: transcript::ReduceOptions,
) -> Result<AgentDelta> {
    let (target_rt, target_sid) = target;
    let cursors = store.load_cursors_for_target(&detail.id, target_rt.as_str(), target_sid)?;
    let selected_hops = select_hops(&detail.hops, since)?;

    let mut hop_deltas = Vec::new();
    let mut watermarks = Vec::new();
    let mut total_unseen_events = 0usize;

    for hop in selected_hops {
        if hop.runtime == target_rt && hop.session_id == target_sid {
            continue;
        }
        let digest = digest_native_session(hop.runtime, &hop.session_id, options)?;
        let existing = cursors
            .get(&(hop.runtime, hop.session_id.clone()))
            .map(|c| (c.last_event_id.as_str(), c.last_event_hash.as_str()));
        let sliced = transcript::slice_delta(digest, existing);
        total_unseen_events += sliced.digest.events.len();
        if let Some(wm) = sliced.watermark {
            watermarks.push((hop.runtime, hop.session_id.clone(), wm));
        }
        hop_deltas.push(transcript::HopDelta {
            seq: hop.seq,
            total_events: sliced.total_events,
            skipped_events: sliced.skipped_events,
            cursor_reset: sliced.cursor_reset,
            digest: sliced.digest,
        });
    }

    let digest = transcript::AgentDigest {
        agent_id: detail.id.clone(),
        agent_name: detail.name.clone(),
        target_runtime: target_rt.as_str().to_owned(),
        target_session_id: target_sid.to_owned(),
        total_unseen_events,
        hops: hop_deltas,
    };
    Ok(AgentDelta { digest, watermarks })
}

fn mark_watermarks(
    store: &ledger::Store,
    detail: &transcript::AgentDigest,
    watermarks: &[(Runtime, String, transcript::Watermark)],
) -> Result<()> {
    let updates: Vec<ledger::CursorUpdate<'_>> = watermarks
        .iter()
        .map(|(rt, sid, wm)| ledger::CursorUpdate {
            source_runtime: *rt,
            source_session_id: sid,
            last_event_id: &wm.event_id,
            last_event_hash: &wm.event_hash,
            events_seen: wm.events_seen,
        })
        .collect();
    store.upsert_cursors(
        &detail.agent_id,
        &detail.target_runtime,
        &detail.target_session_id,
        &updates,
    )
}

fn run_handoff(store: &ledger::Store, args: HandoffArgs) -> Result<()> {
    let agent = args.agent.as_str();
    match args.command {
        HandoffCommand::Switch { session, clear } => {
            run_handoff_switch(store, agent, session.as_deref(), clear)
        }
        HandoffCommand::Status => run_handoff_status(store, agent),
        HandoffCommand::Diff {
            stat,
            since,
            max_tool_output,
            json,
        } => run_handoff_diff(store, agent, stat, since.as_deref(), max_tool_output, json),
        HandoffCommand::Brief {
            out,
            since,
            max_tool_output,
        } => run_handoff_brief(
            store,
            agent,
            out.as_deref(),
            since.as_deref(),
            max_tool_output,
        ),
        HandoffCommand::Commit => run_handoff_commit(store, agent),
        HandoffCommand::Log { json } => run_handoff_log(store, agent, json),
        HandoffCommand::Show { artifact } => run_handoff_show(store, agent, &artifact),
    }
}

fn run_handoff_switch(
    store: &ledger::Store,
    agent: &str,
    session: Option<&str>,
    clear: bool,
) -> Result<()> {
    let detail = store.show_agent(agent)?;
    if clear {
        let detail = store.set_current_target(&detail.id, None)?;
        let (runtime, session_id) = resolve_head(&detail)?;
        println!(
            "cleared target; using the latest hop: {}:{}",
            runtime.as_str(),
            session_id
        );
        return Ok(());
    }

    let Some(raw) = session else {
        let (runtime, session_id) = resolve_head(&detail)?;
        if detail.current_target.is_some() {
            println!("target: {}:{}", runtime.as_str(), session_id);
        } else {
            println!(
                "target: {}:{} (default: latest hop; change it with 'switch <session>')",
                runtime.as_str(),
                session_id
            );
        }
        return Ok(());
    };

    let hop = resolve_hop(&detail.hops, raw)?;
    let (runtime, session_id, seq) = (hop.runtime, hop.session_id.clone(), hop.seq);
    store.set_current_target(&detail.id, Some((runtime, &session_id)))?;
    println!(
        "switched target to {}:{} (hop {seq})",
        runtime.as_str(),
        session_id
    );
    Ok(())
}

fn run_handoff_status(store: &ledger::Store, agent: &str) -> Result<()> {
    let detail = store.show_agent(agent)?;
    let (runtime, session_id) = resolve_head(&detail)?;
    let delta = collect_agent_delta(
        store,
        &detail,
        (runtime, &session_id),
        None,
        transcript::ReduceOptions::default(),
    )?;
    render::handoff_status(&detail, &delta.digest)
}

fn run_handoff_diff(
    store: &ledger::Store,
    agent: &str,
    stat: bool,
    since: Option<&str>,
    max_tool_output: usize,
    json: bool,
) -> Result<()> {
    let (_, delta) = load_delta(store, agent, since, max_tool_output)?;
    if json {
        render::json(&delta.digest)
    } else if stat {
        render::agent_diff_stat(&delta.digest)
    } else {
        render::agent_digest_text(&delta.digest, false)
    }
}

fn run_handoff_brief(
    store: &ledger::Store,
    agent: &str,
    out: Option<&Path>,
    since: Option<&str>,
    max_tool_output: usize,
) -> Result<()> {
    let (detail, delta) = load_delta(store, agent, since, max_tool_output)?;
    let rendered = handoff::render(&handoff::Context {
        detail: &detail,
        digest: &delta.digest,
        generated_at: chrono::Utc::now(),
        max_tool_output,
    });
    match out {
        Some(path) => {
            std::fs::write(path, &rendered.markdown)
                .map_err(|err| anyhow::anyhow!("writing {}: {err}", path.display()))?;
            eprintln!(
                "wrote handoff {} to {} ({} bytes)",
                rendered.artifact_id,
                path.display(),
                rendered.markdown.len()
            );
        }
        None => print!("{}", rendered.markdown),
    }
    Ok(())
}

fn run_handoff_log(store: &ledger::Store, agent: &str, json: bool) -> Result<()> {
    let detail = store.show_agent(agent)?;
    let deliveries = store.list_deliveries(Some(&detail.id))?;
    if json {
        render::json(&deliveries)
    } else {
        render::handoff_log(&detail, &deliveries)
    }
}

fn run_handoff_show(store: &ledger::Store, agent: &str, artifact_ref: &str) -> Result<()> {
    let detail = store.show_agent(agent)?;
    let delivery = store
        .find_delivery(Some(&detail.id), artifact_ref)?
        .ok_or_else(|| {
            anyhow::anyhow!(
                "no handoff artifact matching '{artifact_ref}' for agent '{}'",
                detail.name
            )
        })?;
    print!(
        "{}",
        artifact::Store::from_env()?.read(&delivery.markdown_file)?
    );
    Ok(())
}

/// Persists a full-fidelity snapshot of every hop a commit just accepted.
fn snapshot_hops(digest: &transcript::AgentDigest) -> Result<()> {
    if digest.hops.is_empty() {
        return Ok(());
    }
    let ledger = ledger::Store::from_env()?;
    let snapshots = snapshot::Store::from_env()?;
    for hop in &digest.hops {
        if hop.digest.events.is_empty() {
            continue;
        }
        let full = digest_native_session(
            hop.digest.runtime,
            &hop.digest.session_id,
            transcript::ReduceOptions::snapshot(),
        )?;
        let file = snapshots.write(&full)?;
        ledger.upsert_snapshot(&full, &file)?;
    }
    Ok(())
}

fn run_handoff_commit(store: &ledger::Store, agent: &str) -> Result<()> {
    let detail = store.show_agent(agent)?;
    let (runtime, session_id) = resolve_head(&detail)?;
    let delta = collect_agent_delta(
        store,
        &detail,
        (runtime, &session_id),
        None,
        transcript::ReduceOptions::default(),
    )?;
    if delta.digest.total_unseen_events == 0 {
        println!(
            "nothing to commit: {}:{} is up to date",
            runtime.as_str(),
            session_id
        );
        return Ok(());
    }
    mark_watermarks(store, &delta.digest, &delta.watermarks)?;
    snapshot_hops(&delta.digest)?;

    // Every accepted handoff leaves an artifact behind: what was delivered, when.
    let detail = store.show_agent(agent)?;
    let rendered = handoff::render(&handoff::Context {
        detail: &detail,
        digest: &delta.digest,
        generated_at: chrono::Utc::now(),
        max_tool_output: transcript::ReduceOptions::default().max_tool_output_chars,
    });
    let markdown_file =
        artifact::Store::from_env()?.write(&rendered.artifact_id, &rendered.markdown)?;
    let hops: Vec<model::DeliveryHop> = delta
        .digest
        .hops
        .iter()
        .map(|hop| model::DeliveryHop {
            source_runtime: hop.digest.runtime,
            source_session_id: hop.digest.session_id.clone(),
            skipped_events: hop.skipped_events,
            delivered_events: hop.digest.events.len(),
            total_events: hop.total_events,
            cursor_reset: hop.cursor_reset,
        })
        .collect();
    store.record_delivery(
        &detail.id,
        &delta.digest.target_runtime,
        &delta.digest.target_session_id,
        &hops,
        delta.digest.total_unseen_events,
        &rendered.artifact_id,
        &markdown_file,
    )?;
    render::handoff_commit(&delta.digest, &rendered.artifact_id)
}

fn load_delta(
    store: &ledger::Store,
    agent: &str,
    since: Option<&str>,
    max_tool_output: usize,
) -> Result<(model::AgentDetail, AgentDelta)> {
    let detail = store.show_agent(agent)?;
    let (runtime, session_id) = resolve_head(&detail)?;
    let options = transcript::ReduceOptions {
        max_tool_output_chars: max_tool_output,
        ..Default::default()
    };
    let delta = collect_agent_delta(store, &detail, (runtime, &session_id), since, options)?;
    Ok((detail, delta))
}

/// The hop an agent is on: its stored HEAD, else the latest hop.
fn resolve_head(detail: &model::AgentDetail) -> Result<(Runtime, String)> {
    if let Some(target) = &detail.current_target {
        if detail
            .hops
            .iter()
            .any(|h| h.runtime == target.runtime && h.session_id == target.session_id)
        {
            return Ok((target.runtime, target.session_id.clone()));
        }
        eprintln!(
            "warning: stored target {}:{} is no longer a hop; using the latest hop",
            target.runtime.as_str(),
            target.session_id
        );
    }
    detail
        .hops
        .last()
        .map(|hop| (hop.runtime, hop.session_id.clone()))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "agent '{}' has no session hops; attach one with 'arferry agent attach'",
                detail.name
            )
        })
}

/// Resolves a hop by exact id, unique prefix, or runtime name (its latest hop).
fn resolve_hop<'a>(hops: &'a [model::AgentHop], raw: &str) -> Result<&'a model::AgentHop> {
    if let Ok(runtime) = Runtime::parse(raw) {
        return hops
            .iter()
            .rev()
            .find(|hop| hop.runtime == runtime)
            .ok_or_else(|| anyhow::anyhow!("no hop from runtime '{raw}' attached to this agent"));
    }
    if let Some(exact) = hops.iter().find(|hop| hop.session_id == raw) {
        return Ok(exact);
    }
    let matching: Vec<&model::AgentHop> = hops
        .iter()
        .filter(|hop| hop.session_id.starts_with(raw))
        .collect();
    match matching.len() {
        1 => Ok(matching[0]),
        0 => bail!("no attached hop matching '{raw}'"),
        _ => {
            let ids: Vec<&str> = matching.iter().map(|hop| hop.session_id.as_str()).collect();
            bail!("ambiguous session prefix '{raw}': {}", ids.join(", "))
        }
    }
}

fn select_hops<'a>(
    hops: &'a [model::AgentHop],
    since: Option<&str>,
) -> Result<Vec<&'a model::AgentHop>> {
    let Some(filter) = since else {
        return Ok(hops.iter().collect());
    };
    if let Ok(rt) = Runtime::parse(filter) {
        return Ok(hops.iter().filter(|h| h.runtime == rt).collect());
    }
    if let Some(pos) = hops.iter().position(|h| h.session_id == filter) {
        return Ok(hops[pos..].iter().collect());
    }
    let matches: Vec<usize> = hops
        .iter()
        .enumerate()
        .filter(|(_, h)| h.session_id.starts_with(filter))
        .map(|(idx, _)| idx)
        .collect();
    match matches.len() {
        0 => bail!("no hop or runtime matching --since '{filter}'"),
        1 => Ok(hops[matches[0]..].iter().collect()),
        _ => {
            let ids: Vec<&str> = matches
                .iter()
                .map(|&i| hops[i].session_id.as_str())
                .collect();
            bail!(
                "ambiguous --since session prefix '{filter}': {}",
                ids.join(", ")
            );
        }
    }
}

fn run_persona(command: PersonaCommand) -> Result<()> {
    let store = ledger::Store::from_env()?;
    match command {
        PersonaCommand::Ls { quiet, json } => {
            let personas = store.list_personas()?;
            if json {
                render::json(&personas)
            } else if quiet {
                render::persona_ids(&personas)
            } else {
                render::personas_table(&personas)
            }
        }
        PersonaCommand::Show { persona, json } => {
            let detail = store.show_persona(&persona)?;
            if json {
                render::json(&detail)
            } else {
                render::persona_show(&detail)
            }
        }
        PersonaCommand::Create {
            name,
            notes,
            prompt,
            json,
        } => {
            let persona = store.create_persona(&name, &notes, prompt.as_deref())?;
            if json {
                render::json(&persona)
            } else {
                let detail = store.show_persona(&persona.id)?;
                render::persona_show(&detail)
            }
        }
        PersonaCommand::Update {
            persona,
            notes,
            prompt,
            clear_prompt,
            json,
        } => {
            let updated = store.update_persona(
                &persona,
                notes.as_deref(),
                prompt.as_deref(),
                clear_prompt,
            )?;
            if json {
                render::json(&updated)
            } else {
                let detail = store.show_persona(&updated.id)?;
                render::persona_show(&detail)
            }
        }
        PersonaCommand::Rename {
            persona,
            new_name,
            json,
        } => {
            let renamed = store.rename_persona(&persona, &new_name)?;
            if json {
                render::json(&renamed)
            } else {
                let detail = store.show_persona(&renamed.id)?;
                render::persona_show(&detail)
            }
        }
    }
}

fn run_session(command: SessionCommand) -> Result<()> {
    match command {
        SessionCommand::Ls {
            runtime,
            all,
            limit,
            workspace,
            unlinked,
            agent,
            archived,
            duplicates,
            quiet,
            json,
        } => {
            let mut sessions = Vec::new();
            if runtime.is_none() || matches!(runtime, Some(RuntimeArg::Agy)) {
                sessions.extend(adapters::agy::Store::from_env()?.list()?);
            }
            if runtime.is_none() || matches!(runtime, Some(RuntimeArg::OpenCode)) {
                let store = adapters::opencode::Store::from_env()?;
                sessions.extend(if archived {
                    store.list_including_archived()?
                } else {
                    store.list()?
                });
            }
            let owners = ledger::Store::from_env()?.session_owners()?;
            for session in &mut sessions {
                if let Some(names) = owners.get(&(session.runtime, session.id.clone())) {
                    session.owners = names.clone();
                }
            }
            if unlinked {
                sessions.retain(|session| session.owners.is_empty());
            }
            if let Some(name) = agent.as_deref() {
                sessions.retain(|session| session.owners.iter().any(|owner| owner == name));
            }
            sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
            let mut filtered = filter_sessions(sessions, all, limit, workspace.as_deref());
            if duplicates {
                let suggestions = hygiene::detect(&filtered.sessions, |runtime, id| {
                    digest_native_session(runtime, id, transcript::ReduceOptions::default())
                })?;
                let mut marks: HashMap<(Runtime, String), String> = HashMap::new();
                for suggestion in &suggestions {
                    for id in suggestion
                        .aborted
                        .iter()
                        .chain(std::iter::once(&suggestion.completed))
                    {
                        if let Some(mark) = suggestion.mark(id) {
                            marks.insert((suggestion.runtime, id.clone()), mark);
                        }
                    }
                }
                for session in &mut filtered.sessions {
                    session.hygiene = marks.get(&(session.runtime, session.id.clone())).cloned();
                }
            }
            if json {
                render::json(&filtered.sessions)
            } else if quiet {
                render::ids(&filtered.sessions)
            } else {
                render::table(&filtered.sessions, filtered.hidden_subagents)
            }
        }
        SessionCommand::Transcript {
            id,
            runtime,
            max_tool_output,
            stat,
            tools,
            errors,
            json,
        } => {
            let target = infer_runtime(runtime, &id);
            let options = transcript::ReduceOptions {
                max_tool_output_chars: max_tool_output,
                ..Default::default()
            };
            let mut digest = digest_native_session(target.into(), &id, options)?;

            let filtered = tools || errors;
            if filtered {
                digest.events.retain(|event| {
                    (tools && event.kind == transcript::EventKind::ToolCall)
                        || (errors
                            && (event.kind == transcript::EventKind::Error
                                || event.tool.as_ref().is_some_and(|tool| tool.failed())))
                });
            }

            if stat {
                let summary = digest.summary();
                if json {
                    render::json(&summary)
                } else {
                    render::digest_stat_text(&summary)
                }
            } else if json {
                render::json(&digest)
            } else {
                render::digest_text(&digest, filtered)
            }
        }
        SessionCommand::Exec {
            id,
            runtime,
            switch,
            args,
        } => {
            let native = resolve_native_session(runtime, &id)?;
            if switch {
                switch_owners_to(&native)?;
            }
            exec_session(&native, &args)
        }
    }
}

/// Points every agent that owns `session` at it (HEAD).
fn switch_owners_to(session: &Session) -> Result<()> {
    let store = ledger::Store::from_env()?;
    let owners = store.session_owners()?;
    let names = owners
        .get(&(session.runtime, session.id.clone()))
        .cloned()
        .unwrap_or_default();
    if names.is_empty() {
        eprintln!(
            "{}:{} is not attached to any agent; nothing to switch",
            session.runtime.as_str(),
            session.id
        );
        return Ok(());
    }
    for name in names {
        store.set_current_target(&name, Some((session.runtime, &session.id)))?;
        eprintln!(
            "switched {name} target to {}:{}",
            session.runtime.as_str(),
            session.id
        );
    }
    Ok(())
}

/// The runtime command that resumes `session`, with pass-through arguments.
fn runtime_command(session: &Session, args: &[String]) -> std::process::Command {
    let mut command = match session.runtime {
        Runtime::OpenCode => {
            let mut command = std::process::Command::new("opencode");
            command.args(["-s", &session.id]);
            command
        }
        Runtime::Agy => {
            let mut command = std::process::Command::new("agy");
            command.args(["--conversation", &session.id]);
            command
        }
    };
    command.args(args);
    command
}

/// Replaces this process with the runtime, so the session owns the terminal.
fn exec_session(session: &Session, args: &[String]) -> Result<()> {
    let mut command = runtime_command(session, args);
    command
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let err = command.exec();
        Err(anyhow::anyhow!(
            "launching {} for {}:{}: {err}",
            command.get_program().to_string_lossy(),
            session.runtime.as_str(),
            session.id
        ))
    }

    #[cfg(not(unix))]
    {
        let status = command.status()?;
        if !status.success() {
            bail!("runtime exited with {status}");
        }
        Ok(())
    }
}

fn digest_native_session(
    runtime: Runtime,
    id_or_prefix: &str,
    options: transcript::ReduceOptions,
) -> Result<transcript::Digest> {
    let native = match runtime {
        Runtime::OpenCode => adapters::opencode::Store::from_env()?.digest(id_or_prefix, options),
        Runtime::Agy => adapters::agy::Store::from_env()?.digest(id_or_prefix, options),
    };
    match native {
        Ok(digest) => Ok(digest),
        Err(err) => {
            let Some(record) = ledger::Store::from_env()?.find_snapshot(runtime, id_or_prefix)?
            else {
                return Err(err);
            };
            eprintln!(
                "warning: native session unavailable ({err}); using snapshot {} captured at {}",
                record.file,
                record.captured_at.format("%Y-%m-%d %H:%M:%S UTC")
            );
            snapshot::Store::from_env()?.read(&record.file)
        }
    }
}

fn render_agent_detail(detail: &model::AgentDetail, json: bool) -> Result<()> {
    if json {
        render::json(detail)
    } else {
        render::agent_show(detail)
    }
}

fn infer_runtime(runtime: Option<RuntimeArg>, id: &str) -> RuntimeArg {
    match runtime {
        Some(explicit) => explicit,
        None if id.starts_with("ses_") => RuntimeArg::OpenCode,
        None => RuntimeArg::Agy,
    }
}

fn resolve_native_session(runtime: Option<RuntimeArg>, id_or_prefix: &str) -> Result<Session> {
    match infer_runtime(runtime, id_or_prefix) {
        RuntimeArg::OpenCode => {
            let store = adapters::opencode::Store::from_env()?;
            resolve_in_source(&store, id_or_prefix)
        }
        RuntimeArg::Agy => {
            let store = adapters::agy::Store::from_env()?;
            resolve_in_source(&store, id_or_prefix)
        }
    }
}

struct FilteredSessions {
    sessions: Vec<Session>,
    hidden_subagents: usize,
}

fn filter_sessions(
    mut sessions: Vec<Session>,
    all: bool,
    limit: Option<usize>,
    workspace: Option<&Path>,
) -> FilteredSessions {
    if let Some(ws) = workspace {
        let target = normalize_path(ws);
        sessions.retain(|session| {
            session
                .workspace
                .as_deref()
                .is_some_and(|dir| normalize_path(dir) == target)
        });
    }

    let hidden_subagents = if all {
        0
    } else {
        let count = sessions.iter().filter(|s| s.parent.is_some()).count();
        sessions.retain(|s| s.parent.is_none());
        count
    };

    if let Some(max_roots) = limit {
        sessions = limit_by_roots(sessions, max_roots);
    }

    FilteredSessions {
        sessions,
        hidden_subagents,
    }
}

fn normalize_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn limit_by_roots(sessions: Vec<Session>, max_roots: usize) -> Vec<Session> {
    let known: HashMap<(Runtime, &str), Option<&str>> = sessions
        .iter()
        .map(|s| ((s.runtime, s.id.as_str()), s.parent.as_deref()))
        .collect();

    let mut kept_roots: HashSet<(Runtime, &str)> = HashSet::new();
    for session in &sessions {
        if kept_roots.len() >= max_roots {
            break;
        }
        let is_root = !matches!(
            session.parent.as_deref(),
            Some(parent) if known.contains_key(&(session.runtime, parent))
        );
        if is_root {
            kept_roots.insert((session.runtime, session.id.as_str()));
        }
    }

    let keep_ids: HashSet<(Runtime, String)> = sessions
        .iter()
        .filter(|session| {
            let mut seen = HashSet::new();
            let mut curr = session.id.as_str();
            loop {
                if kept_roots.contains(&(session.runtime, curr)) {
                    return true;
                }
                if !seen.insert(curr) {
                    return false;
                }
                match known.get(&(session.runtime, curr)).and_then(|p| *p) {
                    Some(parent) => curr = parent,
                    None => return false,
                }
            }
        })
        .map(|s| (s.runtime, s.id.clone()))
        .collect();

    sessions
        .into_iter()
        .filter(|s| keep_ids.contains(&(s.runtime, s.id.clone())))
        .collect()
}

/// `arferry session ls | head` should stop quietly, like every other Unix tool.
fn restore_sigpipe() {
    #[cfg(unix)]
    // SAFETY: setting a signal disposition to the default is async-signal-safe and
    // is the documented way to restore SIGPIPE under a Rust runtime that ignores it.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn version_flag_is_handled() {
        let err = Cli::try_parse_from(["arferry", "--version"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::DisplayVersion);
    }

    #[test]
    fn no_arguments_shows_help() {
        let err = Cli::try_parse_from(["arferry"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn singular_only_subcommands_reject_plurals() {
        for plural in ["agents", "personas", "sessions"] {
            let err = Cli::try_parse_from(["arferry", plural, "ls"]).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidSubcommand);
        }
    }

    #[test]
    fn top_level_ls_targets_agents() {
        let cli =
            Cli::try_parse_from(["arferry", "ls", "--status", "parked", "--json"]).expect("parse");
        assert!(matches!(
            cli.command,
            Command::Ls(AgentListArgs {
                status: Some(AgentStatus::Parked),
                quiet: false,
                json: true,
            })
        ));
    }

    #[test]
    fn agent_and_persona_commands_parse() {
        let create = Cli::try_parse_from([
            "arferry",
            "agent",
            "create",
            "kobo",
            "--persona",
            "kobo-template",
            "--session",
            "ses_daed8e46",
            "--session",
            "34b48908",
        ])
        .expect("parse agent create");
        assert!(matches!(
            create.command,
            Command::Agent {
                command: AgentCommand::Create {
                    name,
                    persona: Some(_),
                    sessions,
                    json: false,
                }
            } if name == "kobo" && sessions.len() == 2
        ));

        let reorder = Cli::try_parse_from([
            "arferry",
            "agent",
            "reorder",
            "kobo",
            "34b48908",
            "ses_daed8e46",
        ])
        .expect("parse reorder");
        assert!(matches!(
            reorder.command,
            Command::Agent {
                command: AgentCommand::Reorder { sessions, .. }
            } if sessions.len() == 2
        ));

        let persona = Cli::try_parse_from([
            "arferry",
            "persona",
            "create",
            "kobo",
            "--notes",
            "Maintains kobo",
        ])
        .expect("parse persona create");
        assert!(matches!(
            persona.command,
            Command::Persona {
                command: PersonaCommand::Create { .. }
            }
        ));

        let dump = Cli::try_parse_from(["arferry", "debug", "dump"]).expect("parse dump");
        assert!(matches!(
            dump.command,
            Command::Debug {
                command: DebugCommand::Dump
            }
        ));

        let handoff = Cli::try_parse_from([
            "arferry", "agent", "handoff", "-C", "kobo", "diff", "--stat", "--since", "opencode",
            "--json",
        ])
        .expect("parse agent handoff diff");
        assert!(matches!(
            handoff.command,
            Command::Agent {
                command: AgentCommand::Handoff(HandoffArgs {
                    ref agent,
                    command: HandoffCommand::Diff {
                        stat: true,
                        since: Some(_),
                        max_tool_output: 400,
                        json: true,
                    }
                })
            } if agent == "kobo"
        ));

        let missing = Cli::try_parse_from(["arferry", "agent", "handoff", "status"]).unwrap_err();
        assert_eq!(missing.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn session_without_subcommand_shows_help() {
        let err = Cli::try_parse_from(["arferry", "session"]).unwrap_err();
        assert_eq!(
            err.kind(),
            ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
        );
    }

    #[test]
    fn session_ls_accepts_both_runtimes_and_rejects_unknown() {
        let agy_cli =
            Cli::try_parse_from(["arferry", "session", "ls", "--runtime", "agy"]).expect("parse");
        assert!(matches!(
            agy_cli.command,
            Command::Session {
                command: SessionCommand::Ls {
                    runtime: Some(RuntimeArg::Agy),
                    all: false,
                    limit: None,
                    workspace: None,
                    unlinked: false,
                    agent: None,
                    archived: false,
                    duplicates: false,
                    quiet: false,
                    json: false,
                }
            }
        ));

        let opencode_cli = Cli::try_parse_from([
            "arferry",
            "session",
            "ls",
            "--runtime",
            "opencode",
            "-a",
            "-n",
            "5",
            "-w",
            "/tmp/ws",
            "-q",
        ])
        .expect("parse");
        assert!(matches!(
            opencode_cli.command,
            Command::Session {
                command: SessionCommand::Ls {
                    runtime: Some(RuntimeArg::OpenCode),
                    all: true,
                    limit: Some(5),
                    workspace: Some(_),
                    unlinked: false,
                    agent: None,
                    archived: false,
                    duplicates: false,
                    quiet: true,
                    json: false,
                }
            }
        ));

        let conflict =
            Cli::try_parse_from(["arferry", "session", "ls", "--quiet", "--json"]).unwrap_err();
        assert_eq!(conflict.kind(), ErrorKind::ArgumentConflict);

        let err =
            Cli::try_parse_from(["arferry", "session", "ls", "--runtime", "claude"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn session_ls_unlinked_and_agent_filters_parse() {
        let unlinked = Cli::try_parse_from(["arferry", "session", "ls", "-u"]).expect("parse");
        assert!(matches!(
            unlinked.command,
            Command::Session {
                command: SessionCommand::Ls {
                    unlinked: true,
                    agent: None,
                    ..
                }
            }
        ));

        let by_agent = Cli::try_parse_from(["arferry", "session", "ls", "--agent", "ferry-dev"])
            .expect("parse");
        assert!(matches!(
            by_agent.command,
            Command::Session {
                command: SessionCommand::Ls {
                    unlinked: false,
                    agent: Some(_),
                    ..
                }
            }
        ));

        let conflict =
            Cli::try_parse_from(["arferry", "session", "ls", "-u", "--agent", "x"]).unwrap_err();
        assert_eq!(conflict.kind(), ErrorKind::ArgumentConflict);
    }

    #[test]
    fn session_exec_parses_and_passes_args_through() {
        let cli = Cli::try_parse_from([
            "arferry",
            "session",
            "exec",
            "ses_daed8e46",
            "--switch",
            "--",
            "-p",
            "summarize this",
        ])
        .expect("parse");

        assert!(matches!(
            cli.command,
            Command::Session {
                command: SessionCommand::Exec {
                    ref id,
                    runtime: None,
                    switch: true,
                    ref args,
                }
            } if id == "ses_daed8e46" && args == &["-p".to_owned(), "summarize this".to_owned()]
        ));
    }

    #[test]
    fn runtime_commands_resume_each_runtime_natively() {
        let mut opencode = fake_session("ses_daed8e46", None, "/w");
        opencode.runtime = Runtime::OpenCode;
        let command = runtime_command(&opencode, &[]);
        assert_eq!(command.get_program(), "opencode");
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["-s", "ses_daed8e46"]
        );

        let agy = fake_session("34b48908", None, "/w");
        let command = runtime_command(&agy, &["-p".to_owned(), "hi".to_owned()]);
        assert_eq!(command.get_program(), "agy");
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args, ["--conversation", "34b48908", "-p", "hi"]);
    }

    fn fake_session(id: &str, parent: Option<&str>, ws: &str) -> Session {
        Session {
            runtime: Runtime::Agy,
            id: id.to_owned(),
            title: Some(id.to_owned()),
            preview: None,
            workspace: Some(PathBuf::from(ws)),
            updated_at: None,
            steps: 1,
            parent: parent.map(str::to_owned),
            depth: u32::from(parent.is_some()),
            status: String::new(),
            last_for_workspace: false,
            owners: Vec::new(),
            archived: false,
            hygiene: None,
        }
    }

    #[test]
    fn filter_sessions_hides_subagents_by_default_and_preserves_trees_when_all() {
        let input = vec![
            fake_session("r1", None, "/repo/a"),
            fake_session("c1", Some("r1"), "/repo/a"),
            fake_session("r2", None, "/repo/b"),
            fake_session("c2", Some("r2"), "/repo/b"),
        ];

        let default_res = filter_sessions(input.clone(), false, None, None);
        assert_eq!(default_res.hidden_subagents, 2);
        assert_eq!(
            default_res
                .sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["r1", "r2"]
        );

        let limited_all = filter_sessions(input.clone(), true, Some(1), None);
        assert_eq!(limited_all.hidden_subagents, 0);
        assert_eq!(
            limited_all
                .sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["r1", "c1"]
        );

        let ws_only = filter_sessions(input, true, None, Some(Path::new("/repo/b")));
        assert_eq!(
            ws_only
                .sessions
                .iter()
                .map(|s| s.id.as_str())
                .collect::<Vec<_>>(),
            ["r2", "c2"]
        );
    }

    #[test]
    fn session_transcript_parses_id_and_flags() {
        let cli = Cli::try_parse_from([
            "arferry",
            "session",
            "transcript",
            "ses_daed8e46",
            "--max-tool-output",
            "250",
            "--json",
        ])
        .expect("parse");

        assert!(matches!(
            cli.command,
            Command::Session {
                command: SessionCommand::Transcript {
                    id,
                    runtime: None,
                    max_tool_output: 250,
                    stat: false,
                    tools: false,
                    errors: false,
                    json: true,
                }
            } if id == "ses_daed8e46"
        ));
    }

    #[test]
    fn handoff_log_and_show_parse() {
        let log = Cli::try_parse_from([
            "arferry", "agent", "handoff", "-C", "ferry", "log", "--json",
        ])
        .expect("log");
        assert!(matches!(
            log.command,
            Command::Agent {
                command: AgentCommand::Handoff(HandoffArgs {
                    command: HandoffCommand::Log { json: true },
                    ..
                })
            }
        ));

        let show = Cli::try_parse_from([
            "arferry", "agent", "handoff", "-C", "ferry", "show", "hf_0123",
        ])
        .expect("show");
        assert!(matches!(
            show.command,
            Command::Agent {
                command: AgentCommand::Handoff(HandoffArgs {
                    command: HandoffCommand::Show { ref artifact },
                    ..
                })
            } if artifact == "hf_0123"
        ));
    }

    #[test]
    fn merge_and_rebase_parse() {
        let merge = Cli::try_parse_from(["arferry", "agent", "merge", "a", "b", "--name", "c"])
            .expect("merge");
        assert!(matches!(
            merge.command,
            Command::Agent {
                command: AgentCommand::Merge {
                    ref sources,
                    ref name,
                    json: false,
                }
            } if sources == &["a".to_owned(), "b".to_owned()] && name == "c"
        ));
        assert!(
            Cli::try_parse_from(["arferry", "agent", "merge", "a", "--name", "c"]).is_err(),
            "merge needs two sources"
        );

        let rebase =
            Cli::try_parse_from(["arferry", "agent", "rebase", "new", "--onto", "x", "--fork"])
                .expect("rebase");
        assert!(matches!(
            rebase.command,
            Command::Agent {
                command: AgentCommand::Rebase {
                    ref child,
                    ref onto,
                    fork: true,
                    yes: false,
                    json: false,
                }
            } if child == "new" && onto == "x"
        ));
    }

    fn hop(seq: u32, runtime: Runtime, session: &str) -> model::AgentHop {
        model::AgentHop {
            seq,
            runtime,
            session_id: session.to_owned(),
            workspace: None,
            added_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn resolve_hop_accepts_exact_prefix_and_runtime() {
        let hops = vec![
            hop(1, Runtime::OpenCode, "ses_a"),
            hop(2, Runtime::Agy, "agy_b"),
            hop(3, Runtime::Agy, "agy_c"),
        ];

        assert_eq!(resolve_hop(&hops, "opencode").expect("runtime").seq, 1);
        // latest hop of a runtime wins
        assert_eq!(resolve_hop(&hops, "agy").expect("runtime").seq, 3);
        assert_eq!(resolve_hop(&hops, "agy_b").expect("exact").seq, 2);
        assert_eq!(resolve_hop(&hops, "ses_").expect("prefix").seq, 1);
        assert!(resolve_hop(&hops, "nope").is_err());
    }

    fn detail_with(
        hops: Vec<model::AgentHop>,
        target: Option<model::AgentTarget>,
    ) -> model::AgentDetail {
        model::AgentDetail {
            id: "ag_test".to_owned(),
            name: "ferry".to_owned(),
            status: AgentStatus::Active,
            persona: None,
            current_target: target,
            parent_ids: Vec::new(),
            hops,
            cursors: Vec::new(),
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn resolve_head_prefers_the_stored_target_and_falls_back_to_the_latest_hop() {
        let hops = vec![
            hop(1, Runtime::OpenCode, "ses_a"),
            hop(2, Runtime::Agy, "agy_b"),
        ];

        let latest = resolve_head(&detail_with(hops.clone(), None)).expect("latest");
        assert_eq!((latest.0, latest.1.as_str()), (Runtime::Agy, "agy_b"));

        let stored = resolve_head(&detail_with(
            hops.clone(),
            Some(model::AgentTarget {
                runtime: Runtime::OpenCode,
                session_id: "ses_a".to_owned(),
            }),
        ))
        .expect("stored");
        assert_eq!((stored.0, stored.1.as_str()), (Runtime::OpenCode, "ses_a"));

        // A stale pointer degrades to the latest hop instead of failing.
        let stale = resolve_head(&detail_with(
            hops,
            Some(model::AgentTarget {
                runtime: Runtime::OpenCode,
                session_id: "ses_gone".to_owned(),
            }),
        ))
        .expect("stale");
        assert_eq!((stale.0, stale.1.as_str()), (Runtime::Agy, "agy_b"));
    }
}
