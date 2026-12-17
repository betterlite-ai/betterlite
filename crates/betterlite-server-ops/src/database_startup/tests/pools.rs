use std::convert::Infallible;
use std::fs;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use betterlite_config::sections::database_startup::startup::StartupSettings;
use betterlite_db::database_refresh::handle::PoolHandle as _;
use betterlite_db::database_refresh::native::NativePool;
use betterlite_db::database_refresh::native_recreate::NativePoolRecreate as _;
use betterlite_db::database_refresh_loop::minting::{TokenMinter, assemble_refresh_url};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_tokens::endpoint::{IAMEndpoint, parse_iam_endpoint_from_url};
use betterlite_db::database_tokens::expiry::TokenAuthKind;
use betterlite_postgres_fixture::connection::PostgresFixture;
use clap::Parser;
use secrecy::{ExposeSecret as _, SecretString};

use super::{capture_log, pinned};
use crate::database_startup::credentials::MintedCredentials;
use crate::database_startup::fixtures::ScriptedStartup;
use crate::database_startup::native::{NativeDatabase, PoolInputs, Running};
use crate::database_startup::refresh::{
    CredentialError, CredentialRefresh, PoolCredentials, PoolSide, ReaderOpening, RecreateFuture,
    RefreshFuture,
};
use crate::database_startup::serving::StartupError;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

async fn database() -> PostgresFixture {
    let configured = Environment::parse_from(["database-pool-tests"])
        .url
        .map(SecretString::from);
    PostgresFixture::provision_with_statements(configured.as_ref(), Vec::new())
        .resolve()
        .await
        .expect("a Postgres database fixture")
}

fn fixture_name(fixture: &PostgresFixture) -> String {
    fixture
        .options
        .config
        .get_dbname()
        .expect("the fixture names its database")
        .to_owned()
}

// the server answers this URL by refusing the login, as a replica that is down would
fn missing_database(url: &SecretString) -> SecretString {
    let mut parsed = url::Url::parse(url.expose_secret()).expect("the fixture URL parses");
    parsed.set_path("/betterlite_missing_database");
    SecretString::from(String::from(parsed))
}

async fn database_of(pool: &NativePool) -> String {
    let session = pool.session().await.expect("a serving session");
    let row = session
        .query_one("SELECT current_database()::text", &[])
        .await
        .expect("the session answers");
    drop(session);
    row.get(0)
}

// Each refresh records its side's label on start, stop and recreate in one shared order.
struct RecordedRefresh {
    label: String,
    events: Arc<Mutex<Vec<String>>>,
}

impl RecordedRefresh {
    fn record(&self, event: &str) {
        let line = format!("{event} {}", self.label);
        self.events.lock().expect("events").push(line);
    }
}

impl CredentialRefresh for RecordedRefresh {
    fn start(&self) {
        self.record("start");
    }

    fn stop(&self) -> RefreshFuture<'_> {
        self.record("stop");
        Box::pin(async { Ok(()) })
    }

    fn recreate(&self) -> RecreateFuture<'_> {
        self.record("recreate");
        Box::pin(async { Ok(()) })
    }
}

// The real credentials answer the reader URL; every refresh they would build is recorded with the URL it got.
struct RecordingCredentials {
    inner: Arc<dyn PoolCredentials>,
    events: Arc<Mutex<Vec<String>>>,
    opened: Mutex<Vec<(String, String)>>,
}

impl PoolCredentials for RecordingCredentials {
    fn reader_url(&self, configured: &SecretString) -> Result<ReaderOpening, CredentialError> {
        self.inner.reader_url(configured)
    }

    fn refresh(
        &self,
        _pool: Arc<NativePool>,
        url: SecretString,
        side: PoolSide,
    ) -> Arc<dyn CredentialRefresh> {
        let label = match side {
            PoolSide::Writer { log_prefix } => log_prefix.to_owned(),
            PoolSide::Reader { .. } => "[reader]".to_owned(),
        };
        let entry = (label.clone(), url.expose_secret().to_owned());
        self.opened.lock().expect("opened").push(entry);
        Arc::new(RecordedRefresh {
            label,
            events: Arc::clone(&self.events),
        })
    }
}

struct FixedMinter {
    token: &'static str,
}

impl TokenMinter for FixedMinter {
    type Error = Infallible;

    fn token(&self, _endpoint: &IAMEndpoint) -> Result<Option<SecretString>, Infallible> {
        Ok(Some(SecretString::from(self.token)))
    }
}

struct Started {
    running: Result<Running, StartupError>,
    credentials: Arc<RecordingCredentials>,
    availability: Arc<Availability>,
    log: String,
}

impl Started {
    fn events(&self) -> Vec<String> {
        self.credentials.events.lock().expect("events").clone()
    }

    fn opened(&self) -> Vec<(String, String)> {
        self.credentials.opened.lock().expect("opened").clone()
    }
}

