pub mod args;
mod database;
pub mod deps;
mod diagnostics;
mod error;
mod launch;
mod options;
mod style;

mod tests;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::iter::once;
use std::process::ExitCode;

use clap::Parser as _;

use args::Cli;
use deps::{CliIo, CliParts, Ports};

pub async fn run_cli(
    args: &[String],
    environment: &mut BTreeMap<String, String>,
    io: &CliIo,
    parts: &CliParts,
) -> ExitCode {
    ExitCode::from(run_cli_status(args, environment, io, parts).await)
}

pub async fn run_cli_status(
    args: &[String],
    environment: &mut BTreeMap<String, String>,
    io: &CliIo,
    parts: &CliParts,
) -> u8 {
    let cli = match parse(args, io) {
        Ok(cli) => cli,
        Err(status) => return status,
    };
    let ports = Ports { io, parts };
    let outcome = async {
        let resolved = options::resolve(&cli, environment)?;
        if let Some(status) = diagnostics::run(&cli, &resolved, environment, &ports).await? {
            return Ok(status);
        }
        let setup = database::run(&cli, environment, &ports).await?;
        launch::Launch {
            cli: &cli,
            resolved: &resolved,
            environment,
            ports: &ports,
        }
        .run(setup)
        .await
    }
    .await;
    match outcome {
        Ok(status) => status,
        Err(error) => {
            let _reported = error.report(io);
            error.exit_code()
        }
    }
}

// clap's usage and parse errors print like click's and keep its exit code 2
fn parse(args: &[String], io: &CliIo) -> Result<Cli, u8> {
    let parsed = Cli::try_parse_from(once("litellm".to_owned()).chain(args.iter().cloned()));
    match parsed {
        Ok(cli) => Ok(cli),
        Err(error) => {
            let mut writer = if error.use_stderr() {
                io.stderr.clone()
            } else {
                io.output.clone()
            };
            let status = u8::try_from(error.exit_code()).unwrap_or(2);
            if write!(writer, "{error}").is_err() {
                return Err(2);
            }
            Err(status)
        }
    }
}
