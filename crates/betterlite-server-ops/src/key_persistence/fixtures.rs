use std::str::Utf8Error;

use betterlite_postgres_fixture::error::FixtureError as PostgresFixtureError;
use deadpool_postgres::{BuildError, PoolError};

pub mod database;

#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error(transparent)]
    Baseline(#[from] Utf8Error),
    #[error(transparent)]
    Provision(#[from] PostgresFixtureError),
    #[error(transparent)]
    Database(#[from] tokio_postgres::Error),
    #[error(transparent)]
    Build(#[from] BuildError),
    #[error(transparent)]
    Pool(#[from] PoolError),
    #[error(transparent)]
    Row(#[from] serde_json::Error),
    #[error("a stored row is not a JSON object")]
    NotAnObject,
}
