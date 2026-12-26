use std::io;

use betterlite_postgres_fixture::error::FixtureError;
use thiserror::Error;
use tokio::task::JoinError;

use crate::OracleError;
use crate::insights_http::error::InsightsHttpError;

#[derive(Debug, Error)]
pub(crate) enum ModelInsightsHttpError {
    #[error("POSTGRES_TEST_URL could not be read")]
    Environment(#[source] clap::Error),
    #[error("the peer databases were not provisioned")]
    Provision(#[source] Box<OracleError>),
    #[error("the fixture SQL runtime did not start")]
    Runtime(#[source] io::Error),
    #[error("a fixture SQL statement failed")]
    Postgres(#[source] tokio_postgres::Error),
    #[error("a fixture SQL connection task did not finish")]
    Join(#[source] JoinError),
    #[error("fixture SQL column {index} is NULL")]
    NullColumn { index: usize },
    #[error("a fixture SQL row has {found} columns, the test reads {expected}")]
    ColumnCount { expected: usize, found: usize },
    #[error("the provisioned guard holds no databases")]
    NoDatabases,
    #[error("LiteLLM_DailyModelUsage has the columns {found:?}")]
    Columns { found: Vec<String> },
    #[error("LiteLLM_DailyModelUsage has the primary key {found:?}")]
    PrimaryKey { found: Vec<String> },
    #[error("the two peer databases do not hold the same {table} rows")]
    RowsDiffer { table: &'static str },
    #[error("a sentinel update in one peer database showed in the other")]
    SentinelShared,
    #[error("the fixture principals could not be read")]
    Principals(#[source] Box<serde_saphyr::Error>),
    #[error("a peer config could not be rendered")]
    Config(#[source] Box<OracleError>),
    #[error("a peer config or evidence file failed")]
    Io(#[source] io::Error),
    #[error("the gateway pair did not start")]
    Pair(#[source] Box<InsightsHttpError>),
    #[error("a request to a peer failed")]
    Request(#[source] Box<OracleError>),
    #[error("the evidence folder could not be made")]
    Evidence(#[source] Box<OracleError>),
    #[error("a peer database was not dropped")]
    Cleanup(#[source] Box<FixtureError>),
    #[error("setup failed ({setup}) and dropping the databases failed too")]
    SetupCleanup {
        setup: Box<Self>,
        #[source]
        cleanup: Box<FixtureError>,
    },
}
