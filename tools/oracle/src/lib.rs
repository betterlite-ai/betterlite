#![expect(
    clippy::disallowed_types,
    reason = "The oracle compares arbitrary provider JSON, so captured payloads require serde_json::Value."
)]

pub mod a2a_http;
mod artifacts;
pub mod budget_http;
pub mod case;
mod cli;
mod compare;
pub mod config_include_fixtures;
pub mod daily_usage_fixture;
pub mod dashboard_fixture;
pub mod dashboard_governance_fixture;
pub mod discovery_http;
pub mod finops_fixture;
// Scoped to fixtures/redis.rs; mod.rs and inline modules are denied by the lint table.
#[path = "fixtures/redis.rs"]
pub mod fixtures;
mod gateway;
#[expect(
    clippy::disallowed_methods,
    reason = "Helper operations build provider JSON with serde_json::json!."
)]
pub mod helpers;
pub mod http;
pub mod http_scenarios;
pub mod insights_http;

pub mod model_insights_http;

pub mod oracle_comparison_contracts;
pub mod paths;
pub mod process;
#[expect(
    clippy::mod_module_files,
    reason = "The probe operations live one per module, and mod.rs keeps their closed enum and dispatch together."
)]
pub mod router_probes;
mod routing_component_oracle;

pub mod routing_probe_ipc;
pub mod routing_scenarios;
pub mod runner;
pub mod sdk_http;
pub mod search_http;
pub mod websocket_driver;
pub mod websocket_oracle;

mod tests;

use std::io;
use std::path::PathBuf;
use std::process::{ExitCode, ExitStatus};
use std::str::Utf8Error;
use std::sync::mpsc::RecvError;
use std::time::{Duration, SystemTimeError};

use betterlite_oracle_runner::error::HelperRunError;
use betterlite_oracle_runner::multipart_oracle::error::MultipartError;
use betterlite_postgres_fixture::error::FixtureError;
use case::browser_flow::PlaceholderError;
use http::browser_flow::BrowserFlowError;
use http::saml_idp::SamlIdpError;
use sdk_http::error::SdkHttpError;
use thiserror::Error;
use websocket_driver::DriverError;
use websocket_oracle::decode::DecodeError;

