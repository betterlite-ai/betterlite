use std::io::{self, BufRead, Write};
use std::path::Path;

use crate::provider_selection::fallback::{FallbackError, select_fallback};
use crate::provider_selection::{PROVIDERS, SelectError, select_providers};
use crate::styled_input::{StyledInputError, styled_input};
use crate::terminal_styling::{blue, bold, dim, grey};
use crate::welcome::{WelcomeError, print_welcome};
use betterlite_config::loader::EnvironmentLookup;

pub mod config;
mod keys;
mod output;
pub mod runtime;
mod tests;

pub struct WizardIo<'io> {
    pub reader: &'io mut dyn BufRead,
    pub writer: &'io mut dyn Write,
    pub is_tty: bool,
    pub colors: bool,
}
pub trait KeyCheck: Send + Sync {
    fn check(&self, model: &str, api_key: &str) -> bool;
}
pub trait MasterKeySource {
    fn bytes(&self) -> io::Result<[u8; 32]>;
}
pub trait Launcher {
    fn exec(&self, program: &Path, args: &[String]) -> io::Error;
}
pub struct WizardDeps<'deps> {
    pub version: &'deps str,
    pub directory: &'deps Path,
    pub checks: &'deps dyn KeyCheck,
    pub random: &'deps dyn MasterKeySource,
    pub launcher: &'deps dyn Launcher,
    pub environment: &'deps dyn EnvironmentLookup,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WizardOutcome {
    Cancelled,
    Saved,
    WriteFailed,
    LaunchFailed,
    Failed,
}
#[derive(Debug, thiserror::Error)]
enum WizardError {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Selection(#[from] SelectError),
    #[error(transparent)]
    Input(#[from] StyledInputError),
    #[error(transparent)]
    Welcome(#[from] WelcomeError),
}
impl WizardIo<'_> {
    fn ask(&mut self, label: &str, hint: &str) -> Result<String, WizardError> {
        let prompt = format!(
            "  {} {label} {}: ",
            blue("\u{276f}", self.colors),
            grey(hint, self.colors)
        );
        Ok(styled_input(
            &prompt,
            self.is_tty,
            self.reader,
            self.writer,
        )?)
    }
    fn section(&mut self, title: &str) -> io::Result<()> {
        writeln!(
            self.writer,
            "\n{}\n",
            dim(&format!("  {}", "\u{254c}".repeat(74)), self.colors)
        )?;
        writeln!(self.writer, "  {}", bold(title, self.colors))
    }
}
#[must_use]
pub fn run_setup_wizard(io: &mut WizardIo<'_>, deps: &WizardDeps<'_>) -> WizardOutcome {
    match run(io, deps) {
        Ok(outcome) => outcome,
        Err(error) => {
            let cancelled = match &error {
                WizardError::Selection(SelectError::Cancelled) => true,
                WizardError::Io(source)
                | WizardError::Input(StyledInputError::Io(source))
                | WizardError::Welcome(WelcomeError::Io(source))
                | WizardError::Selection(SelectError::Fallback(FallbackError::Io(source))) => {
                    source.kind() == io::ErrorKind::UnexpectedEof
                }
            };
            if cancelled {
                let _reported =
                    writeln!(io.writer, "\n\n  {}\n", grey("Setup cancelled.", io.colors));
                WizardOutcome::Cancelled
            } else {
                let _reported = writeln!(io.writer, "\n  Setup failed: {error}");
                WizardOutcome::Failed
            }
        }
    }
}
fn run(io: &mut WizardIo<'_>, deps: &WizardDeps<'_>) -> Result<WizardOutcome, WizardError> {
    print_welcome(deps.version, io.colors, io.writer)?;
    writeln!(io.writer, "  {}\n", bold("Lets get started.", io.colors))?;
    let providers = if io.is_tty {
        select_providers(deps.environment, io.reader, io.writer)?
    } else {
        select_fallback(io.reader, io.writer, io.colors)
            .map_err(SelectError::from)?
            .iter()
            .filter_map(|index| PROVIDERS.get(*index))
            .collect()
    };
    let env = keys::collect(io, &providers, deps.checks)?;
    let (port, master) = keys::settings(io, deps.random)?;
    let path = deps.directory.join("litellm_config.yaml");
    let config = config::build_config(&providers, &env, &master);
    if let Err(error) = config::save(&path, &config) {
        writeln!(
            io.writer,
            "\n  {} {error}",
            bold("\u{2718} Could not write config:", io.colors)
        )?;
        writeln!(
            io.writer,
            "  Try running from a directory you have write access to.\n"
        )?;
        return Ok(WizardOutcome::WriteFailed);
    }
    output::success(io, &path, port, &master)?;
    output::offer(io, &path, port, &master, deps.launcher)
}
