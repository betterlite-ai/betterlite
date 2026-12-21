use std::fs;
use std::io::{self, Write as _};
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
        match case.service {
            Some(service) => outcomes.push(run_service_case(options, case, service)?),
            None => outcomes.extend(run_gateway_case(options, root, case)?),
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
    let (group, runtime) = prepare_gateway_group(root, case)?;
    let both_directions = [true, false];
    let mut outcomes = [false, false];
    for (slot, first) in outcomes.iter_mut().zip(both_directions) {
        *slot = attempt(options, &group, case, &runtime, first)?;
    }
    Ok(outcomes)
}

fn scenario_invalid(case: &WebSocketCase, detail: &str) -> OracleError {
    OracleError::ScenarioInvalid {
        message: format!("{}: {detail}", case.name),
    }
}

fn config_path(
    root: &Path,
    case: &WebSocketCase,
    provider: &ProviderHandle,
    secure: SocketAddr,
) -> Result<PathBuf, OracleError> {
    let template = if case.config.is_empty() {
        include_str!("../../fixtures/websocket-oracle/default.yaml")
    } else {
        &case.config
    };
    let websocket = template.replace(
        "__WEBSOCKET_PROVIDER__",
        &format!("ws://{}", provider.address),
    );
    let plain = websocket.replace("__HTTP_PROVIDER__", &format!("http://{}", provider.address));
    let config = plain.replace("__HTTPS_PROVIDER__", &format!("https://{secure}"));
    let path = root.join("config.yaml");
    fs::write(&path, config).map_err(|source| OracleError::Filesystem {
        path: path.clone(),
        source,
    })?;
    Ok(path)
}

// LiteLLM's websockets refuses a ws:// URI beside its realtime SSL context, so its cases reach the provider through TLS
async fn tls_front(
    provider: SocketAddr,
    tasks: &mut JoinSet<()>,
) -> Result<SocketAddr, DriverError> {
    let identity = generate_simple_self_signed(vec![String::from("127.0.0.1")])
        .map_err(|error| DriverError::Transport(error.to_string()))?;
    let key = PrivatePkcs8KeyDer::from(identity.signing_key.serialize_der());
    let config = ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![identity.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .map_err(|error| DriverError::Transport(error.to_string()))?;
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
    first: bool,
) -> Result<bool, OracleError> {
    let bounds = WebSocketBounds::default();
    let provider = runtime.block_on(start(
        case.clone(),
        bounds.limits,
        bounds.settings,
        &TokioClock,
    ))?;
    let mut front = JoinSet::new();
    let secure = runtime.block_on(tls_front(provider.address, &mut front))?;
    let path = config_path(root, case, &provider, secure)?;
    let input = GatewayInput {
        options,
        group_dir: root,
        config_path: &path,
        case_env: &case.env,
    };
    let mut gateway = start_gateway(&input, first)?;
    let result = runtime.block_on(capture(case, provider, &gateway.base_url, &bounds));
    let stopped = gateway.stop();
    let (observed, upstream) = result?;
    stopped?;
    compare_transcript(case, &observed).map_err(|pointer| scenario_invalid(case, &pointer))?;
    compare_provider(case, upstream)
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
