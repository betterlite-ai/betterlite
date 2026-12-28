use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use betterlite_oracle_runner::case::BodyKind;
use betterlite_postgres_fixture::connection::RandomDatabaseName;
use betterlite_postgres_fixture::seed::DatabaseFixture;
use reqwest::blocking::Client;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;
use tempfile::{TempDir, tempdir};

use super::dataset::{DATASET, HISTORY, prepare, query};
use super::error::ModelInsightsHttpError;
use crate::case::Request;
use crate::http::{self, Response};
use crate::insights_http::pair::{PeerInput, ProxyPair};
use crate::paths::artifact_root;
use crate::runner::DatabaseEnvironment;
use crate::runner::config::database_document;
use crate::runner::fixtures::{FixtureGuard, provision_pair};

pub(crate) const MASTER_KEY: &str = "oracle-master";
pub(crate) const VIEWER_KEY: &str = "sk-b075-insights-viewer";
pub(crate) const MEMBER_KEY: &str = "sk-b075-insights-member";

const BASE_CONFIG: &str = include_str!("../../fixtures/model-insights/config.yaml");
const PRINCIPALS: &str = include_str!("../../fixtures/model-insights/principals.yaml");

pub(crate) struct Exchange {
    pub(crate) litellm: Response,
    pub(crate) betterlite: Response,
}

// fields drop in this order, so both gateways stop before the configs and databases go
pub(crate) struct InsightsPeers {
    pair: ProxyPair,
    client: Client,
    configs: TempDir,
    databases: FixtureGuard,
}

pub(crate) fn seeded() -> Result<FixtureGuard, ModelInsightsHttpError> {
    let environment =
        <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")])
            .map_err(ModelInsightsHttpError::Environment)?;
    let fixture: DatabaseFixture = serde_saphyr::from_str(PRINCIPALS)
        .map_err(|source| ModelInsightsHttpError::Principals(Box::new(source)))?;
    let guard = provision_pair(
        environment.postgres_test_url.as_ref(),
        &fixture,
        &mut RandomDatabaseName,
    )
    .map_err(|source| ModelInsightsHttpError::Provision(Box::new(source)))?;
    let prepared = prepare(&guard);
    kept(guard, prepared).map(|(ready, ())| ready)
}

// a failed setup step still drops its databases before its error surfaces
fn kept<T>(
    guard: FixtureGuard,
    step: Result<T, ModelInsightsHttpError>,
) -> Result<(FixtureGuard, T), ModelInsightsHttpError> {
    match step {
        Ok(value) => Ok((guard, value)),
        Err(setup) => Err(match guard.close() {
            Ok(()) => setup,
            Err(cleanup) => ModelInsightsHttpError::SetupCleanup {
                setup: Box::new(setup),
                cleanup: Box::new(cleanup),
            },
        }),
    }
}

fn write_config(
    folder: &Path,
    name: &str,
    url: &SecretString,
) -> Result<PathBuf, ModelInsightsHttpError> {
    let text = database_document(BASE_CONFIG, url.expose_secret())
        .map_err(|source| ModelInsightsHttpError::Config(Box::new(source)))?;
    let path = folder.join(name);
    fs::write(&path, text).map_err(ModelInsightsHttpError::Io)?;
    Ok(path)
}

fn boot(databases: &FixtureGuard) -> Result<(ProxyPair, TempDir), ModelInsightsHttpError> {
    let (first, second) = databases
        .databases
        .as_ref()
        .ok_or(ModelInsightsHttpError::NoDatabases)?;
    let configs = tempdir().map_err(ModelInsightsHttpError::Io)?;
    let litellm_config = write_config(configs.path(), "litellm.yaml", &first.options.url)?;
    let betterlite_config = write_config(configs.path(), "betterlite.yaml", &second.options.url)?;
    let environment = BTreeMap::new();
    // a betterlite that fails to start has already stopped LiteLLM inside ProxyPair::start
    let pair = ProxyPair::start(
        &PeerInput {
            config_path: &litellm_config,
            env: &environment,
        },
        &PeerInput {
            config_path: &betterlite_config,
            env: &environment,
        },
    )
    .map_err(|source| ModelInsightsHttpError::Pair(Box::new(source)))?;
    Ok((pair, configs))
}

impl InsightsPeers {
    pub(crate) fn start(databases: FixtureGuard) -> Result<Self, ModelInsightsHttpError> {
        let booted = boot(&databases).and_then(|(pair, configs)| {
            http::client()
                .map(|client| (pair, client, configs))
                .map_err(|source| ModelInsightsHttpError::Request(Box::new(source)))
        });
        let (guard, (pair, client, configs)) = kept(databases, booted)?;
        Ok(Self {
            pair,
            client,
            configs,
            databases: guard,
        })
    }

    pub(crate) fn get(&self, path: &str, key: &str) -> Result<Exchange, ModelInsightsHttpError> {
        let request = Request {
            method: "GET".to_owned(),
            path: path.to_owned(),
            headers: BTreeMap::from([("Authorization".to_owned(), format!("Bearer {key}"))]),
            body: Value::Null,
            body_kind: BodyKind::Json,
        };
        let failed = |source| ModelInsightsHttpError::Request(Box::new(source));
        let litellm =
            http::send(&self.client, &self.pair.litellm.base_url, &request).map_err(failed)?;
        let betterlite =
            http::send(&self.client, &self.pair.betterlite.base_url, &request).map_err(failed)?;
        Ok(Exchange {
            litellm,
            betterlite,
        })
    }

    // both databases hold the same rows, so the LiteLLM peer's answers stand for both
    pub(crate) fn rows<const COLUMNS: usize>(
        &self,
        sql: &str,
    ) -> Result<Vec<[String; COLUMNS]>, ModelInsightsHttpError> {
        let (first, _second) = self
            .databases
            .databases
            .as_ref()
            .ok_or(ModelInsightsHttpError::NoDatabases)?;
        let mut rows = Vec::new();
        for row in query(&first.options.url, sql)? {
            let found = row.len();
            let columns = <[String; COLUMNS]>::try_from(row).map_err(|_row| {
                ModelInsightsHttpError::ColumnCount {
                    expected: COLUMNS,
                    found,
                }
            })?;
            rows.push(columns);
        }
        Ok(rows)
    }

    pub(crate) fn keep_evidence(&self, name: &str) -> Result<PathBuf, ModelInsightsHttpError> {
        let folder = artifact_root()
            .map_err(|source| ModelInsightsHttpError::Evidence(Box::new(source)))?
            .join("model-insights")
            .join(name);
        fs::create_dir_all(&folder).map_err(ModelInsightsHttpError::Io)?;
        fs::copy(&self.pair.litellm.log_path, folder.join("litellm.log"))
            .map_err(ModelInsightsHttpError::Io)?;
        fs::copy(
            &self.pair.betterlite.log_path,
            folder.join("betterlite.log"),
        )
        .map_err(ModelInsightsHttpError::Io)?;
        for (file, text) in [
            ("daily-model-usage.sql", DATASET),
            ("prompt-caching-requests.sql", HISTORY),
            ("principals.yaml", PRINCIPALS),
        ] {
            fs::write(folder.join(file), text).map_err(ModelInsightsHttpError::Io)?;
        }
        Ok(folder)
    }

    pub(crate) fn close(self) -> Result<(), ModelInsightsHttpError> {
        let Self {
            pair,
            client,
            configs,
            databases,
        } = self;
        drop(pair);
        drop(client);
        drop(configs);
        databases
            .close()
            .map_err(|source| ModelInsightsHttpError::Cleanup(Box::new(source)))
    }
}
