use serde::Deserialize;
use thiserror::Error;
use tokio_postgres::Client;

mod tests;

const UNNAMED: &[u8] = include_bytes!("../fixtures/discovery-skills/unnamed.zip");

// Ordinary YAML unit enums also accept a map such as {catalog: null}.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(variant_identifier, rename_all = "snake_case")]
pub enum DiscoverySeed {
    Empty,
    Catalog,
    Limit,
}

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("could not seed discovery skills")]
    Database(#[from] tokio_postgres::Error),
}

pub async fn seed(client: &Client, dataset: &DiscoverySeed) -> Result<(), DiscoveryError> {
    client
        .batch_execute(include_str!("../fixtures/discovery-skills/schema.sql"))
        .await?;
    match dataset {
        DiscoverySeed::Empty => {}
        DiscoverySeed::Catalog => {
            client
                .execute(
                    include_str!("../fixtures/discovery-skills/catalog.sql"),
                    &[
                        &include_bytes!("../fixtures/discovery-skills/first.zip").as_slice(),
                        &UNNAMED,
                        &include_bytes!("../fixtures/discovery-skills/second.zip").as_slice(),
                        &b"plain upload".as_slice(),
                        &include_bytes!("../fixtures/discovery-skills/third.zip").as_slice(),
                        &include_bytes!("../fixtures/discovery-skills/punctuation.zip").as_slice(),
                        &include_bytes!("../fixtures/discovery-skills/no-manifest.zip").as_slice(),
                        &include_bytes!("../fixtures/discovery-skills/long.zip").as_slice(),
                    ],
                )
                .await?;
        }
        DiscoverySeed::Limit => {
            client
                .execute(
                    include_str!("../fixtures/discovery-skills/limit.sql"),
                    &[&UNNAMED],
                )
                .await?;
        }
    }
    Ok(())
}
