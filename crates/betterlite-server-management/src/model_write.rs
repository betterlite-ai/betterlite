use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_db::resource_repository::table::KeyFilter;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::config_sync::table_actions::TableActions as _;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_server_base::audit_events::enums::AuditAction;
use betterlite_server_base::team_access::caller::TeamCaller;
use serde::{Deserialize, Serialize};

use self::error::Failure;
use self::members::Members;
use crate::access_group_models::postgres::PostgresModelGrants;
use crate::access_group_models::sync_groups_for_deleted_model;
use crate::access_group_sync::cache::AccessGroupCache;
use crate::model_allowlist_rename::cache::AllowlistCache;
use crate::model_effective_fields::error::ModelFieldError;
use crate::model_patch::request::PatchRequest;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_reload::cache::ReconcileOutcome;
use crate::model_team_assignment::json::{text_field, without_nulls};
use crate::model_team_assignment::store::deployment_from_row;
use crate::model_team_assignment::types::{ModelEviction, StoredDeployment};
use crate::model_write_fields::access::{ModelCall, ModelWriteAccess};
use crate::scim_projections::timestamps::isoformat;
use crate::team_fields::rows::TeamObjectCache;
use crate::team_model_cleanup::remove::{
    DeletedModel, RemovalContext, ServingNames, remove_unbacked_team_models,
};
use crate::team_model_cleanup::store::PostgresTeamModels;

pub mod error;
pub mod fixtures;
pub mod members;
mod params;
mod tests;
mod update;

#[derive(Deserialize)]
pub struct DeleteRequest {
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct Deleted {
    pub message: String,
}

pub struct Audit {
    pub id: String,
    pub actor: Option<String>,
    pub action: AuditAction,
    pub before: String,
    pub after: Option<String>,
}

#[async_trait]
pub trait Runtime: Send + Sync {
    fn snapshot(&self) -> Option<Arc<DeploymentCatalog>>;
    fn strategy(
        &self,
        cipher: &DbCipher,
        existing: &StoredDeployment,
        incoming: Option<&JsonObject>,
        member: bool,
    ) -> Result<Option<bool>, ModelFieldError>;
    async fn reload(&self) -> ReconcileOutcome;
    fn schedule(&self, entry: Audit);
}

pub struct Service<'request, Cache> {
    pub repository: ModelRepository<'request>,
    pub access: ModelWriteAccess<'request>,
    pub cache: &'request Cache,
    pub caller: &'request TeamCaller,
    pub lock: &'request ModelReconcileLock,
    pub eviction: &'request dyn ModelEviction,
    pub runtime: &'request dyn Runtime,
    pub enabled: bool,
    pub environment: Option<&'request str>,
    pub cipher: DbCipher,
    pub redis: Option<&'request RedisCache>,
}

impl<Cache: AccessGroupCache + TeamObjectCache> Service<'_, Cache> {
    async fn find(&self, id: &str) -> Result<ProxyModelTable, Failure> {
        let table = self.repository.table()?;
        let rows: Vec<ProxyModelTable> = table.as_ref().find(KeyFilter::Equal(id)).await?;
        rows.into_iter().next().ok_or(Failure::Missing)
    }

    pub async fn update(
        &self,
        request: &PatchRequest,
        raw: &JsonObject,
        members: Option<&Members<'_>>,
    ) -> Result<Option<JsonObject>, Failure>
    where
        Cache: AllowlistCache,
    {
        let info = request.patch.model_info.as_ref().ok_or(Failure::Id)?;
        let id = text_field(info, "id").ok_or(Failure::Id)?;
        let row = match self.find(id).await {
            Err(Failure::Missing)
                if self
                    .runtime
                    .snapshot()
                    .is_some_and(|catalog| catalog.id_index.contains_key(id)) =>
            {
                return Err(Failure::Config);
            }
            result => result?,
        };
        Box::pin(update::apply(self, request, raw, members, &row)).await
    }

    pub async fn delete(&self, id: &str) -> Result<Deleted, Failure> {
        let stored = deployment_from_row(&self.find(id).await?)?;
        let team = text_field(&stored.model_info, "team_id");
        self.access
            .can_make_model_call(self.caller, team, ModelCall::Delete)
            .await?;
        if !self.enabled {
            return Err(Failure::Disabled);
        }
        let removed = self
            .repository
            .table()?
            .delete(id.to_owned())
            .await?
            .ok_or(Failure::Missing)?;
        let row = ProxyModelTable::try_from(removed)?;
        {
            // A reconcile that read the row before deletion must finish before either eviction.
            let _held = self.lock.lock().await;
            self.eviction
                .remove_catalog_entries(&BTreeSet::from([id.to_owned()]));
            self.eviction.delete_deployment(id)
        };
        self.cleanup(&stored, team).await?;
        self.audit(id, &dump(&row)?, None)?;
        Ok(Deleted {
            message: format!("Model: {} deleted successfully", row.fields.model_id),
        })
    }

    async fn cleanup(&self, model: &StoredDeployment, team: Option<&str>) -> Result<(), Failure> {
        let client = Some(self.repository.prisma_client()?);
        let catalog = self.runtime.snapshot();
        if let Some(team_id) = team {
            let removed = DeletedModel {
                model_name: model.model_name.clone(),
                team_id: Some(team_id.to_owned()),
                team_public_model_name: text_field(&model.model_info, "team_public_model_name")
                    .map(str::to_owned),
            };
            let rows = PostgresTeamModels { client };
            let serving = catalog
                .as_deref()
                .map(|snapshot| -> &dyn ServingNames { snapshot });
            let context = RemovalContext {
                aliases: &rows,
                deployments: &rows,
                teams: &rows,
                serving,
                cache: self.cache,
            };
            remove_unbacked_team_models(&removed, &context).await?;
        }
        sync_groups_for_deleted_model(
            &PostgresModelGrants { client },
            self.cache,
            catalog.as_deref(),
            &model.model_id,
            &model.model_name,
        )
        .await?;
        Ok(())
    }

    fn audit(
        &self,
        id: &str,
        before: &JsonObject,
        after: Option<&JsonObject>,
    ) -> Result<(), Failure> {
        let encode = |row: &JsonObject| serde_json::to_string(&without_nulls(row));
        self.runtime.schedule(Audit {
            id: id.to_owned(),
            actor: self.caller.user_id.clone(),
            action: if after.is_some() {
                AuditAction::Updated
            } else {
                AuditAction::Deleted
            },
            before: encode(before)?,
            after: after.map(encode).transpose()?,
        });
        Ok(())
    }
}

fn dump(row: &ProxyModelTable) -> Result<JsonObject, Failure> {
    let fields = &row.fields;
    let mut object: JsonObject = serde_json::from_slice(&serde_json::to_vec(fields)?)?;
    if let Some(created) = fields.created_at {
        object.insert("created_at".to_owned(), Json::Text(isoformat(created)));
    }
    if let Some(updated) = fields.updated_at {
        object.insert("updated_at".to_owned(), Json::Text(isoformat(updated)));
    }
    Ok(object)
}
