use std::fmt;
use std::str::FromStr as _;
use std::time::Duration;

use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Builder;
use tokio::task::JoinSet;
use tokio_postgres::{Config, config::SslMode};
use url::Url;
use uuid::Uuid;

use crate::error::FixtureError;
use crate::seed::{DatabaseFixture, FixtureSeed};

mod cleanup;
mod operations;
pub mod resource;
use resource::{Ownership, Resource};
pub mod provision;
use provision::{Contents, ProvisionTask, SchemaChoice};
mod template;
pub mod tls;
use cleanup::{combine_errors, drain_drivers, timed};
use operations::connect;

use tls::{TlsMode, query_value, tls_mode};

const OPERATION_TIMEOUT: Duration = Duration::from_secs(10);

pub trait DatabaseNameGenerator: Send {
    fn next_name(&mut self) -> String;
}

#[derive(Debug, Default)]
pub struct RandomDatabaseName;

impl DatabaseNameGenerator for RandomDatabaseName {
    fn next_name(&mut self) -> String {
        format!("betterlite_fixture_{}", Uuid::new_v4().simple())
    }
}

#[derive(Clone)]
pub struct ConnectionOptions {
    pub config: Config,
    pub url: SecretString,
    pub root_certificate: Option<String>,
    pub tls_mode: TlsMode,
}

impl fmt::Debug for ConnectionOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionOptions")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl ConnectionOptions {
    fn from_url(raw: &str) -> Result<Self, FixtureError> {
        let tls_mode = tls_mode(raw)?;
        let config_source = tls::normalized_config_source(raw, tls_mode);
        let mut config = Config::from_str(&config_source)
            .map_err(|source| FixtureError::InvalidConfiguredUrl { source })?;
        config.ssl_mode(match tls_mode {
            TlsMode::Disable => SslMode::Disable,
            TlsMode::Require | TlsMode::VerifyCa | TlsMode::VerifyFull => SslMode::Require,
        });
        Url::parse(raw).map_err(|source| FixtureError::InvalidUrl { source })?;
        Ok(Self {
            config,
            url: SecretString::from(raw.to_owned()),
            root_certificate: query_value(raw, "sslrootcert"),
            tls_mode,
        })
    }

    fn with_database(&self, database: &str) -> Result<Self, FixtureError> {
        let mut options = self.clone();
        options.config.dbname(database);
        let mut parsed = Url::parse(self.url.expose_secret())
            .map_err(|source| FixtureError::InvalidUrl { source })?;
        parsed.set_path(&format!("/{database}"));
        options.url = SecretString::from(parsed.to_string());
        Ok(options)
    }
}

pub fn configured_options(
    configured_url: Option<&SecretString>,
) -> Result<ConnectionOptions, FixtureError> {
    match configured_url {
        Some(url) if url.expose_secret().is_empty() => Err(FixtureError::EmptyConfiguredUrl),
        Some(url) => ConnectionOptions::from_url(url.expose_secret()),
        None => Err(FixtureError::MissingConfiguredUrl),
    }
}

#[derive(Debug)]
pub struct PostgresFixture {
    pub options: ConnectionOptions,
    pub ownership: Ownership,
}

impl PostgresFixture {
    pub fn provision_pinned_sync<G>(
        configured_url: Option<&SecretString>,
        fixture: &DatabaseFixture,
        generator: &mut G,
    ) -> Result<Self, FixtureError>
    where
        G: DatabaseNameGenerator,
    {
        fixture.seed.validate()?;
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(FixtureError::Runtime)?;
        let _runtime_guard = runtime.enter();
        let mut task = Self::provision_with_contents(
            configured_url,
            Contents::Seed(Box::new(fixture.seed.clone()), SchemaChoice::Pinned),
            generator,
        );
        runtime.block_on(task.resolve())
    }

    pub fn provision_with_name_generator<G>(
        configured_url: Option<&SecretString>,
        seed: &FixtureSeed,
        generator: &mut G,
    ) -> ProvisionTask
    where
        G: DatabaseNameGenerator,
    {
        Self::provision_with_contents(
            configured_url,
            Contents::Seed(Box::new(seed.clone()), SchemaChoice::FromSeed),
            generator,
        )
    }

    // a database copied from a template built once per server from these statements, so a schema is never installed per test
    pub fn provision_with_statements(
        configured_url: Option<&SecretString>,
        statements: Vec<String>,
    ) -> ProvisionTask {
        Self::provision_with_contents(
            configured_url,
            Contents::Statements(statements),
            &mut RandomDatabaseName,
        )
    }

    fn provision_with_contents<G>(
        configured_url: Option<&SecretString>,
        contents: Contents,
        generator: &mut G,
    ) -> ProvisionTask
    where
        G: DatabaseNameGenerator,
    {
        let mut tasks = JoinSet::new();
        tasks.spawn(provision::provision_inner(
            configured_url.cloned(),
            contents,
            Resource(generator.next_name()),
        ));
        ProvisionTask { tasks }
    }

    pub fn close(self) -> Result<(), FixtureError> {
        let runtime = Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(FixtureError::Runtime)?;
        runtime.block_on(self.close_async())
    }

    pub async fn close_async(self) -> Result<(), FixtureError> {
        let mut drivers = JoinSet::new();
        let client = connect(&self.ownership.admin, &mut drivers).await?;
        let statement = self.ownership.resource.drop_statement();
        let dropped = timed("drop resource", client.batch_execute(&statement))
            .await
            .and_then(|result| result.map_err(FixtureError::Database));
        drop(client);
        combine_errors(dropped, drain_drivers(&mut drivers).await)
    }
}

pub(crate) fn quote_identifier(value: &str) -> String {
    let escaped = value.replace('"', "\"\"");
    format!("\"{escaped}\"")
}
