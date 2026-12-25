use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::{PublishChange, publish_config_change};
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_redis::redis_cache::RedisCache;
use tokio_postgres::Transaction;
use tokio_postgres::types::ToSql;

use super::error::ModelTeamAssignmentError;
use super::types::{
    ConfigChangePublisher, MIRRORED_PRICING_FIELDS, ModelTable, PreparedUpdate, StoredDeployment,
    TeamDeletion,
};
use crate::model_reload::model_info::model_info_as_mapping;

// LiteLLM's prefix query, with each row's model_info read in the same transaction the delete runs
const TEAM_MODEL_IDS_SQL: &str = r#"SELECT model_id, model_info::TEXT
    FROM "LiteLLM_ProxyModelTable"
    WHERE starts_with(model_name, $1)
    ORDER BY model_id"#;
const DELETE_MODEL_IDS_SQL: &str =
    r#"DELETE FROM "LiteLLM_ProxyModelTable" WHERE model_id = ANY($1::text[])"#;

// The litellm_proxymodeltable writes the create and update paths make, through the publishing table actions.
pub struct PostgresModelTable<'db> {
    repository: ModelRepository<'db>,
}

impl<'db> PostgresModelTable<'db> {
    #[must_use]
    pub fn new(
        client: Option<PrismaClient<'db>>,
        publish: PublishChange<TableError>,
        cipher: DbCipher,
    ) -> Self {
        Self {
            repository: ModelRepository::new(client, publish, None, cipher),
        }
    }

    // B1213's get_db_model: the row as the Deployment the update paths judge, prices mirrored onto model_info.
    pub async fn read(
        &self,
        model_id: &str,
    ) -> Result<Option<StoredDeployment>, ModelTeamAssignmentError> {
        let rows: Vec<JsonData> = self
            .repository
            .table()?
            .as_ref()
            .find(KeyFilter::Equal(model_id))
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        deployment_from_row(&ProxyModelTable::try_from(row)?).map(Some)
    }
}

#[async_trait]
impl ModelTable for PostgresModelTable<'_> {
    async fn create(
        &self,
        model: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let table = self.repository.table()?;
        let row = table.create(row_write(model)?).await?;
        deployment_from_row(&ProxyModelTable::try_from(row)?)
    }

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let table = self.repository.table()?;
        let row = table
            .update(update_write(update)?, model_id.to_owned())
            .await?;
        let updated = row.ok_or_else(|| ModelTeamAssignmentError::Failure {
            message: format!("model {model_id} was not updated"),
        })?;
        deployment_from_row(&ProxyModelTable::try_from(updated)?)
    }
}

// Prisma's $transaction over every team: each team's rows read and deleted by the ids that read returned.
pub struct PostgresTeamDeletion<'db> {
    pub client: Option<PrismaClient<'db>>,
}

#[async_trait]
impl TeamDeletion for PostgresTeamDeletion<'_> {
    async fn delete_team_rows(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<String>, ModelTeamAssignmentError> {
        let Some(client) = self.client else {
            return Err(ModelTeamAssignmentError::NoDatabase);
        };
        let mut session = client.writer.session().await?;
        let transaction = session.transaction().await.map_err(backend)?;
        let mut deleted = Vec::new();
        for team_id in team_ids {
            let ids = team_model_ids(&transaction, team_id).await?;
            if ids.is_empty() {
                continue;
            }
            let parameters: [&(dyn ToSql + Sync); 1] = [&ids];
            transaction
                .execute(DELETE_MODEL_IDS_SQL, &parameters)
                .await
                .map_err(backend)?;
            deleted.extend(ids);
        }
        transaction.commit().await.map_err(backend)?;
        Ok(deleted)
    }
}

// publish_config_change: a Redis outage logs a warning instead of failing the delete that already committed.
pub struct RedisConfigChangePublisher<'cache> {
    pub cache: Option<&'cache RedisCache>,
}

