use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::case::UpstreamAnswer;
use betterlite_oracle_runner::mock::{MockProvider, ProviderRequest};
use betterlite_oracle_runner::routing_mock_scripts::MockScript;
use betterlite_postgres_fixture::connection::RandomDatabaseName;
use betterlite_postgres_fixture::error::FixtureError;
use betterlite_postgres_fixture::seed::DatabaseFixture;
use betterlite_redis_fixture::server::RedisFixture;
use redis::{Client as RedisClient, Connection, cmd};
use reqwest::blocking::Client;
use secrecy::{ExposeSecret as _, SecretString};
use tempfile::{TempDir, tempdir};
use tokio::runtime::Builder;

use crate::case::Request;
use crate::cli::Options;
use crate::gateway::{self, GatewayInput};
use crate::http::{self, Response};
use crate::insights_http::pair::GATEWAY_BINARY;
use crate::model_insights_http::dataset::query;
use crate::process::Gateway;
use crate::runner::DatabaseEnvironment;
use crate::runner::config::database_document;
use crate::runner::fixtures::{FixtureGuard, provision_pair};

const SEED: &str = include_str!("../../../fixtures/budget-lifecycle/seed.yaml");
const REDIS: &str = "{{redis}}";
const SEEDED_TTL_SECONDS: u64 = 3600;

// one boot: the config, each peer's own mock answers, and the pinned columns and Redis keys both peers get before they start
pub(super) struct Setup<'input> {
    pub(super) config: &'input str,
    pub(super) answers: &'input str,
    pub(super) columns: &'input [&'input str],
    pub(super) counters: &'input [(&'input str, &'input str)],
}

// fields drop in this order, so the gateway stops before its provider, its Redis and its folder go
pub(super) struct Peer {
    pub(super) gateway: Gateway,
    pub(super) provider: MockProvider,
    pub(super) redis: Option<RedisFixture>,
    pub(super) database: SecretString,
    pub(super) _folder: TempDir,
}

// the last field of BudgetPeers and the first local of its start, so it drops after both gateways stopped
pub(super) struct Databases(Option<FixtureGuard>);

// fields drop in this order, so a failed assertion still stops both gateways before the databases go
pub(super) struct BudgetPeers {
    pub(super) litellm: Peer,
    pub(super) betterlite: Peer,
    pub(super) client: Client,
    pub(super) databases: Databases,
}

impl Drop for Databases {
    fn drop(&mut self) {
        // close() already took the guard on the passing path, so this runs only behind a failed assertion
        if let Some(guard) = self.0.take() {
            let _closed = guard.close();
        }
    }
}

// one connection per call keeps every read and write independent of the gateways' own clients
fn connect(server: &RedisFixture) -> Connection {
    let socket: &str = server.as_ref();
    RedisClient::open(socket).unwrap().get_connection().unwrap()
}

// the seeded keys get an hour to live, longer than any test, the way a foreign lease would hold
fn start_redis(counters: &[(&str, &str)]) -> RedisFixture {
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let server = runtime.block_on(RedisFixture::start()).unwrap();
    let mut connection = connect(&server);
    for (key, value) in counters {
        cmd("SET")
            .arg(*key)
            .arg(*value)
            .arg("EX")
            .arg(SEEDED_TTL_SECONDS)
            .query::<()>(&mut connection)
            .unwrap();
    }
    server
}

fn write_config(
    setup: &Setup<'_>,
    provider: &MockProvider,
    redis: Option<&RedisFixture>,
    database: &SecretString,
    folder: &Path,
) -> PathBuf {
    let mut text = setup.config.replace("{{upstream}}", &provider.base_url);
    if let Some(server) = redis {
        let socket: &str = server.as_ref();
        // redis-py opens a socket only from a unix:// URL, and the Rust client reads that form too
        text = text.replace(REDIS, &socket.replace("redis+unix://", "unix://"));
    }
    let config = folder.join("config.yaml");
    fs::write(
        &config,
        database_document(&text, database.expose_secret()).unwrap(),
    )
    .unwrap();
    config
}

