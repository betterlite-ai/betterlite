use betterlite_postgres_fixture::connection::{DatabaseNameGenerator, RandomDatabaseName};
use reqwest::blocking::Client;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::iter::repeat_n;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

pub(crate) use self::compare_cases::compare_group;
use super::gateway::{GatewayInput, start as start_gateway};
use crate::OracleError;
use crate::case::{Case, LoadedCase};
use crate::cli::Options;
use crate::helpers;
use crate::http;
use crate::http::Response;
use crate::http::browser_flow;
use crate::paths::artifact_root;
use crate::process::Gateway;
use crate::routing_scenarios;
use betterlite_oracle_runner::helpers::{HelperRun, run_helper_cases};
use betterlite_oracle_runner::mock::{MockProvider, ProviderRequest};
use betterlite_oracle_runner::routing_mock_scripts::{MockScript, ScriptSpec, ScriptedReply, Wait};

pub(crate) mod browser_flow_group;
pub(crate) mod compare_cases;
pub(crate) mod config;
mod files;
pub(crate) mod fixtures;
pub(crate) mod http_scenarios;
pub(crate) mod native_feature_eligibility;
mod scenario;
pub(crate) mod sdk_http;
mod websocket;

#[derive(Debug, clap::Parser)]
pub(crate) struct DatabaseEnvironment {
    #[arg(long, hide = true, env = "POSTGRES_TEST_URL")]
    pub(crate) postgres_test_url: Option<SecretString>,
}

pub(crate) fn run_cases(
    options: &Options,
    cases: Vec<LoadedCase>,
) -> Result<ExitCode, OracleError> {
    if cases.is_empty() {
        return Err(OracleError::MissingCapture(0));
    }
    let mut groups = BTreeMap::<String, Vec<Case>>::new();
    let mut scenarios = Vec::new();
    let mut websocket_cases = Vec::new();
    let mut helper_cases = Vec::new();
    for loaded_case in cases {
        match loaded_case {
            LoadedCase::Http(http_case) => {
                let key = group_key(&http_case);
                groups.entry(key).or_default().push(http_case);
            }
            LoadedCase::Scenario(scenario_case) => scenarios.push(scenario_case),
            LoadedCase::Helper(helper_case) => helper_cases.push(helper_case),
            LoadedCase::WebSocket(websocket_case) => websocket_cases.push(*websocket_case),
        }
    }
    let helper_outcome = run_helper_cases(&helpers::GROUPS, &helper_cases, options.self_check)?;
    let root = artifact_root()?;
    let mut outcomes = Vec::new();
    for (_, group) in groups {
        outcomes.extend(run_group(options, &root, &group)?);
    }
    // Each scenario is its own gateway pair, never batched with other scenarios or Http cases.
    for scenario_case in &scenarios {
        outcomes.push(scenario::run_scenario_case(options, &root, scenario_case)?);
    }
    outcomes.extend(websocket::run_cases(options, &root, &websocket_cases)?);
    if matches!(helper_outcome, HelperRun::Difference) {
        return Ok(exit_status(true));
    }
    Ok(exit_status(outcomes.contains(&true)))
}

pub(crate) fn exit_status(different: bool) -> ExitCode {
    if different {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

// Two cases may share one boot only when their include and token files match too, since the first case writes them.
pub(crate) fn group_key(case: &Case) -> String {
    format!(
        "{}\n{:?}\n{}\n{:?}\n{:?}",
        case.config, case.env, case.native_feature_eligibility, case.config_files, case.files
    )
}

pub(crate) fn run_group(
    options: &Options,
    root: &Path,
    cases: &[Case],
) -> Result<Vec<bool>, OracleError> {
    let environment =
        <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")])?;
    run_group_with_url(
        options,
        root,
        cases,
        environment.postgres_test_url.as_ref(),
        &mut RandomDatabaseName,
    )
}

pub(crate) fn run_group_with_url<G>(
    options: &Options,
    root: &Path,
    cases: &[Case],
    configured_url: Option<&SecretString>,
    generator: &mut G,
) -> Result<Vec<bool>, OracleError>
where
    G: DatabaseNameGenerator,
{
    if cases.is_empty() {
        return Err(OracleError::MissingCapture(0));
    }
    let mock = MockProvider::start(MockScript::try_from(ScriptSpec {
        deadline_ms: routing_scenarios::MAX_DEADLINE_MS,
        replies: group_replies(cases),
    })?)?;
    let first_case = cases.first().ok_or(OracleError::MissingCapture(0))?;
    let fixtures = fixtures::provision_with_generator(cases, configured_url, generator)?;
    let operation_result = run_group_capture(GroupCaptureInput {
        options,
        root,
        cases,
        first_case,
        fixtures: &fixtures,
        mock,
    });
    with_fixture_cleanup(fixtures, operation_result)
}

// the cases of one group share the mock, so each case names its own barrier
pub(crate) fn group_replies(cases: &[Case]) -> Vec<ScriptedReply> {
    let mut replies = Vec::new();
    for case in cases {
        let barrier = Wait::Barrier {
            name: format!("{}-upstream-barrier", case.name),
        };
        let waits = repeat_n(barrier, case.upstream_barrier).collect();
        replies.extend(routing_scenarios::paired_replies(waits, &case.upstream));
    }
    replies
}

// Shared by both pipelines: provision a fixture, run once, then close it regardless of the outcome.
fn with_fixture_cleanup<T>(
    fixtures: fixtures::FixtureGuard,
    operation_result: Result<T, OracleError>,
) -> Result<T, OracleError> {
    let cleanup_result = fixtures.close();
    match (operation_result, cleanup_result) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(cleanup_error)) => Err(OracleError::DatabaseCleanup(cleanup_error)),
        (Err(error), Err(cleanup_error)) => Err(OracleError::OperationCleanup {
            operation: Box::new(error),
            cleanup: cleanup_error,
        }),
    }
}

