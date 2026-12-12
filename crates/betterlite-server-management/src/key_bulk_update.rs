pub mod error;
pub mod failure;
pub mod request;
pub mod rows;
pub mod runtime;
pub mod selection;
pub mod team;
mod tests;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::identity_rows::{Payload, key::LiteLLMVerificationToken};
use betterlite_server_base::key_fields::bulk::{BulkUpdateKeyResponse, SuccessfulKeyUpdate};
use betterlite_server_base::key_fields::decode::TypedValue;
use chrono::{DateTime, Utc};
use secrecy::SecretString;

use self::error::BulkError;
use self::request::Item;
use crate::key_patch_fields::Row;

pub const BATCH_LIMIT: usize = 500;

#[async_trait]
pub trait BulkRuntime: Send + Sync {
    async fn update(
        &self,
        item: &Item,
        existing: Option<LiteLLMVerificationToken>,
    ) -> Result<Row, BulkError>;
    async fn refetch(&self, key: &SecretString) -> Result<Option<Row>, BulkError>;
    async fn select(
        &self,
        selection: selection::Query<'_>,
    ) -> Result<Vec<rows::StoredKey>, BulkError>;
    async fn authorize(&self, anchor: &LiteLLMVerificationToken) -> Result<(), BulkError>;
}

pub struct Batch<'call> {
    pub runtime: &'call dyn BulkRuntime,
    pub principal: &'call Principal,
    pub admin: bool,
    pub database: bool,
    pub now: DateTime<Utc>,
}

pub const fn admit(batch: &Batch<'_>, count: usize) -> Result<(), BulkError> {
    if !batch.admin {
        return Err(BulkError::Http {
            status: 403,
            message: "bulk key updates require a proxy administrator",
        });
    }
    if !batch.database {
        return Err(BulkError::Http {
            status: 500,
            message: "database is not connected",
        });
    }
    if count == 0 || count > BATCH_LIMIT {
        return Err(BulkError::Http {
            status: 400,
            message: "provide between one and 500 keys",
        });
    }
    Ok(())
}

pub async fn bulk_update_keys(
    input: &TypedValue,
    batch: &Batch<'_>,
) -> Result<BulkUpdateKeyResponse, BulkError> {
    let items = request::ordinary(input)?;
    admit(batch, items.len())?;
    let mut response = BulkUpdateKeyResponse {
        total_requested: i64::try_from(items.len())?,
        successful_updates: Vec::new(),
        failed_updates: Vec::new(),
    };
    for item in items {
        match batch.runtime.update(&item, None).await {
            Ok(row) => response.successful_updates.push(SuccessfulKeyUpdate {
                key: item.key,
                key_info: Payload(row),
            }),
            Err(error) => {
                let info = batch.runtime.refetch(&item.key).await.ok().flatten();
                response
                    .failed_updates
                    .push(failure::failed(item.key, &error, info));
            }
        }
    }
    Ok(response)
}