#[derive(Debug, Error)]
pub enum OracleError {
    #[error("WebSocket driver failed: {0}")]
    WebSocket(#[from] DriverError),
    #[error("SDK HTTP oracle failed: {0}")]
    SdkHttp(#[from] SdkHttpError),
    #[error("invalid SDK HTTP case {path}: {source}")]
    SdkHttpCase {
        path: PathBuf,
        #[source]
        source: SdkHttpError,
    },
    #[error("invalid WebSocket case {path}: {source}")]
    WebSocketCase {
        path: PathBuf,
        #[source]
        source: DecodeError,
    },
    #[error(transparent)]
    GatewayPort(#[from] paths::PortError),
    #[error(transparent)]
    Cli(#[from] clap::Error),
    #[error("cannot parse case {path}: {source}")]
    CaseParse {
        path: PathBuf,
        #[source]
        source: Box<serde_saphyr::Error>,
    },
    #[error("invalid case {path}: {message}")]
    CaseInvalid { path: PathBuf, message: String },
    #[error("invalid case {path} step {index}: {source}")]
    CaseBrowserFlowPlaceholder {
        path: PathBuf,
        index: usize,
        #[source]
        source: PlaceholderError,
    },
    #[error("case is not valid UTF-8: {source}")]
    CaseUtf8 {
        #[source]
        source: Utf8Error,
    },
    #[error("HTTP case fixture is invalid: {source}")]
    HttpCaseFixture {
        #[source]
        source: FixtureError,
    },
    #[error("HTTP request failed: {0}")]
    HttpRequest(#[source] reqwest::Error),
    #[error("{0}")]
    BrowserFlow(#[source] BrowserFlowError),
    #[error("the SAML IdP metadata for the case environment is unavailable: {0}")]
    SamlIdpMetadata(#[source] SamlIdpError),
    #[error("HTTP I/O failed: {0}")]
    HttpIo(#[source] io::Error),
    #[error("HTTP response exceeded 16 MiB")]
    HttpTooLarge,
    #[error("response body is not valid UTF-8: {0}")]
    HttpText(#[source] Utf8Error),
    #[error("response body event is not valid JSON: {0}")]
    HttpBody(#[source] serde_json::Error),
    #[error(transparent)]
    Multipart(MultipartError),
    #[error("mock provider failed: {0}")]
    MockIo(#[source] io::Error),
    #[error("mock provider thread panicked")]
    MockJoin,
    #[error("cannot open gateway log {path}: {source}")]
    ProcessLog {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot start gateway: {0}")]
    ProcessSpawn(#[source] io::Error),
    #[error("cannot synchronize LiteLLM environment: {0}")]
    ProcessSync(#[source] io::Error),
    #[error("gateway exited before readiness: {status}; the end of its log:\n{log}")]
    ProcessExited { status: ExitStatus, log: String },
    #[error("gateway did not become ready within 120 seconds")]
    ProcessTimeout,
    #[error("gateway request failed while waiting for readiness: {source}")]
    ProcessReady {
        #[source]
        source: Box<Self>,
    },
    #[error("cannot stop gateway: {0}")]
    ProcessStop(#[source] io::Error),
    #[error("gateway did not return a response for case {0}")]
    MissingCapture(usize),
    #[error("cannot write progress: {0}")]
    Output(#[source] io::Error),
    #[error("filesystem error at {path}: {source}")]
    Filesystem {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("cannot serialize artifact: {0}")]
    Json(#[source] serde_json::Error),
    #[error("system clock error: {0}")]
    Clock(#[source] SystemTimeError),
    #[error("probe message exceeds the 1 MiB limit")]
    ProbeTooLarge,
    #[error("probe message is malformed: {0}")]
    ProbeMalformed(#[source] serde_json::Error),
    #[error("random sample {0} is not below 2^53")]
    ProbeSample(u64),
    #[error("cannot start probe: {0}")]
    ProbeSpawn(#[source] io::Error),
    #[error("probe was started without piped standard streams")]
    ProbePipe,
    #[error("probe I/O failed: {0}")]
    ProbeIo(#[source] io::Error),
    #[error("probe did not finish within {0:?}")]
    ProbeTimeout(Duration),
    #[error("probe exited with {status}")]
    ProbeExited { status: ExitStatus, stderr: Vec<u8> },
    #[error("cannot start the component probe runtime: {0}")]
    ProbeRuntime(#[source] io::Error),
    #[error("cannot find the running probe's own path: {0}")]
    ProbeExecutable(#[source] io::Error),
    #[error("betterlite-router-probe is missing next to {directory}")]
    ProbeBinary { directory: PathBuf },
    #[error("building betterlite-router-probe exited with {status}")]
    ProbeBuild { status: ExitStatus, stderr: Vec<u8> },
    #[error("helper input is invalid: {message}")]
    HelperInput { message: String },
    #[error("database fixture failed: {0}")]
    DatabaseFixture(#[source] FixtureError),
    #[error("cases declare different database fixtures: {cases:?}")]
    DatabaseFixturesDiffer { cases: Vec<String> },
    #[error("database fixture cleanup failed: {0}")]
    DatabaseCleanup(#[source] FixtureError),
    #[error("oracle operation failed and fixture cleanup failed: {operation}; {cleanup}")]
    OperationCleanup {
        #[source]
        operation: Box<Self>,
        cleanup: FixtureError,
    },
    #[error("cannot parse generated gateway config: {0}")]
    GeneratedConfig(#[source] Box<serde_saphyr::Error>),
    #[error("cannot serialize generated gateway config: {0}")]
    GeneratedConfigSerialize(#[source] serde_saphyr::SerializeError),
    #[error("gateway config already sets general_settings.database_url")]
    DatabaseUrlConflict,
    #[error("gateway config already sets general_settings.disable_prisma_schema_update")]
    DisableSchemaUpdateConflict,
    #[error("scenario is {bytes} bytes, past the 16 MiB limit")]
    ScenarioTooLarge { bytes: usize },
    #[error("cannot parse scenario: {0}")]
    ScenarioParse(#[source] serde_json::Error),
    #[error("invalid scenario: {message}")]
    ScenarioInvalid { message: String },
    #[error("scenario join has no concurrent step to join")]
    ScenarioJoinMissing,
    #[error("scenario join did not hear back from every concurrent request: {0}")]
    ScenarioJoinFailed(#[source] RecvError),
    #[error(
        "scenario needs at least {requests} upstream answers, one per request, but only {upstream} are scripted"
    )]
    ScenarioUpstreamShort { requests: usize, upstream: usize },
    #[error("invalid scenario {path}: {source}")]
    HttpScenarioCase {
        path: PathBuf,
        #[source]
        source: Box<http_scenarios::error::ScenarioError>,
    },
    #[error(transparent)]
    HttpScenario(Box<http_scenarios::error::ScenarioError>),
    #[error(transparent)]
    HelperRun(#[from] HelperRunError),
}

impl From<http_scenarios::error::ScenarioError> for OracleError {
    fn from(source: http_scenarios::error::ScenarioError) -> Self {
        Self::HttpScenario(Box::new(source))
    }
}

pub fn run() -> Result<ExitCode, OracleError> {
    let arguments = <cli::Arguments as clap::Parser>::try_parse()?;
    let options = arguments.options;
    let cases = case::load_cases(&options.paths)?;
    if let Some(operation) = arguments.operation {
        return runner::run_cases(&options, cli::helper_cases_calling(cases, &operation)?);
    }
    let sdk_cases = case::load_sdk_http_cases(&options.paths)?;
    let probe_cases = case::load_probe_cases(&options.paths)?;
    let scenario_limits = http_scenarios::model::Limits::default();
    let http_scenarios = case::load_http_scenario_cases(&options.paths, &scenario_limits)?;
    let mut different = runner::sdk_http::run_cases(&options, &sdk_cases)?.contains(&true);
    different |= routing_component_oracle::run_cases(&options, &probe_cases)?.contains(&true);
    different |= runner::http_scenarios::run_cases(&options, &http_scenarios)?;
    if cases.is_empty() {
        return Ok(runner::exit_status(different));
    }
    let status = runner::run_cases(&options, cases)?;
    Ok(if different {
        runner::exit_status(true)
    } else {
        status
    })
}
