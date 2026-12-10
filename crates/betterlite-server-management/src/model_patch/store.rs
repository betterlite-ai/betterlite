use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::resource_repository::table::{KeyFilter, RowWrite};
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::publish::PublishChange;
use betterlite_redis::config_sync::table_actions::TableActions as _;

use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::{
    MIRRORED_PRICING_FIELDS, ModelTable, PreparedUpdate, StoredDeployment,
};
use crate::scim_projections::timestamps::isoformat;

use super::error::MISSING_ROW;

// An update that creates no model never runs; naming it keeps the unreachable branch out of the 404 a missing row answers.
const NO_CREATE: &str = "the patch writer does not create models";

// A row the patch read or wrote: the Deployment the checks judge, and the row LiteLLM's response and audit dump.
#[derive(Clone)]
pub struct StoredRow {
    pub deployment: StoredDeployment,
    pub dump: JsonObject,
}

#[async_trait]
pub trait PatchStore: Send + Sync {
    // prisma_client is None, the first gate patch_model checks
    fn connected(&self) -> bool;

    async fn read(&self, model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError>;

    // update_db_model's write with the two columns write_row stamps beside it.
    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError>;
}

pub struct PostgresPatchStore<'db> {
    repository: ModelRepository<'db>,
}

impl<'db> PostgresPatchStore<'db> {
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

    #[must_use]
    pub const fn repository(&self) -> &ModelRepository<'db> {
        &self.repository
    }
}

#[async_trait]
impl PatchStore for PostgresPatchStore<'_> {
    fn connected(&self) -> bool {
        self.repository.prisma_client().is_ok()
    }

    async fn read(&self, model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError> {
        let rows: Vec<ProxyModelTable> = self
            .repository
            .table()?
            .as_ref()
            .find(KeyFilter::Equal(model_id))
            .await?;
        let Some(row) = rows.into_iter().next() else {
            return Ok(None);
        };
        stored_row(&row).map(Some)
    }

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError> {
        let table = self.repository.table()?;
        let Some(row) = table
            .update(
                update_write(update, updated_by, updated_at)?,
                model_id.to_owned(),
            )
            .await?
        else {
            return Err(ModelTeamAssignmentError::Failure {
                message: MISSING_ROW.to_owned(),
            });
        };
        stored_row(&ProxyModelTable::try_from(row)?)
    }
}

// update_db_model's PreparedUpdate plus the columns patch_model's write_row stamps on every update.
fn update_write(
    update: &PreparedUpdate,
    updated_by: &str,
    updated_at: &str,
) -> Result<RowWrite, ModelTeamAssignmentError> {
    let mut record: BTreeMap<String, JsonData> = BTreeMap::new();
    record.insert(
        "model_name".to_owned(),
        JsonData::String(update.model_name.clone()),
    );
    record.insert(
        "litellm_params".to_owned(),
        parse_json(&update.litellm_params)?,
    );
    record.insert("model_info".to_owned(), parse_json(&update.model_info)?);
    if let Some(blocked) = update.blocked {
        record.insert("blocked".to_owned(), JsonData::Bool(blocked));
    }
    record.insert(
        "updated_by".to_owned(),
        JsonData::String(updated_by.to_owned()),
    );
    record.insert(
        "updated_at".to_owned(),
        JsonData::String(updated_at.to_owned()),
    );
    Ok(RowWrite(record))
}

fn parse_json(text: &str) -> Result<JsonData, ModelTeamAssignmentError> {
    serde_json::from_str(text).map_err(|source| ModelTeamAssignmentError::Row { source })
}

// Deployment(**row.model_dump(exclude_none=True)) beside LiteLLM's row dump: prices mirrored, and each timestamp
// written as Python's isoformat so a millisecond column reads back the digits a pydantic datetime dumps.
fn stored_row(row: &ProxyModelTable) -> Result<StoredRow, ModelTeamAssignmentError> {
    let encode = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
    let encoded = serde_json::to_string(&row.fields).map_err(encode)?;
    let mut dump: JsonObject = serde_json::from_str(&encoded).map_err(encode)?;
    for (field, stamp) in [
        ("created_at", row.fields.created_at),
        ("updated_at", row.fields.updated_at),
    ] {
        dump.insert(
            field.to_owned(),
            stamp.map_or(Json::Null, |stamp| Json::Text(isoformat(stamp))),
        );
    }
    let mut deployment: StoredDeployment = serde_json::from_str(&encoded).map_err(encode)?;
    for field in MIRRORED_PRICING_FIELDS {
        if let Some(price) = deployment
            .litellm_params
            .get(field)
            .filter(|price| !matches!(price, Json::Null))
        {
            deployment
                .model_info
                .insert(field.to_owned(), price.clone());
        }
    }
    Ok(StoredRow { deployment, dump })
}

// The ModelTable update_team_model_in_db writes through: the store's stamped update, with the row it wrote kept for the caller.
pub struct StampedTable<'store> {
    store: &'store dyn PatchStore,
    updated_by: String,
    updated_at: String,
    row: Mutex<Option<StoredRow>>,
}

impl<'store> StampedTable<'store> {
    #[must_use]
    pub fn new(store: &'store dyn PatchStore, updated_by: String, updated_at: String) -> Self {
        Self {
            store,
            updated_by,
            updated_at,
            row: Mutex::new(None),
        }
    }

    #[must_use]
    pub fn into_row(self) -> Option<StoredRow> {
        self.row
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl ModelTable for StampedTable<'_> {
    async fn create(
        &self,
        _model: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        Err(ModelTeamAssignmentError::Failure {
            message: NO_CREATE.to_owned(),
        })
    }

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let written = self
            .store
            .update(model_id, update, &self.updated_by, &self.updated_at)
            .await?;
        let deployment = written.deployment.clone();
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(written);
        Ok(deployment)
    }
}
