//! arferry — move an agent's continuity across runtimes.

mod adapters;
mod model;
mod render;

use anyhow::Result;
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
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum RuntimeArg {
    Agy,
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
            if json {
                render::json(&sessions)
            } else {
                render::table(&sessions)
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
    fn session_ls_only_knows_agy_for_now() {
        let cli =
            Cli::try_parse_from(["arferry", "session", "ls", "--runtime", "agy"]).expect("parse");
        assert!(matches!(
            cli.command,
            Command::Session {
                command: SessionCommand::Ls { json: false, .. }
            }
        ));

        let alias_cli =
            Cli::try_parse_from(["arferry", "sessions", "ls", "--json"]).expect("alias parse");
        assert!(matches!(
            alias_cli.command,
            Command::Session {
                command: SessionCommand::Ls { json: true, .. }
            }
        ));

        let err =
            Cli::try_parse_from(["arferry", "session", "ls", "--runtime", "opencode"]).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidValue);
    }
}
