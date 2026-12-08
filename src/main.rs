//! arferry — move an agent's continuity across runtimes.

mod adapters;
mod model;
mod render;
mod transcript;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use model::{Runtime, Session, Source};

#[derive(Debug, Parser)]
#[command(name = "arferry", version, about, arg_required_else_help = true)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Inspect native runtime sessions.
    #[command(alias = "sessions")]
    Session {
        #[command(subcommand)]
        command: SessionCommand,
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

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RuntimeArg {
    Agy,
    #[value(name = "opencode")]
    OpenCode,
}

fn main() -> Result<()> {
    restore_sigpipe();

    match Cli::parse().command {
        Command::Session {
            command:
                SessionCommand::Ls {
                    runtime,
                    all,
                    limit,
                    workspace,
                    quiet,
                    json,
                },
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
        Command::Session {
            command:
                SessionCommand::Digest {
                    id,
                    runtime,
                    max_tool_output,
                    json,
                },
        } => {
            let target = match runtime {
                Some(explicit) => explicit,
                None if id.starts_with("ses_") => RuntimeArg::OpenCode,
                None => RuntimeArg::Agy,
            };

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

        let alias_cli =
            Cli::try_parse_from(["arferry", "sessions", "ls", "--json"]).expect("alias parse");
        assert!(matches!(
            alias_cli.command,
            Command::Session {
                command: SessionCommand::Ls {
                    runtime: None,
                    json: true,
                    ..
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
