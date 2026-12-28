#[path = "../helpers/server/b1125/fixtures/key.rs"]
mod key;
#[path = "../helpers/server/b1125/fixtures/providers.rs"]
mod providers;

use self::providers::Providers;
use super::{
    DatabaseEnvironment,
    fixtures::{FixtureGuard, provision_pair},
    with_fixture_cleanup,
};
use betterlite_oracle_runner::{mock::MockProvider, routing_mock_scripts::MockScript};
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use std::fs;
use std::io::{self, Write as _};
use std::iter::once;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use rcgen::generate_simple_self_signed;
use rustls::ServerConfig;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime::{Builder, Runtime};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;

use crate::gateway::{GatewayInput, start as start_gateway};
use crate::websocket_driver::{
    DriverError, TokioClock, TranscriptObservation, compare_transcript,
    gateway::{TokioTransport, exchange},
    provider::{ProviderHandle, ProviderObservation},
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

// LiteLLM's websockets refuses a ws:// URI beside its realtime SSL context, so its cases reach the provider through TLS
async fn tls_front(
    provider: SocketAddr,
    tasks: &mut JoinSet<()>,
) -> Result<SocketAddr, DriverError> {
    let identity =
        generate_simple_self_signed(vec![String::from("127.0.0.1")]).map_err(io::Error::other)?;
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .map_err(io::Error::other)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let address = listener.local_addr()?;
    tasks.spawn(accept_tls(
        listener,
        TlsAcceptor::from(Arc::new(config)),
        provider,
    ));
    Ok(address)
}

// a case's gateway opens one upstream at a time, so the front serves its connections in turn
async fn accept_tls(listener: TcpListener, acceptor: TlsAcceptor, provider: SocketAddr) {
    while let Ok((socket, _peer)) = listener.accept().await {
        let Ok(mut client) = acceptor.accept(socket).await else {
            continue;
        };
        let Ok(mut upstream) = TcpStream::connect(provider).await else {
            continue;
        };
        drop(copy_bidirectional(&mut client, &mut upstream).await);
    }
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
    let mut front = JoinSet::new();
    let secure = runtime.block_on(tls_front(providers.first.address, &mut front))?;
    let http = MockProvider::start(MockScript::try_from(case.http.as_slice())?)?;
    let path = providers.config_path(root, secure, &http.base_url, db)?;
    let input = GatewayInput {
        options,
        group_dir: root,
        config_path: &path,
        case_env: &case.env,
    };
    let mut gateway = start_gateway(&input, first)?;
    let session = sessions(case, providers, &gateway.base_url, &bounds);
    let result = runtime.block_on(session);
    let stopped = gateway.stop();
    let different = result?;
    stopped?;
    if http.finish()?.len() != case.http.len() {
        return Err(scenario_invalid(case, "HTTP fixture count differs"));
    }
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
        different |= compare_provider(&providers.script, upstream)?;
    }
    Ok(different)
}

fn compare_provider(
    case: &WebSocketCase,
    upstream: Option<ProviderObservation>,
) -> Result<bool, OracleError> {
    let Some(record) = upstream else {
        return Ok(false);
    };
    let mut expected = case.clone();
    if let Some(text) = expected.expected_upstream_first_text.take() {
        let first = expected
            .frames
            .iter_mut()
            .find(|frame| frame.direction == Direction::ClientToProvider)
            .ok_or_else(|| {
                scenario_invalid(case, "expected upstream text without a client frame")
            })?;
        first.text = Some(text);
    }
    let Err(pointer) = upstream_matches(&expected, &record) else {
        return Ok(false);
    };
    writeln!(io::stderr().lock(), "FAIL {}: {pointer}", case.name).map_err(OracleError::Output)?;
    Ok(true)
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
