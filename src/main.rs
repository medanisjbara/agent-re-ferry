//! arferry — move an agent's continuity across runtimes.

mod adapters;
mod model;
mod render;
mod transcript;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use model::Source;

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
        /// Emit JSON on stdout instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Emit a deterministically reduced transcript for a session.
    Digest {
        /// Session id or unique prefix.
        id: String,
        /// Runtime owning the session (inferred from `ses_` prefix when omitted).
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
            command: SessionCommand::Ls { runtime, json },
        } => {
            let mut sessions = Vec::new();
            if runtime.is_none() || matches!(runtime, Some(RuntimeArg::Agy)) {
                sessions.extend(adapters::agy::Store::from_env()?.list()?);
            }
            if runtime.is_none() || matches!(runtime, Some(RuntimeArg::OpenCode)) {
                sessions.extend(adapters::opencode::Store::from_env()?.list()?);
            }
            sessions.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
            if json {
                render::json(&sessions)
            } else {
                render::table(&sessions)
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
                Some(RuntimeArg::OpenCode) => RuntimeArg::OpenCode,
                Some(RuntimeArg::Agy) => {
                    bail!("agy transcript decoding is not implemented yet");
                }
                None if id.starts_with("ses_") => RuntimeArg::OpenCode,
                None => {
                    bail!(
                        "cannot infer runtime for '{id}' (agy transcript decoding is not implemented yet; pass --runtime opencode for an OpenCode session)"
                    );
                }
            };

            let digest = match target {
                RuntimeArg::OpenCode => {
                    let options = adapters::opencode::transcript::ReduceOptions {
                        max_tool_output_chars: max_tool_output,
                        ..Default::default()
                    };
                    adapters::opencode::Store::from_env()?.digest(&id, options)?
                }
                RuntimeArg::Agy => unreachable!("handled above"),
            };

            if json {
                render::json(&digest)
            } else {
                render::digest_text(&digest)
            }
        }
    }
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
                    json: false
                }
            }
        ));

        let opencode_cli =
            Cli::try_parse_from(["arferry", "session", "ls", "--runtime", "opencode"])
                .expect("parse");
        assert!(matches!(
            opencode_cli.command,
            Command::Session {
                command: SessionCommand::Ls {
                    runtime: Some(RuntimeArg::OpenCode),
                    json: false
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
                    json: true
                }
            }
        ));

        let err =
            Cli::try_parse_from(["arferry", "session", "ls", "--runtime", "claude"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidValue);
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
