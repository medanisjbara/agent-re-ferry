//! arferry — move an agent's continuity across runtimes.

mod adapters;
mod ledger;
mod model;
mod paths;
mod render;
mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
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
        /// Print full session IDs only, one per line.
        #[arg(short, long, conflicts_with = "json")]
        quiet: bool,
        /// Emit JSON on stdout instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Emit a deterministically reduced transcript for a session.
    Digest {
        /// Session id or unique prefix.
        id: String,
        /// Runtime owning the session (inferred from id format when omitted).
        #[arg(long, value_enum)]
        runtime: Option<RuntimeArg>,
        /// Maximum characters kept per tool output block.
        #[arg(long, default_value_t = 400)]
        max_tool_output: usize,
        /// Emit JSON on stdout instead of text.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum DebugCommand {
    /// Dump the entire global ledger as JSON.
    Dump,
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
            quiet,
            json,
        } => {
            let mut sessions = Vec::new();
            if runtime.is_none() || matches!(runtime, Some(RuntimeArg::Agy)) {
                sessions.extend(adapters::agy::Store::from_env()?.list()?);
            }
            if runtime.is_none() || matches!(runtime, Some(RuntimeArg::OpenCode)) {
                sessions.extend(adapters::opencode::Store::from_env()?.list()?);
            }
            sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
            let filtered = filter_sessions(sessions, all, limit, workspace.as_deref());
            if json {
                render::json(&filtered.sessions)
            } else if quiet {
                render::ids(&filtered.sessions)
            } else {
                render::table(&filtered.sessions, filtered.hidden_subagents)
            }
        }
        SessionCommand::Digest {
            id,
            runtime,
            max_tool_output,
            json,
        } => {
            let target = infer_runtime(runtime, &id);
            let options = transcript::ReduceOptions {
                max_tool_output_chars: max_tool_output,
                ..Default::default()
            };
            let digest = match target {
                RuntimeArg::OpenCode => {
                    adapters::opencode::Store::from_env()?.digest(&id, options)?
                }
                RuntimeArg::Agy => adapters::agy::Store::from_env()?.digest(&id, options)?,
            };

            if json {
                render::json(&digest)
            } else {
                render::digest_text(&digest)
            }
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
    use clap::CommandFactory;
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
    fn session_digest_parses_id_and_flags() {
        let cli = Cli::try_parse_from([
            "arferry",
            "session",
            "digest",
            "ses_daed8e46",
            "--max-tool-output",
            "250",
            "--json",
        ])
        .expect("parse");

        assert!(matches!(
            cli.command,
            Command::Session {
                command: SessionCommand::Digest {
                    id,
                    runtime: None,
                    max_tool_output: 250,
                    json: true,
                }
            } if id == "ses_daed8e46"
        ));
    }
}
