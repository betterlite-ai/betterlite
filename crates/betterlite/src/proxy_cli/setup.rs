use super::deps::{CliIo, SharedWriter};
use super::error::RunError;
use crate::setup_wizard::runtime::probe::NativeCheck;
use crate::setup_wizard::runtime::{ExecLauncher, SystemRandom};
use crate::setup_wizard::{WizardDeps, WizardIo, run_setup_wizard};
use crate::terminal_styling::supports_color;
use std::collections::BTreeMap;
use std::io::{self, IsTerminal as _};
use tokio::runtime::Builder;
use tokio::task::JoinSet;

pub(super) async fn run(
    environment: &BTreeMap<String, String>,
    output: &CliIo,
) -> Result<u8, RunError> {
    let copied = environment.clone();
    let mut writer = output.output.clone();
    let mut jobs = JoinSet::new();
    jobs.spawn_blocking(move || invoke(&copied, &mut writer));
    let result = jobs.join_next().await.ok_or(RunError::Unavailable {
        feature: "setup worker",
    })?;
    result
        .map_err(|error| RunError::Failure {
            message: error.to_string(),
        })?
        .map_err(RunError::Io)
}

fn invoke(copied: &BTreeMap<String, String>, writer: &mut SharedWriter) -> io::Result<u8> {
    let directory = std::env::current_dir()?;
    let mut reader = io::stdin().lock();
    let mut io = WizardIo {
        reader: &mut reader,
        writer,
        is_tty: io::stdout().is_terminal(),
        colors: supports_color(copied),
    };
    let check = NativeCheck {
        environment: copied.clone(),
        runtime: Builder::new_current_thread().enable_all().build()?,
    };
    let deps = WizardDeps {
        version: env!("CARGO_PKG_VERSION"),
        directory: &directory,
        checks: &check,
        random: &SystemRandom,
        launcher: &ExecLauncher,
        environment: copied,
    };
    let _outcome = run_setup_wizard(&mut io, &deps);
    Ok(0)
}
