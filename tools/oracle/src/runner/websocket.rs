#[path = "../helpers/server/b1125/fixtures/key.rs"]
mod key;
#[path = "../helpers/server/b1125/fixtures/live.rs"]
mod live;

use super::{
    DatabaseEnvironment,
    config::database_document,
    fixtures::{FixtureGuard, provision_pair},
    with_fixture_cleanup,
};
use betterlite_oracle_runner::{mock::MockProvider, routing_mock_scripts::MockScript};
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use futures_util::future::try_join;
use secrecy::ExposeSecret as _;
use std::fs;
use std::io::{self, Write as _};
use std::iter::once;
use std::mem;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::runtime::{Builder, Runtime};

use crate::gateway::{GatewayInput, start as start_gateway};
use crate::websocket_driver::{
    DriverError, TokioClock, TranscriptObservation, compare_transcript,
    gateway::{TokioTransport, exchange},
    provider::{ProviderHandle, ProviderObservation, start},
    service::{ServiceInput, ServiceTag},
};
use crate::websocket_oracle::{
    Direction, WebSocketBounds, WebSocketCase, output_matches, upstream_matches,
};
use crate::{OracleError, cli::Options, helpers, paths::safe_name};
use betterlite_oracle_runner::compare::compare_helper;
use betterlite_oracle_runner::helpers::{HelperCall, run_pair};

pub(super) fn run_cases(
    options: &Options,
    root: &Path,
    cases: &[WebSocketCase],
) -> Result<Vec<bool>, OracleError> {
    let mut outcomes = Vec::new();
    for case in cases {
        if let Some(service) = case.service {
            outcomes.push(run_service_case(options, case, service)?);
            continue;
        }
        let mut alias = case.clone();
        for path in once(&case.path).chain(&case.additional_paths) {
            alias.path.clone_from(path);
            outcomes.extend(run_gateway_case(options, root, &alias)?);
        }
    }
    Ok(outcomes)
}

fn run_service_case(
    options: &Options,
    case: &WebSocketCase,
    service: ServiceTag,
) -> Result<bool, OracleError> {
    let service_input = ServiceInput {
        service,
        input: case.input.clone(),
    };
    let call = HelperCall {
        operation: "websocket_oracle".to_owned(),
        input: serde_json::to_value(service_input.to_wire()).map_err(OracleError::Json)?,
    };
    let (left, right) = run_pair(&helpers::GROUPS, &call, &case.env, options.self_check)?;
    let fixture = output_matches(case, &left).and_then(|()| output_matches(case, &right));
    let pair = compare_helper(&left, &right, &[]).map(|difference| difference.pointer);
    let Some(pointer) = fixture.err().or(pair) else {
        writeln!(io::stdout().lock(), "PASS {}", case.name).map_err(OracleError::Output)?;
        return Ok(false);
    };
    writeln!(io::stderr().lock(), "FAIL {}: {pointer}", case.name).map_err(OracleError::Output)?;
    Ok(true)
}

fn prepare_gateway_group(
    root: &Path,
    case: &WebSocketCase,
) -> Result<(PathBuf, Runtime), OracleError> {
    let group = root.join("websocket").join(safe_name(&case.name));
    let to_error = |source| OracleError::Filesystem {
        path: group.clone(),
        source,
    };
    fs::create_dir_all(&group).map_err(to_error)?;
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(to_error)?;
    Ok((group, runtime))
}

fn run_gateway_case(
    options: &Options,
    root: &Path,
    case: &WebSocketCase,
) -> Result<[bool; 2], OracleError> {
    let mut paths = once(&case.path).chain(&case.followup_path);
    if paths.any(|path| !path.starts_with('/')) {
        return Err(scenario_invalid(case, "expected absolute route"));
    }
    let (group, runtime) = prepare_gateway_group(root, case)?;
    let fixtures = if let Some(seed) = &case.database {
        let env = <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")])?;
        let url = env.postgres_test_url.as_ref();
        provision_pair(url, seed, &mut RandomDatabaseName)?
    } else {
        FixtureGuard { databases: None }
    };
    let pair = fixtures.databases.as_ref();
    let launch = |side| attempt(options, &group, case, &runtime, side);
    let result = launch((true, pair.map(|db| &db.0))).and_then(|left| {
        let right = launch((false, pair.map(|db| &db.1)))?;
        Ok([left, right])
    });
    with_fixture_cleanup(fixtures, result)
}

fn scenario_invalid(case: &WebSocketCase, detail: &str) -> OracleError {
    OracleError::ScenarioInvalid {
        message: format!("{}: {detail}", case.name),
    }
}

struct Providers {
    first: ProviderHandle,
    next: Option<ProviderHandle>,
    http: MockProvider,
    script: WebSocketCase,
}

