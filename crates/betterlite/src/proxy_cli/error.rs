use std::collections::BTreeMap;
use std::io::{self, Write};

use betterlite_config::sections::database_startup::job::{SetupFailure, classify};
use betterlite_db::migration_recovery::RecoveryError;
use tokio::task::JoinError;

use crate::diagnostic_commands::DiagnosticError;
use crate::lifespan::error::LifespanError;
use crate::listener_flags::ListenerFlagsError;
use crate::startup_input::StartupInputError;

use super::deps::CliIo;
use super::deps::ports::PortError;
use super::style::RED;
use crate::terminal_styling::{color, supports_color};

const SETUP_FAILED: &str = "LiteLLM Proxy: Database setup failed after multiple retries. The proxy cannot start safely. Please check your database connection and migration status.";

#[derive(Debug, thiserror::Error)]
pub enum RunError {
    #[error(transparent)]
    Listener(#[from] ListenerFlagsError),
    #[error("{message}")]
    Usage { message: String },
    #[error("{message}")]
    Failure { message: String },
    #[error("{message}")]
    Click { message: String },
    #[error("")]
    Reported { exit_code: u8 },
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("setup worker failed: {0}")]
    SetupTask(#[from] JoinError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Port(Box<PortError>),
    #[error(transparent)]
    StartupInput(Box<StartupInputError>),
    #[error(transparent)]
    Diagnostic(Box<DiagnosticError>),
    #[error(transparent)]
    Lifespan(Box<LifespanError>),
    #[error("{feature} is configured but no implementation is installed for it")]
    Unavailable { feature: &'static str },
}

impl From<PortError> for RunError {
    fn from(error: PortError) -> Self {
        Self::Port(Box::new(error))
    }
}

impl From<StartupInputError> for RunError {
    fn from(error: StartupInputError) -> Self {
        Self::StartupInput(Box::new(error))
    }
}

impl From<DiagnosticError> for RunError {
    fn from(error: DiagnosticError) -> Self {
        Self::Diagnostic(Box::new(error))
    }
}

impl From<LifespanError> for RunError {
    fn from(error: LifespanError) -> Self {
        Self::Lifespan(Box::new(error))
    }
}

impl RunError {
    pub(crate) fn exit_code(&self) -> u8 {
        match self {
            Self::Reported { exit_code } => *exit_code,
            Self::Usage { .. } => 2,
            Self::StartupInput(error) => {
                if matches!(
                    error.as_ref(),
                    StartupInputError::UnknownCommand { .. } | StartupInputError::MetricsPortClash
                ) {
                    2
                } else {
                    1
                }
            }
            Self::Diagnostic(error) => {
                if matches!(error.as_ref(), DiagnosticError::ConfigRequired) {
                    2
                } else {
                    1
                }
            }
            Self::Listener(_)
            | Self::Click { .. }
            | Self::Failure { .. }
            | Self::Io(_)
            | Self::SetupTask(_)
            | Self::Json(_)
            | Self::Port(_)
            | Self::Lifespan(_)
            | Self::Unavailable { .. } => 1,
        }
    }

    pub(crate) fn report(&self, io: &CliIo) -> io::Result<()> {
        let mut stderr = io.stderr.clone();
        match self {
            Self::Reported { .. } => Ok(()),
            Self::Usage { message } | Self::Click { message } => {
                writeln!(stderr, "Error: {message}")
            }
            Self::Failure { .. } | Self::Listener(_) => writeln!(stderr, "{self}"),
            Self::Io(_)
            | Self::SetupTask(_)
            | Self::Json(_)
            | Self::Port(_)
            | Self::StartupInput(_)
            | Self::Diagnostic(_)
            | Self::Lifespan(_)
            | Self::Unavailable { .. } => writeln!(stderr, "Error: {self}"),
        }
    }

    // run_server prints the red setup line, then exits 1 after the retries are exhausted
    pub(crate) fn setup_failed(
        environment: &BTreeMap<String, String>,
        io: &CliIo,
    ) -> io::Result<Self> {
        red_line(&mut io.output.clone(), SETUP_FAILED, environment)?;
        Ok(Self::Reported { exit_code: 1 })
    }

    // a raised migration error exits 2, and every other failure reaches the retried-False branch
    pub(crate) fn database_migration(
        error: &RecoveryError,
        environment: &BTreeMap<String, String>,
        io: &CliIo,
    ) -> io::Result<Self> {
        match classify(error) {
            SetupFailure::RetriesExhausted => Self::setup_failed(environment, io),
            SetupFailure::Unrecoverable => {
                let message = format!("LiteLLM Proxy: Database migration cannot proceed. {error}");
                red_line(&mut io.stderr.clone(), &message, environment)?;
                Ok(Self::Reported { exit_code: 2 })
            }
        }
    }
}

fn red_line<W>(
    writer: &mut W,
    message: &str,
    environment: &BTreeMap<String, String>,
) -> io::Result<()>
where
    W: Write + ?Sized,
{
    let painted = color(RED, message, supports_color(environment));
    writeln!(writer, "{painted}")
}