async fn start_pools(
    writer: &SecretString,
    reader: Option<&SecretString>,
    inner: Arc<dyn PoolCredentials>,
) -> Started {
    let credentials = Arc::new(RecordingCredentials {
        inner,
        events: Arc::new(Mutex::new(Vec::new())),
        opened: Mutex::new(Vec::new()),
    });
    let shared: Arc<dyn PoolCredentials> = Arc::<RecordingCredentials>::clone(&credentials);
    let availability = Arc::new(Availability::default());
    let inputs = PoolInputs {
        credentials: Some(shared),
        reader_url: reader.cloned(),
        availability: Arc::clone(&availability),
    };
    let database = database_on(writer, inputs);
    let (log_file, guard) = capture_log();
    let running = database.start().await;
    drop(guard);
    Started {
        running,
        credentials,
        availability,
        log: fs::read_to_string(log_file.path()).unwrap(),
    }
}

fn plain() -> Arc<dyn PoolCredentials> {
    Arc::new(MintedCredentials::without_tokens())
}

fn opened(label: &str, url: &SecretString) -> (String, String) {
    (label.to_owned(), url.expose_secret().to_owned())
}

#[tokio::test]
async fn reader_pool_opens_and_refreshes_run_writer_then_reader() {
    let writer = database().await;
    let reader = database().await;
    let writer_url = writer.options.url.clone();
    let reader_url = reader.options.url.clone();
    let started = start_pools(&writer_url, Some(&reader_url), plain()).await;
    let running = started.running.as_ref().expect("both pools open");
    let pools = running.pool.as_ref().expect("the serving pools");
    let writer_pool = Arc::clone(&pools.writer);
    let reader_pool = Arc::clone(&pools.reader.as_ref().expect("the reader pool").pool);
    assert_eq!(database_of(&writer_pool).await, fixture_name(&writer));
    assert_eq!(database_of(&reader_pool).await, fixture_name(&reader));
    assert_eq!(started.events(), vec!["start [writer]", "start [reader]"]);
    assert_eq!(
        started.opened(),
        vec![
            opened("[writer]", &writer_url),
            opened("[reader]", &reader_url)
        ]
    );
    let events = Arc::clone(&started.credentials.events);
    started.running.expect("both pools open").shutdown().await;
    assert_eq!(
        *events.lock().expect("events"),
        vec![
            "start [writer]",
            "start [reader]",
            "stop [writer]",
            "stop [reader]"
        ]
    );
    assert!(!writer_pool.is_connected());
    assert!(!reader_pool.is_connected());
    writer.close_async().await.unwrap();
    reader.close_async().await.unwrap();
}

#[tokio::test]
async fn writer_alone_runs_one_unprefixed_refresh() {
    let writer = database().await;
    let writer_url = writer.options.url.clone();
    let alone = start_pools(&writer_url, None, plain()).await;
    assert_eq!(alone.opened(), vec![opened("", &writer_url)]);
    assert_eq!(alone.events(), vec!["start "]);
    let lone = alone.running.expect("the writer opens alone");
    let opened_reader = lone.pool.as_ref().map(|pools| pools.reader.is_none());
    assert_eq!(opened_reader, Some(true));
    lone.shutdown().await;
    writer.close_async().await.unwrap();
}

#[tokio::test]
async fn malformed_reader_url_falls_back_to_writer_only() {
    let writer = database().await;
    let writer_url = writer.options.url.clone();
    let malformed = SecretString::from("not a postgres url");
    let started = start_pools(&writer_url, Some(&malformed), plain()).await;
    assert_eq!(
        started
            .log
            .matches("Failed to initialize read replica Prisma client")
            .count(),
        1,
        "{}",
        started.log
    );
    assert_eq!(started.opened(), vec![opened("[writer]", &writer_url)]);
    let running = started
        .running
        .expect("a reader that cannot be built never fails start");
    let opened_reader = running.pool.as_ref().map(|pools| pools.reader.is_none());
    assert_eq!(opened_reader, Some(true));
    running.shutdown().await;
    writer.close_async().await.unwrap();
}

#[tokio::test]
async fn refused_reader_marks_the_reader_unavailable() {
    let writer = database().await;
    let writer_url = writer.options.url.clone();
    let refused = missing_database(&writer_url);
    let started = start_pools(&writer_url, Some(&refused), plain()).await;
    assert!(
        started.log.contains("Failed to connect to read replica DB"),
        "{}",
        started.log
    );
    assert!(
        started
            .availability
            .reader_unavailable
            .load(Ordering::SeqCst)
    );
    assert!(
        !started
            .availability
            .writer_unavailable
            .load(Ordering::SeqCst)
    );
    let running = started.running.expect("a refused reader never fails start");
    let opened_reader = running.pool.as_ref().map(|pools| pools.reader.is_some());
    assert_eq!(opened_reader, Some(true));
    running.shutdown().await;
    writer.close_async().await.unwrap();
}