struct GroupCaptureInput<'input> {
    options: &'input Options,
    root: &'input Path,
    cases: &'input [Case],
    first_case: &'input Case,
    fixtures: &'input fixtures::FixtureGuard,
    mock: MockProvider,
}

fn run_group_capture(input: GroupCaptureInput<'_>) -> Result<Vec<bool>, OracleError> {
    let GroupCaptureInput {
        options,
        root,
        cases,
        first_case,
        fixtures,
        mock,
    } = input;
    let (group_dir, first_config, second_config) =
        config::prepare_gateway_configs(root, first_case, fixtures, &mock.base_url)?;
    let gateway_files = files::write(&group_dir, first_case, &mock.base_url)?;
    let environments = native_feature_eligibility::gateway_environments(
        first_case,
        options.self_check,
        &mock.base_url,
        &gateway_files,
    )?;
    let first_input = GatewayInput {
        options,
        group_dir: &group_dir,
        config_path: &first_config,
        case_env: &environments.litellm,
    };
    let second_input = GatewayInput {
        options,
        group_dir: &group_dir,
        config_path: &second_config,
        case_env: &environments.betterlite,
    };
    let client = http::client()?;
    let captures = capture_gateways(
        &first_input,
        &second_input,
        &client,
        mock,
        |http_client, gateway| capture_gateway(http_client, gateway, cases),
    )?;
    let prepared_cases = comparison_cases(cases, options.self_check);
    compare_group(root, &prepared_cases, &captures)
}

pub(crate) fn comparison_cases(cases: &[Case], self_check: bool) -> Vec<Case> {
    let mut owned = Vec::with_capacity(cases.len());
    for case in cases {
        owned.push(case.with_self_check(self_check));
    }
    owned
}

// Shared by the Http and Scenario pipelines: start a gateway, capture against it, then the next.
fn capture_gateways<F>(
    first_input: &GatewayInput<'_>,
    second_input: &GatewayInput<'_>,
    client: &Client,
    mock: MockProvider,
    mut capture: F,
) -> Result<GroupCapture, OracleError>
where
    F: FnMut(&Client, Gateway) -> Result<Vec<Response>, OracleError>,
{
    let first = start_gateway(first_input, true)?;
    let first_log = first.log_path.clone();
    let first_results = capture(client, first)?;
    let first_trace = mock.finish_run()?;
    let second = start_gateway(second_input, false)?;
    let second_log = second.log_path.clone();
    let second_results = capture(client, second)?;
    let second_requests = mock
        .finish()?
        .into_iter()
        .map(|call| call.request)
        .collect();
    Ok(GroupCapture {
        first: first_results,
        second: second_results,
        first_log,
        second_log,
        first_requests: first_trace.into_iter().map(|call| call.request).collect(),
        second_requests,
    })
}

pub(crate) struct GroupCapture {
    pub(crate) first: Vec<Response>,
    pub(crate) second: Vec<Response>,
    pub(crate) first_log: PathBuf,
    pub(crate) second_log: PathBuf,
    pub(crate) first_requests: Vec<ProviderRequest>,
    pub(crate) second_requests: Vec<ProviderRequest>,
}

pub(crate) fn capture_gateway(
    client: &Client,
    mut gateway: Gateway,
    cases: &[Case],
) -> Result<Vec<Response>, OracleError> {
    let mut captures = Vec::new();
    for case in cases {
        if let Some(steps) = &case.steps {
            captures.extend(browser_flow::run_case_steps(
                client,
                &gateway.base_url,
                steps,
            )?);
        } else {
            captures.push(http::send(client, &gateway.base_url, &case.request)?);
        }
    }
    gateway.stop()?;
    Ok(captures)
}
