use std::borrow::Cow;
use std::env::temp_dir;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use secrecy::SecretString;

use self::redis::RedisServer;
use self::tls_front::{Mode, TlsFront};
use super::adapters::PostgresRepository;
use super::adapters::SystemClock;
use super::gateway::GatewayPeerFactory;
use crate::OracleError;
use crate::cli::Options;
use crate::http;
use crate::http_scenarios::error::ScenarioError;
use crate::http_scenarios::model::HttpScenario;
use crate::http_scenarios::run::{PeerFixture, ScenarioDependencies, Upstream, run};
use crate::paths::unique_id;
use crate::runner::DatabaseEnvironment;
use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::mock::MockProvider;
use betterlite_oracle_runner::routing_mock_scripts::MockScript;

#[path = "run/polling.rs"]
mod polling;
#[path = "run/redis.rs"]
pub(crate) mod redis;
#[path = "run/tests.rs"]
mod tests;
#[path = "run/tls_front.rs"]
pub(crate) mod tls_front;

struct ScenarioEnvironment {
    provider: Arc<MockProvider>,
    tls: TlsFront,
    group_dir: PathBuf,
    configured_url: Option<SecretString>,
    redis: RedisServer,
    _scratch: tempfile::TempDir,
}

impl ScenarioEnvironment {
    fn start(scenario: &HttpScenario) -> Result<Self, OracleError> {
        let environment =
            <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")])?;
        let answers = scenario
            .steps
            .iter()
            .flat_map(|step| step.upstream.iter().cloned())
            .collect::<Vec<UpstreamAnswer>>();
        let script = MockScript::try_from(answers.as_slice())?;
        let provider = Arc::new(MockProvider::start(script)?);
        let mode = if scenario
            .env
            .get("HTTPS_PROXY")
            .is_some_and(|url| url == "{{runway_proxy}}")
        {
            Mode::Runway
        } else {
            Mode::Direct
        };
        let tls = TlsFront::start(provider.address, mode)?;
        let redis = RedisServer::start()?;
        let scratch = tempfile::Builder::new()
            .prefix("oracle-scenario-")
            .tempdir()
            .map_err(|source| OracleError::Filesystem {
                path: temp_dir(),
                source,
            })?;
        let group_dir = scratch.path().to_path_buf();
        Ok(Self {
            provider,
            tls,
            group_dir,
            configured_url: environment.postgres_test_url,
            redis,
            _scratch: scratch,
        })
    }
}

pub(crate) fn run_fixture_case(
    options: &Options,
    root: &Path,
    scenario: &HttpScenario,
) -> Result<bool, OracleError> {
    let mut environment = ScenarioEnvironment::start(scenario)?;
    let active = child_scenario(scenario, &environment.tls);
    let mut factory = GatewayPeerFactory {
        options,
        provider: Arc::clone(&environment.provider),
        client: http::client()?,
        group_dir: environment.group_dir.clone(),
    };
    let (mut first_repository, mut second_repository) = repositories(&mut environment)?;
    let mut first_polling = environment.redis.polling();
    let mut second_polling = environment.redis.polling();
    let outcome = run(ScenarioDependencies {
        scenario: &active,
        clock: &SystemClock,
        factory: &mut factory,
        first: PeerFixture {
            repository: &mut first_repository,
            polling: &mut first_polling,
        },
        second: PeerFixture {
            repository: &mut second_repository,
            polling: &mut second_polling,
        },
        upstream: Upstream {
            http: &environment.provider.base_url,
            https: &environment.tls.base_url,
            ca_file: environment.tls.ca_path()?,
        },
        artifact_root: root,
    })?;
    let unsupported = environment.redis.unsupported();
    let tolerated = unsupported
        .as_deref()
        .is_some_and(|command| TOLERATED_CACHE_COMMANDS.contains(&command));
    if !tolerated {
        ensure_supported(&environment.redis)?;
    }
    Ok(outcome)
}

fn child_scenario<'input>(
    scenario: &'input HttpScenario,
    tls: &TlsFront,
) -> Cow<'input, HttpScenario> {
    if tls.mode == Mode::Direct {
        return Cow::Borrowed(scenario);
    }
    let mut active = scenario.clone();
    // Both children may inherit lower-case proxy settings from their parent.
    for key in ["HTTPS_PROXY", "https_proxy"] {
        active.env.insert(key.to_owned(), tls.base_url.clone());
    }
    let bypass = scenario
        .env
        .get("no_proxy")
        .or_else(|| scenario.env.get("NO_PROXY"))
        .map_or_else(
            || String::from("localhost,127.0.0.1"),
            |configured| format!("localhost,127.0.0.1,{configured}"),
        );
    for key in ["NO_PROXY", "no_proxy"] {
        active.env.insert(key.to_owned(), bypass.clone());
    }
    Cow::Owned(active)
}

// the peers' cache machinery sends these, and both peers handle the fixture's refusal
const TOLERATED_CACHE_COMMANDS: [&str; 6] =
    ["INFO", "MGET", "EVALSHA", "INCRBYFLOAT", "EXPIRE", "TTL"];

fn ensure_supported(redis: &RedisServer) -> Result<(), ScenarioError> {
    redis.unsupported().map_or_else(
        || Ok(()),
        |command| Err(ScenarioError::UnknownCommand { command }),
    )
}

fn repositories(
    environment: &mut ScenarioEnvironment,
) -> Result<(PostgresRepository, PostgresRepository), OracleError> {
    let redis_url = environment.redis.url();
    let first = PostgresRepository {
        configured_url: environment.configured_url.clone(),
        fixture: None,
        prefix: format!("oracle-scenario-first-{}", unique_id()?),
        redis_url: redis_url.clone(),
    };
    let second = PostgresRepository {
        configured_url: environment.configured_url.take(),
        fixture: None,
        prefix: format!("oracle-scenario-second-{}", unique_id()?),
        redis_url,
    };
    Ok((first, second))
}
