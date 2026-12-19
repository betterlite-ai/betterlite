use secrecy::SecretString;
use tokio::task::JoinSet;

use super::cleanup::combine_errors;
use super::operations::{Work, create_resource, fill_resource};
use super::resource::Resource;
use super::template::template;
use super::{PostgresFixture, configured_options, quote_identifier};
use crate::error::FixtureError;
use crate::pinned_schema;
use crate::seed::FixtureSeed;
use crate::seed_sql;

#[must_use = "resolve the fixture or close the task to clean up unclaimed resources"]
pub struct ProvisionTask {
    pub(super) tasks: JoinSet<Result<PostgresFixture, FixtureError>>,
}

impl ProvisionTask {
    pub async fn resolve(&mut self) -> Result<PostgresFixture, FixtureError> {
        let result = self
            .tasks
            .join_next()
            .await
            .ok_or(FixtureError::TaskCompleted)?;
        result.map_err(FixtureError::DriverJoin)?
    }

    pub async fn close(mut self) -> Result<(), FixtureError> {
        let mut cleanup = Ok(());
        while let Some(result) = self.tasks.join_next().await {
            let outcome = match result {
                Ok(Ok(fixture)) => fixture.close_async().await,
                Ok(Err(error)) => Err(error),
                Err(source) => Err(FixtureError::DriverJoin(source)),
            };
            cleanup = combine_errors(cleanup, outcome);
        }
        cleanup
    }
}

#[derive(Clone, Copy)]
pub(super) enum SchemaChoice {
    FromSeed,
    Pinned,
}

pub(super) enum Contents {
    Seed(Box<FixtureSeed>, SchemaChoice),
    Statements(Vec<String>),
}

pub(super) async fn provision_inner(
    configured_url: Option<SecretString>,
    contents: Contents,
    resource: Resource,
) -> Result<PostgresFixture, FixtureError> {
    let (statements, seed) = match contents {
        Contents::Seed(seed, choice) => {
            seed.validate()?;
            let statements = match choice {
                SchemaChoice::Pinned => pinned_schema::statements().await?,
                SchemaChoice::FromSeed => seed_sql::schema_statements(&seed).await?,
            };
            (statements, Some(seed))
        }
        Contents::Statements(statements) => (statements, None),
    };
    let admin = configured_options(configured_url.as_ref())?.with_database("postgres")?;
    let source = quote_identifier(&template(&admin, &statements).await?);
    let statement = format!(
        "CREATE DATABASE {} TEMPLATE {source}",
        quote_identifier(&resource.0)
    );
    let fixture = create_resource(&admin, resource, &statement).await?;
    match seed {
        Some(seed_value) => fill_resource(fixture, Work::Seed(&seed_value)).await,
        None => Ok(fixture),
    }
}
