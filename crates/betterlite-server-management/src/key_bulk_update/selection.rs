use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_server_base::key_fields::bulk::BulkUpdateTeamKeysRequest;
use betterlite_server_base::key_fields::shared::hash_token_if_needed;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};

use super::{BATCH_LIMIT, Batch, error::BulkError, rows::StoredKey};

pub enum Query<'query> {
    Active {
        team_id: &'query str,
        now: DateTime<Utc>,
    },
    Explicit {
        team_id: &'query str,
        hashes: &'query [String],
    },
}

pub struct Selected {
    pub anchor: Option<LiteLLMVerificationToken>,
    pub keys: Vec<SecretString>,
    pub rows: BTreeMap<String, StoredKey>,
}

pub async fn select(
    data: &BulkUpdateTeamKeysRequest,
    batch: &Batch<'_>,
) -> Result<Selected, BulkError> {
    if !batch.database {
        return Err(BulkError::Http {
            status: 500,
            message: "database is not connected",
        });
    }
    if data.team_id.is_empty()
        || data
            .key_ids
            .as_ref()
            .is_some_and(|ids| ids.len() > BATCH_LIMIT)
    {
        return Err(BulkError::Http {
            status: 400,
            message: "a team id and at most 500 key identifiers are required",
        });
    }
    let (keys, rows) = selected_rows(data, batch).await?;
    let anchor = rows.first().map(|stored| stored.row.clone());
    let mut indexed = BTreeMap::new();
    for row in rows {
        indexed.insert(row_key(&row.row)?.expose_secret().to_owned(), row);
    }
    Ok(Selected {
        anchor,
        keys,
        rows: indexed,
    })
}

#[must_use]
pub fn deduplicate(ids: &[String]) -> Vec<SecretString> {
    let mut seen = BTreeSet::new();
    ids.iter()
        .filter(|key| seen.insert(hash_token_if_needed(key)))
        .map(|key| SecretString::from(key.clone()))
        .collect()
}

fn row_key(row: &LiteLLMVerificationToken) -> Result<SecretString, BulkError> {
    row.token.clone().ok_or(BulkError::Http {
        status: 500,
        message: "a stored key has no identifier",
    })
}

async fn selected_rows(
    data: &BulkUpdateTeamKeysRequest,
    batch: &Batch<'_>,
) -> Result<(Vec<SecretString>, Vec<StoredKey>), BulkError> {
    if data.all_keys_in_team {
        let rows = batch
            .runtime
            .select(Query::Active {
                team_id: &data.team_id,
                now: batch.now,
            })
            .await?;
        if rows.len() > BATCH_LIMIT {
            return Err(BulkError::Http {
                status: 400,
                message: "the team contains more than 500 active keys",
            });
        }
        let keys = rows
            .iter()
            .map(|stored| row_key(&stored.row))
            .collect::<Result<Vec<_>, _>>()?;
        return Ok((keys, rows));
    }
    explicit(data, batch).await
}

async fn explicit(
    data: &BulkUpdateTeamKeysRequest,
    batch: &Batch<'_>,
) -> Result<(Vec<SecretString>, Vec<StoredKey>), BulkError> {
    let keys = deduplicate(data.key_ids.as_deref().unwrap_or_default());
    if keys.is_empty() {
        return Err(BulkError::Http {
            status: 400,
            message: "key_ids must select at least one key",
        });
    }
    let hashes: Vec<String> = keys
        .iter()
        .map(|key| hash_token_if_needed(key.expose_secret()))
        .collect();
    let rows = batch
        .runtime
        .select(Query::Explicit {
            team_id: &data.team_id,
            hashes: &hashes,
        })
        .await?;
    Ok((keys, rows))
}
