use serde::Deserialize;
use thiserror::Error;
use tokio_postgres::Client;

use crate::seed::FixtureSeed;

mod tests;

const CATALOG: &str = include_str!("../fixtures/search-tools/catalog.sql");

// each seeded principal points at its own permission row from grants.sql
const KEY_GRANTS: [(&str, &str); 4] = [
    ("sk-search-key-denied", "search-permission-key-denied"),
    ("sk-search-team-denied", "search-permission-key-open"),
    ("sk-search-allowed", "search-permission-key-allowed"),
    (
        "sk-search-unrestricted",
        "search-permission-key-unrestricted",
    ),
];

const TEAM_GRANTS: [(&str, &str); 3] = [
    ("search-team-open", "search-permission-team-open"),
    (
        "search-team-config-only",
        "search-permission-team-config-only",
    ),
    ("search-team-shared", "search-permission-team-shared"),
];

const KEY_GRANT: &str =
    "UPDATE \"LiteLLM_VerificationToken\" SET \"object_permission_id\" = $2 WHERE \"token\" = $1";

const TEAM_GRANT: &str =
    "UPDATE \"LiteLLM_TeamTable\" SET \"object_permission_id\" = $2 WHERE \"team_id\" = $1";

// without variant_identifier a YAML map such as {catalog: null} would also select a dataset
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
pub enum SearchSeed {
    Empty,
    Catalog,
    Grants,
}

#[derive(Debug, Error)]
pub enum SearchSeedError {
    #[error("could not seed search tools")]
    Database(#[from] tokio_postgres::Error),
    #[error("search grants need the seeded {kind} that {permission} belongs to")]
    MissingPrincipal {
        kind: &'static str,
        permission: &'static str,
    },
}

pub async fn seed(client: &Client, dataset: &SearchSeed) -> Result<(), SearchSeedError> {
    client
        .batch_execute(include_str!("../fixtures/search-tools/schema.sql"))
        .await?;
    match dataset {
        SearchSeed::Empty => {}
        SearchSeed::Catalog => client.batch_execute(CATALOG).await?,
        SearchSeed::Grants => {
            client.batch_execute(CATALOG).await?;
            client
                .batch_execute(include_str!("../fixtures/search-tools/grants.sql"))
                .await?;
            grant_principals(client).await?;
        }
    }
    Ok(())
}

async fn grant_principals(client: &Client) -> Result<(), SearchSeedError> {
    for (token, permission) in KEY_GRANTS {
        let hash = FixtureSeed::key_hash(token);
        link(client, KEY_GRANT, &hash, permission, "key").await?;
    }
    for (team_id, permission) in TEAM_GRANTS {
        link(client, TEAM_GRANT, team_id, permission, "team").await?;
    }
    Ok(())
}

// an update that matches no row means the case did not seed that principal
async fn link(
    client: &Client,
    statement: &str,
    principal: &str,
    permission: &'static str,
    kind: &'static str,
) -> Result<(), SearchSeedError> {
    let updated = client
        .execute(statement, &[&principal, &permission])
        .await?;
    if updated == 0 {
        return Err(SearchSeedError::MissingPrincipal { kind, permission });
    }
    Ok(())
}
