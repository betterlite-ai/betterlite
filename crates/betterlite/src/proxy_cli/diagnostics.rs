use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_http::health_probe::{HEALTH_TIMEOUT, ReqwestHealth};
use rust_decimal::Decimal;
use serde::Serialize;

use super::args::Cli;
use super::deps::{CliIo, Ports};
use super::error::RunError;
use super::options::Resolved;
use super::style::YELLOW;
use crate::diagnostic_commands::{
    DiagnosticError, ProcessLauncher, SilentLauncher, config_validation_command, health_command,
    needs_ollama, ollama_serve, test_command, version_command,
};
use crate::startup_input::{
    PositionalCommand, classify_positional, decode_headers, xai_login_lines,
};
use crate::terminal_styling::{color, supports_color};

const ENFORCE_NOTICE: &str = "LiteLLM Proxy: --enforce_prisma_migration_check is deprecated and has no effect, because the proxy always exits when database setup fails at startup. You can safely remove it.";

pub(crate) async fn run(
    cli: &Cli,
    resolved: &Resolved,
    environment: &mut BTreeMap<String, String>,
    ports: &Ports<'_>,
) -> Result<Option<u8>, RunError> {
    if let Some(status) = early(cli, resolved, environment, ports).await? {
        return Ok(Some(status));
    }
    let headers = match cli.headers.as_deref() {
        Some(raw) => decode_headers(raw)?,
        None => None,
    };
    save_worker_config(cli, resolved, headers.as_ref(), environment)?;
    warn_ignored(cli, ports.io)?;
    Ok(None)
}

async fn early(
    cli: &Cli,
    resolved: &Resolved,
    environment: &BTreeMap<String, String>,
    ports: &Ports<'_>,
) -> Result<Option<u8>, RunError> {
    if let Some(status) = positional(cli, ports).await? {
        return Ok(Some(status));
    }
    if let Some(status) = informational(cli, environment, ports.io)? {
        return Ok(Some(status));
    }
    probes(cli, resolved, ports)
}

async fn positional(cli: &Cli, ports: &Ports<'_>) -> Result<Option<u8>, RunError> {
    match classify_positional(&cli.cli_args)? {
        PositionalCommand::XaiOauthLogin => {
            let login = ports
                .parts
                .xai_login
                .as_deref()
                .ok_or(RunError::Unavailable {
                    feature: "the xAI OAuth login",
                })?;
            let (auth_file, expires_at) = login.login().await?;
            let mut output = ports.io.output.clone();
            for line in xai_login_lines(&auth_file, expires_at) {
                writeln!(output, "{line}").map_err(RunError::Io)?;
            }
            Ok(Some(0))
        }
        PositionalCommand::None => Ok(None),
    }
}

fn informational(
    cli: &Cli,
    environment: &BTreeMap<String, String>,
    io: &CliIo,
) -> Result<Option<u8>, RunError> {
    if cli.setup > 0 {
        writeln!(io.stderr.clone(), "the setup wizard is not installed").map_err(RunError::Io)?;
        return Ok(Some(1));
    }
    if cli.version > 0 {
        version_command(env!("CARGO_PKG_VERSION"), &mut io.output.clone())?;
        return Ok(Some(0));
    }
    if cli.validate_config > 0 {
        return validate_config(cli, environment, io).map(Some);
    }
    if cli.enforce_prisma_migration_check > 0 {
        let line = color(YELLOW, ENFORCE_NOTICE, supports_color(environment));
        writeln!(io.output.clone(), "{line}").map_err(RunError::Io)?;
    }
    Ok(None)
}

fn probes(cli: &Cli, resolved: &Resolved, ports: &Ports<'_>) -> Result<Option<u8>, RunError> {
    if needs_ollama(cli.model.as_deref(), cli.api_base.as_deref()) {
        serve_ollama(ports)?;
    }
    if cli.health > 0 {
        return run_health(resolved, ports).map(Some);
    }
    if cli.test > 0 {
        test_command(
            &resolved.server.host,
            resolved.server.port,
            cli.model.as_deref(),
            &mut ports.io.output.clone(),
        )?;
        return Ok(Some(0));
    }
    Ok(None)
}