#[tokio::test]
async fn refused_writer_with_a_reader_marks_the_writer_unavailable() {
    let reader = database().await;
    let reader_url = reader.options.url.clone();
    let refused = missing_database(&reader_url);
    let started = start_pools(&refused, Some(&reader_url), plain()).await;
    assert!(
        started
            .log
            .contains("Failed to connect to primary (writer) DB"),
        "{}",
        started.log
    );
    assert!(
        started
            .availability
            .writer_unavailable
            .load(Ordering::SeqCst)
    );
    assert!(
        !started
            .availability
            .reader_unavailable
            .load(Ordering::SeqCst)
    );
    let running = started
        .running
        .expect("a connected reader carries start past a refused writer");
    running.shutdown().await;

    let both = start_pools(&refused, Some(&refused), plain()).await;
    assert!(both.opened().is_empty());
    let Err(error) = both.running else {
        panic!("start fails when neither pool connects");
    };
    assert!(matches!(error, StartupError::Pool { .. }), "{error}");
    reader.close_async().await.unwrap();
}

#[tokio::test]
async fn token_reader_opens_on_a_pre_minted_url() {
    let writer = database().await;
    let reader = database().await;
    let writer_url = writer.options.url.clone();
    let raw = reader.options.url.expose_secret();
    let separator = if raw.contains('?') { '&' } else { '?' };
    let configured = SecretString::from(format!("{raw}{separator}connect_timeout=7"));
    let plain_credentials = MintedCredentials::without_tokens();
    let token_credentials = MintedCredentials {
        minter: Arc::new(FixedMinter {
            token: "minted-token",
        }),
        writer_token_auth: None,
        reader_token_auth: Some(TokenAuthKind::Rds),
        writer_endpoint: plain_credentials.writer_endpoint,
        clock: plain_credentials.clock,
    };
    let started = start_pools(&writer_url, Some(&configured), Arc::new(token_credentials)).await;
    let endpoint = parse_iam_endpoint_from_url(configured.expose_secret()).unwrap();
    let token = SecretString::from("minted-token");
    let minted = assemble_refresh_url(&endpoint, &token, Some(&configured)).unwrap();
    assert!(minted.expose_secret().contains(":minted-token@"));
    assert!(minted.expose_secret().contains("connect_timeout=7"));
    assert_ne!(minted.expose_secret(), configured.expose_secret());
    assert_eq!(
        started.opened(),
        vec![opened("[writer]", &writer_url), opened("[reader]", &minted)]
    );
    let running = started
        .running
        .expect("the writer opens whether the replica takes the token or not");
    let opened_reader = running.pool.as_ref().map(|pools| pools.reader.is_some());
    assert_eq!(opened_reader, Some(true));
    running.shutdown().await;
    writer.close_async().await.unwrap();
    reader.close_async().await.unwrap();
}

fn default_inputs(availability: &Arc<Availability>, reader: Option<&SecretString>) -> PoolInputs {
    PoolInputs {
        credentials: None,
        reader_url: reader.cloned(),
        availability: Arc::clone(availability),
    }
}

fn database_on(writer: &SecretString, inputs: PoolInputs) -> NativeDatabase<ScriptedStartup> {
    let settings = StartupSettings {
        database_url: Some(writer.clone()),
        ..pinned()
    };
    NativeDatabase::<ScriptedStartup>::with_startup(
        Arc::new(ScriptedStartup::new()),
        settings,
        inputs,
    )
}

#[tokio::test]
async fn default_credentials_recreate_each_pool_on_its_url() {
    let writer = database().await;
    let reader = database().await;
    let writer_url = writer.options.url.clone();
    let reader_url = reader.options.url.clone();
    let availability = Arc::new(Availability::default());
    let inputs = default_inputs(&availability, Some(&reader_url));
    let running = database_on(&writer_url, inputs)
        .start()
        .await
        .expect("both pools open");
    let pools = running.pool.as_ref().expect("the serving pools");
    let replica = pools.reader.as_ref().expect("the reader pool");
    replica
        .refresh
        .recreate()
        .await
        .expect("the reader reopens on its configured URL");
    assert_eq!(replica.pool.observe().generation, 1);
    assert_eq!(database_of(&replica.pool).await, fixture_name(&reader));
    let writer_pool = &pools.writer;
    let writer_refresh = running.refresh.as_ref().expect("the writer refresh");
    writer_refresh
        .recreate()
        .await
        .expect("the writer reopens on its configured URL");
    assert_eq!(writer_pool.observe().generation, 1);
    assert_eq!(database_of(writer_pool).await, fixture_name(&writer));
    running.shutdown().await;
    writer.close_async().await.unwrap();
    reader.close_async().await.unwrap();
}

#[tokio::test]
async fn reader_status_decides_a_refused_writer_without_a_reader() {
    let live = database().await;
    let refused = missing_database(&live.options.url);
    let availability = Arc::new(Availability::default());
    let alone = database_on(&refused, default_inputs(&availability, None))
        .start()
        .await;
    let Err(error) = alone else {
        panic!("a refused writer without a reader fails start");
    };
    assert!(matches!(error, StartupError::Pool { .. }), "{error}");
    let carried = database_on(&refused, default_inputs(&availability, None))
        .with_reader_status(true)
        .start()
        .await
        .expect("a connected lifecycle reader carries start past a refused writer");
    assert!(availability.writer_unavailable.load(Ordering::SeqCst));
    carried.shutdown().await;
    live.close_async().await.unwrap();
}
