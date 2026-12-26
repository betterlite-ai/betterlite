use std::collections::BTreeMap;
use std::process::ExitCode;
use std::sync::Arc;

use betterlite::proxy_cli::deps::{CliIo, CliParts, OutputBuffer};
use betterlite::proxy_cli::run_cli;
use betterlite::startup_input::PortProber;
use serde::Deserialize;
use serde_json::json;
use tokio::runtime::Builder;

use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

const SKIP_MESSAGE: &str = "LiteLLM: Setup complete. Skipping server startup as requested.";

pub(crate) struct Op;

#[derive(Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Operation {
    SkipServerStartup,
    MetricsPortEqualToPort,
    UnknownFlag,
    NumWorkersEnv,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    operation: Operation,
    args: Vec<String>,
    env: BTreeMap<String, String>,
}

struct FreePort;

impl PortProber for FreePort {
    fn in_use(&self, _port: u16) -> bool {
        false
    }
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let mut environment = input.env.clone();
        let (code, output, stderr) = invoke_cli(&input.args, &mut environment)?;
        let exit_code = exit_number(code);
        match input.operation {
            Operation::SkipServerStartup => Ok(json!({
                "exit_code": exit_code,
                "skipped": output.text().contains(SKIP_MESSAGE),
            })),
            Operation::MetricsPortEqualToPort => Ok(json!({
                "exit_code": exit_code,
                "message": usage_message(&stderr.text()),
            })),
            Operation::UnknownFlag => {
                let flag = input.args.first().cloned().unwrap_or_default();
                Ok(json!({
                    "exit_code": exit_code,
                    "names_flag": stderr.text().contains(&flag),
                }))
            }
            Operation::NumWorkersEnv => Ok(json!({
                "exit_code": exit_code,
                "num_workers": environment.get("NUM_WORKERS").cloned().unwrap_or_default(),
            })),
        }
    }
}

fn invoke_cli(
    args: &[String],
    environment: &mut BTreeMap<String, String>,
) -> Result<(ExitCode, OutputBuffer, OutputBuffer), Box<HelperError>> {
    let (io, output, stderr) = CliIo::buffered();
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .or_config_error()?;
    let parts = CliParts {
        health: None,
        processes: None,
        prober: Some(Arc::new(FreePort)),
        random: None,
        xai_login: None,
        kms: None,
        tokens: None,
        database: None,
        metrics: None,
        backends: None,
        lifespan: None,
        startup: None,
        shutdown: None,
        serve: None,
        collector_handler: None,
    };
    let code = runtime.block_on(run_cli(args, environment, &io, &parts));
    Ok((code, output, stderr))
}

fn exit_number(code: ExitCode) -> u8 {
    if code == ExitCode::from(0_u8) {
        return 0;
    }
    if code == ExitCode::from(1_u8) {
        return 1;
    }
    if code == ExitCode::from(2_u8) {
        return 2;
    }
    255
}

fn usage_message(stderr: &str) -> String {
    let mut lines = stderr.lines().filter(|line| !line.trim().is_empty());
    let Some(line) = lines.next_back() else {
        return String::new();
    };
    line.strip_prefix("Error: ").unwrap_or(line).to_owned()
}