fn serve_ollama(ports: &Ports<'_>) -> Result<(), RunError> {
    let silent = SilentLauncher;
    let launcher: &(dyn ProcessLauncher + Send + Sync) = match &ports.parts.processes {
        Some(processes) => processes.as_ref(),
        None => &silent,
    };
    ollama_serve(launcher, &mut ports.io.output.clone())?;
    Ok(())
}

fn run_health(resolved: &Resolved, ports: &Ports<'_>) -> Result<u8, RunError> {
    let transport =
        match ports.parts.health.as_ref() {
            Some(transport) => Arc::clone(transport),
            None => Arc::new(ReqwestHealth::new(HEALTH_TIMEOUT).map_err(|source| {
                RunError::Failure {
                    message: source.to_string(),
                }
            })?),
        };
    health_command(
        &resolved.server.host,
        resolved.server.port,
        transport.as_ref(),
        &mut ports.io.output.clone(),
    )?;
    Ok(0)
}

fn validate_config(
    cli: &Cli,
    environment: &BTreeMap<String, String>,
    io: &CliIo,
) -> Result<u8, RunError> {
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    let path = cli.config.as_deref().map(Path::new);
    let mut output = io.output.clone();
    let mut errors = io.stderr.clone();
    match config_validation_command(path, &loader, &mut output, &mut errors) {
        Ok(()) => Ok(0),
        Err(DiagnosticError::ConfigRequired) => Err(RunError::Usage {
            message: DiagnosticError::ConfigRequired.to_string(),
        }),
        Err(DiagnosticError::ConfigInvalid { .. }) => Ok(1),
        Err(error) => Err(RunError::Diagnostic(error)),
    }
}

#[derive(Serialize)]
#[serde(transparent)]
struct Flag(bool);

#[derive(Serialize)]
struct WorkerConfig<'config> {
    model: Option<&'config str>,
    alias: Option<&'config str>,
    api_base: Option<&'config str>,
    api_version: &'config str,
    debug: Flag,
    detailed_debug: Flag,
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    request_timeout: Option<i64>,
    #[serde(with = "rust_decimal::serde::arbitrary_precision_option")]
    max_budget: Option<Decimal>,
    drop_params: Flag,
    add_function_to_prompt: Flag,
    headers: Option<&'config BTreeMap<String, String>>,
    save: Flag,
    config: Option<&'config str>,
    use_queue: Flag,
}

fn save_worker_config(
    cli: &Cli,
    resolved: &Resolved,
    headers: Option<&BTreeMap<String, String>>,
    environment: &mut BTreeMap<String, String>,
) -> Result<(), RunError> {
    let payload = WorkerConfig {
        model: cli.model.as_deref(),
        alias: cli.alias.as_deref(),
        api_base: cli.api_base.as_deref(),
        api_version: &resolved.api_version,
        debug: Flag(resolved.debug),
        detailed_debug: Flag(resolved.detailed_debug),
        temperature: cli.temperature,
        max_tokens: cli.max_tokens,
        request_timeout: cli.request_timeout,
        max_budget: cli.max_budget,
        drop_params: Flag(cli.drop_params > 0),
        add_function_to_prompt: Flag(cli.add_function_to_prompt > 0),
        headers,
        save: Flag(cli.save > 0),
        config: cli.config.as_deref(),
        use_queue: Flag(cli.use_queue > 0),
    };
    let encoded = serde_json::to_string(&payload).map_err(|source| RunError::Failure {
        message: source.to_string(),
    })?;
    environment.insert("WORKER_CONFIG".to_owned(), encoded);
    Ok(())
}

fn warn_ignored(cli: &Cli, io: &CliIo) -> Result<(), RunError> {
    let mut stderr = io.stderr.clone();
    for (present, flag) in [
        (cli.log_config.is_some(), "--log_config"),
        (cli.use_queue > 0, "--use_queue"),
        (cli.test_async > 0, "--test_async"),
        (cli.num_requests.is_some(), "--num_requests"),
    ] {
        if present {
            writeln!(stderr, "warning: {flag} is accepted but has no effect")
                .map_err(RunError::Io)?;
        }
    }
    Ok(())
}