impl Providers {
    async fn prepare(case: &WebSocketCase, bounds: &WebSocketBounds) -> Result<Self, OracleError> {
        let mut script = case.clone();
        script.config = case
            .config
            .replace("__HTTPS_PROVIDER__", "__LIVE_PROVIDER__");
        // Both frame lists have gone through B901's byte and count checks.
        if !script.input.frames.is_empty() {
            script.frames = mem::take(&mut script.input.frames);
        }
        let open = || start(script.clone(), bounds.limits, bounds.settings, &TokioClock);
        let first = open().await?;
        let next = if case.followup_path.is_some() {
            Some(open().await?)
        } else {
            None
        };
        if let Some(text) = script.expected_upstream_first_text.take() {
            let mut frames = script.frames.iter_mut();
            let first_frame = frames
                .find(|frame| frame.direction == Direction::ClientToProvider)
                .ok_or_else(|| scenario_invalid(case, "upstream text needs a client frame"))?;
            first_frame.text = Some(text);
        }
        let http = MockProvider::start(MockScript::try_from(case.http.as_slice())?)?;
        Ok(Self {
            first,
            next,
            http,
            script,
        })
    }
}

fn config_path(
    root: &Path,
    providers: &Providers,
    base: &str,
    db: Option<&PostgresFixture>,
) -> Result<PathBuf, OracleError> {
    let case = &providers.script;
    let template = if case.config.is_empty() {
        include_str!("../../fixtures/websocket-oracle/default.yaml")
    } else {
        &case.config
    };
    let plain = format!("http://{}", providers.first.address);
    let mut config = template
        .replace("__WEBSOCKET_PROVIDER__", &plain)
        .replace("__HTTP_PROVIDER__", &plain)
        .replace("__LIVE_PROVIDER__", base)
        .replace("{{upstream}}", &providers.http.base_url);
    if let Some(next) = &providers.next {
        config = config.replace("__NEXT_PROVIDER__", &format!("http://{}", next.address));
    }
    if let Some(database) = db {
        config = database_document(&config, database.options.url.expose_secret())?;
    }
    let path = root.join("config.yaml");
    fs::write(&path, config).map_err(|source| OracleError::Filesystem {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

fn attempt(
    options: &Options,
    root: &Path,
    case: &WebSocketCase,
    runtime: &Runtime,
    side: (bool, Option<&PostgresFixture>),
) -> Result<bool, OracleError> {
    let (first, db) = side;
    writeln!(io::stdout().lock(), "WebSocket {}", case.name).map_err(OracleError::Output)?;
    if let Some(limit) = case.max_parallel_requests {
        let fixture =
            db.ok_or_else(|| scenario_invalid(case, "parallel limit needs a key fixture"))?;
        let duration = Duration::from_secs(case.execution_seconds);
        runtime
            .block_on(key::apply_limits(&fixture.options.config, limit, duration))
            .map_err(OracleError::DatabaseFixture)?;
    }
    let bounds = WebSocketBounds::default();
    let providers = runtime.block_on(Providers::prepare(case, &bounds))?;
    let (base, front) = runtime.block_on(live::bind(&providers.script, providers.first.address))?;
    let path = config_path(root, &providers, &base, db)?;
    let input = GatewayInput {
        options,
        group_dir: root,
        config_path: &path,
        case_env: &case.env,
    };
    let mut gateway = start_gateway(&input, first)?;
    let session = sessions(case, providers, &gateway.base_url, &bounds);
    let result = runtime.block_on(try_join(session, live::serve(front)));
    let stopped = gateway.stop();
    let (different, ()) = result?;
    stopped?;
    Ok(different)
}

async fn sessions(
    case: &WebSocketCase,
    providers: Providers,
    base: &str,
    bounds: &WebSocketBounds,
) -> Result<bool, OracleError> {
    let mut session = case.clone();
    let mut different = false;
    let paths = once(&case.path).chain(&case.followup_path);
    let listeners = once(providers.first).chain(providers.next);
    for (path, listener) in paths.zip(listeners) {
        session.path.clone_from(path);
        let (observed, upstream) = capture(&session, listener, base, bounds).await?;
        compare_transcript(&session, &observed)
            .map_err(|pointer| scenario_invalid(&session, &pointer))?;
        if let Some(Err(pointer)) =
            upstream.map(|record| upstream_matches(&providers.script, &record))
        {
            writeln!(io::stderr().lock(), "FAIL {}: {pointer}", case.name)
                .map_err(OracleError::Output)?;
            different = true;
        }
    }
    if providers.http.finish()?.len() != case.http.len() {
        return Err(scenario_invalid(case, "HTTP fixture count differs"));
    }
    Ok(different)
}

async fn capture(
    case: &WebSocketCase,
    provider: ProviderHandle,
    base: &str,
    bounds: &WebSocketBounds,
) -> Result<(TranscriptObservation, Option<ProviderObservation>), DriverError> {
    let observed = match exchange(base, case, bounds, &TokioClock, &TokioTransport).await {
        Ok(observation) => observation,
        Err(error) => {
            provider.cancel().await?;
            return Err(error);
        }
    };
    let upstream = if observed.handshake.status == 101 && !case.no_upstream {
        Some(
            provider
                .finish(Duration::from_secs(case.execution_seconds))
                .await?,
        )
    } else {
        let connections = provider.cancel().await?;
        if connections != 0 {
            return Err(DriverError::Transport(
                "unexpected upstream connection".to_owned(),
            ));
        }
        None
    };
    Ok((observed, upstream))
}
