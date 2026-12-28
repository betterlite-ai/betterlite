use betterlite_postgres_fixture::error::FixtureError;
use futures_util::future::try_join;
use std::time::Duration;
use tokio::time::timeout;
use tokio_postgres::{Config, NoTls};

#[path = "key/tests.rs"]
mod tests;

// The seeded key needs both limits to exercise the two disconnect releases.
pub(super) async fn apply_limits(
    config: &Config,
    max_parallel: i32,
    duration: Duration,
) -> Result<(), FixtureError> {
    let setup = async {
        let (client, connection) = config.connect(NoTls).await.map_err(FixtureError::Connect)?;
        let sql =
            r#"UPDATE "LiteLLM_VerificationToken" SET max_parallel_requests=$1, max_budget=1"#;
        let update = async move { client.execute(sql, &[&max_parallel]).await };
        try_join(connection, update)
            .await
            .map_err(FixtureError::Database)?;
        Ok(())
    };
    timeout(duration, setup)
        .await
        .map_err(|source| FixtureError::Timeout {
            operation: "set realtime key limits",
            duration,
            source,
        })?
}