impl Peer {
    fn start(
        setup: &Setup<'_>,
        answers: &[UpstreamAnswer],
        database: SecretString,
        first: bool,
    ) -> Self {
        for statement in setup.columns {
            query(&database, statement).unwrap();
        }
        let provider = MockProvider::start(MockScript::try_from(answers).unwrap()).unwrap();
        let redis = setup
            .config
            .contains(REDIS)
            .then(|| start_redis(setup.counters));
        let folder = tempdir().unwrap();
        let config = write_config(setup, &provider, redis.as_ref(), &database, folder.path());
        let options = Options {
            self_check: false,
            paths: Vec::new(),
        };
        // GatewayInput's Drop cleans a staged dashboard fixture, so the input ends with this statement and the folder can move
        let gateway = gateway::start(
            &GatewayInput {
                options: &options,
                group_dir: folder.path(),
                config_path: &config,
                case_env: &BTreeMap::new(),
            },
            first,
        )
        .unwrap();
        Self {
            gateway,
            provider,
            redis,
            database,
            _folder: folder,
        }
    }

    pub(super) fn provider_requests(&self) -> Vec<ProviderRequest> {
        let recording = self.provider.recording.lock().unwrap();
        recording
            .trace
            .iter()
            .map(|call| call.request.clone())
            .collect()
    }

    // a GET reads the counter without touching its value or its expiry
    pub(super) fn counter(&self, key: &str) -> Option<String> {
        let server = self.redis.as_ref()?;
        cmd("GET")
            .arg(key)
            .query::<Option<String>>(&mut connect(server))
            .unwrap()
    }
}

impl BudgetPeers {
    // edited test shards run this package without building the gateway binary; booted-tests builds it
    pub(super) fn start(setup: &Setup<'_>) -> Option<Self> {
        Path::new(GATEWAY_BINARY)
            .exists()
            .then(|| Self::boot(setup))
    }

    fn boot(setup: &Setup<'_>) -> Self {
        let environment =
            <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")])
                .unwrap();
        let fixture: DatabaseFixture = serde_saphyr::from_str(SEED).unwrap();
        let guard = provision_pair(
            environment.postgres_test_url.as_ref(),
            &fixture,
            &mut RandomDatabaseName,
        )
        .unwrap();
        let (first, second) = guard.databases.as_ref().unwrap();
        let urls = (first.options.url.clone(), second.options.url.clone());
        let databases = Databases(Some(guard));
        let answers: Vec<UpstreamAnswer> = serde_saphyr::from_str(setup.answers).unwrap();
        let litellm = Peer::start(setup, &answers, urls.0, true);
        let betterlite = Peer::start(setup, &answers, urls.1, false);
        Self {
            litellm,
            betterlite,
            client: http::client().unwrap(),
            databases,
        }
    }

    pub(super) fn send(&self, request: &Request) -> [Response; 2] {
        [&self.litellm, &self.betterlite]
            .map(|peer| http::send(&self.client, &peer.gateway.base_url, request).unwrap())
    }

    // a test-owned key, such as a foreign lease, leaves both Redis servers at once
    pub(super) fn delete(&self, key: &str) {
        for peer in [&self.litellm, &self.betterlite] {
            if let Some(server) = &peer.redis {
                cmd("DEL")
                    .arg(key)
                    .query::<()>(&mut connect(server))
                    .unwrap();
            }
        }
    }

    // how many calls each peer's own mock provider answered so far
    pub(super) fn calls(&self) -> [usize; 2] {
        [&self.litellm, &self.betterlite].map(|peer| peer.provider_requests().len())
    }

    // the tail of both gateway logs, for a failure that has to show what each peer did
    pub(super) fn transcripts(&self) -> String {
        let mut text = String::new();
        for (label, peer) in [("litellm", &self.litellm), ("betterlite", &self.betterlite)] {
            let log = fs::read_to_string(&peer.gateway.log_path).unwrap_or_default();
            let skipped = log.lines().count().saturating_sub(40);
            writeln!(text, "--- the last lines of the {label} log ---").unwrap();
            for line in log.lines().skip(skipped) {
                writeln!(text, "{line}").unwrap();
            }
        }
        text
    }

    pub(super) fn close(self) -> Result<(), FixtureError> {
        let Self {
            litellm,
            betterlite,
            client,
            mut databases,
        } = self;
        drop((litellm, betterlite, client));
        databases.0.take().map_or(Ok(()), FixtureGuard::close)
    }
}
