//! Shared CLI parsing and diagnostics.

pub mod errors;

use argh::{EarlyExit, FromArgs, TopLevelCommand};

/// Parses command-line options without printing rejected RPC arguments verbatim.
pub fn parse_cli<T: TopLevelCommand>() -> T {
    argh::from_env::<Redacted<T>>().0
}

struct Redacted<T>(T);

impl<T: TopLevelCommand> TopLevelCommand for Redacted<T> {}

impl<T: TopLevelCommand> FromArgs for Redacted<T> {
    fn from_args(command: &[&str], args: &[&str]) -> Result<Self, EarlyExit> {
        T::from_args(command, args).map(Self).map_err(|mut exit| {
            // argh echoes unknown arguments, including --option=value and -okey=value.
            if exit.status.is_err()
                && (exit.output.contains("bitcoin-rpc-") || exit.output.contains("bitcoind.rpc_"))
            {
                exit.output = "Invalid Bitcoin RPC argument. Separate the option and its value with a space or use BITCOIND_RPC_* variables.".into();
            }
            exit
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test CLI.
    #[derive(FromArgs)]
    struct Args {}

    #[test]
    fn rejected_arguments_do_not_echo_credentials() {
        for arg in [
            "--bitcoin-rpc-url=https://rpc.example/v2/private-key",
            "--bitcoin-rpc-bearer-token=private-key",
            "-obitcoind.rpc_password=private-key",
        ] {
            let err = Redacted::<Args>::from_args(&["test"], &[arg])
                .err()
                .unwrap();
            assert!(err.status.is_err());
            assert!(!err.output.contains("private-key"));
        }
    }
}
