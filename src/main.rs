//! arferry — move an agent's continuity across runtimes.
//!
//! This is the skeleton: a buildable binary that knows its own name and version.
//! Every command lands in a later PR.

use clap::Parser;

/// Move an agent's continuity across runtimes.
#[derive(Debug, Parser)]
#[command(name = "arferry", version, about, arg_required_else_help = true)]
struct Cli {}

fn main() {
    let _cli = Cli::parse();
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
}