#[async_trait]
impl ConfigChangePublisher for RedisConfigChangePublisher<'_> {
    // the replacement body is this body, so no test can tell the mutant from the source
    #[cfg_attr(test, mutants::skip)]
    async fn publish(&self, object_type: &str) -> Result<(), ModelTeamAssignmentError> {
        publish_config_change(self.cache, object_type).await;
        Ok(())
    }
}

async fn team_model_ids(
    transaction: &Transaction<'_>,
    team_id: &str,
) -> Result<Vec<String>, ModelTeamAssignmentError> {
    let prefix = format!("model_name_{team_id}_");
    let parameters: [&(dyn ToSql + Sync); 1] = [&prefix];
    let rows = transaction
        .query(TEAM_MODEL_IDS_SQL, &parameters)
        .await
        .map_err(backend)?;
    let mut ids = Vec::new();
    for row in &rows {
        let model_id: String = row.try_get(0).map_err(backend)?;
        let model_info: Option<String> = row.try_get(1).map_err(backend)?;
        if owned_by_team(model_info.as_deref(), team_id) {
            ids.push(model_id);
        }
    }
    Ok(ids)
}

// _get_team_deployments' defensive filter: the prefix narrows the query, and model_info.team_id confirms each row.
fn owned_by_team(model_info: Option<&str>, team_id: &str) -> bool {
    let Some(text) = model_info else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<Json>(text) else {
        return false;
    };
    model_info_as_mapping(&value)
        .and_then(|mapping| mapping.get("team_id").cloned())
        .is_some_and(|stored| matches!(stored, Json::Text(found) if found == team_id))
}

pub(crate) fn deployment_from_row(
    row: &ProxyModelTable,
) -> Result<StoredDeployment, ModelTeamAssignmentError> {
    let encode = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
    let encoded = serde_json::to_string(&row.fields).map_err(encode)?;
    let mut deployment: StoredDeployment = serde_json::from_str(&encoded).map_err(encode)?;
    mirror_pricing_fields(&deployment.litellm_params, &mut deployment.model_info);
    Ok(deployment)
}

// Deployment.__init__ mirrors every non-null price from litellm_params onto model_info.
pub(crate) fn mirror_pricing_fields(params: &JsonObject, info: &mut JsonObject) {
    for field in MIRRORED_PRICING_FIELDS {
        if let Some(price) = params
            .get(field)
            .filter(|price| !matches!(price, Json::Null))
        {
            info.insert(field.to_owned(), price.clone());
        }
    }
}

fn row_write(model: &PreparedModel) -> Result<RowWrite, ModelTeamAssignmentError> {
    let mut record: BTreeMap<String, JsonData> = BTreeMap::new();
    record.insert(
        "model_id".to_owned(),
        JsonData::String(model.model_id.clone()),
    );
    record.insert(
        "model_name".to_owned(),
        JsonData::String(model.model_name.clone()),
    );
    insert_json(&mut record, "litellm_params", &model.litellm_params)?;
    insert_json(&mut record, "model_info", &model.model_info)?;
    record.insert(
        "created_by".to_owned(),
        JsonData::String(model.created_by.clone()),
    );
    record.insert(
        "updated_by".to_owned(),
        JsonData::String(model.updated_by.clone()),
    );
    Ok(RowWrite(record))
}

pub(crate) fn update_write(update: &PreparedUpdate) -> Result<RowWrite, ModelTeamAssignmentError> {
    let mut record: BTreeMap<String, JsonData> = BTreeMap::new();
    record.insert(
        "model_name".to_owned(),
        JsonData::String(update.model_name.clone()),
    );
    insert_json(&mut record, "litellm_params", &update.litellm_params)?;
    insert_json(&mut record, "model_info", &update.model_info)?;
    if let Some(blocked) = update.blocked {
        record.insert("blocked".to_owned(), JsonData::Bool(blocked));
    }
    Ok(RowWrite(record))
}

fn insert_json(
    record: &mut BTreeMap<String, JsonData>,
    name: &str,
    text: &str,
) -> Result<(), ModelTeamAssignmentError> {
    let value =
        serde_json::from_str(text).map_err(|source| ModelTeamAssignmentError::Row { source })?;
    record.insert(name.to_owned(), value);
    Ok(())
}
