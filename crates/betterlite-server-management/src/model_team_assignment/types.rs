use std::collections::BTreeSet;

use async_trait::async_trait;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use secrecy::SecretString;
use serde::Deserialize;
use serde_with::{DefaultOnNull, serde_as};

use super::catalog::LiveCostMap;
use super::error::ModelTeamAssignmentError;
use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_ptu_pricing::catalog::LoadedCatalog;
use crate::model_reconcile_lock::ModelReconcileLock;
use crate::model_write_fields::access::ModelWriteAccess;
use crate::team_fields::rows::TeamObjectCache;
use crate::team_model_cleanup::deployments::DeploymentRows;
use crate::team_models::store::TeamModelStore;

// SPECIAL_MODEL_INFO_PARAMS: the prices Deployment.__init__ mirrors from litellm_params onto model_info
pub const MIRRORED_PRICING_FIELDS: [&str; 7] = [
    "input_cost_per_token",
    "output_cost_per_token",
    "input_cost_per_character",
    "output_cost_per_character",
    "cache_read_input_token_cost",
    "cache_creation_input_token_cost",
    "tiered_pricing",
];

// A LiteLLM_ProxyModelTable row as the update paths judge it: params stay as stored, encrypted values included.
#[serde_as]
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct StoredDeployment {
    pub model_id: String,
    pub model_name: String,
    pub litellm_params: JsonObject,
    #[serde_as(as = "DefaultOnNull")]
    #[serde(default)]
    pub model_info: JsonObject,
    #[serde(default)]
    pub blocked: bool,
}

// updateDeployment: the raw patch bodies, with explicit nulls kept so the clear loops can see them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct UpdateDeployment {
    #[serde(default)]
    pub model_name: Option<String>,
    #[serde(default)]
    pub litellm_params: Option<JsonObject>,
    #[serde(default)]
    pub model_info: Option<JsonObject>,
    #[serde(default)]
    pub blocked: Option<bool>,
}

// PrismaCompatibleUpdateDBModel: both blobs serialized, blocked only when the patch sets it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedUpdate {
    pub model_name: String,
    pub litellm_params: String,
    pub model_info: String,
    pub blocked: Option<bool>,
}

// The row writes _add_model_to_db and update_db_model make, behind a port so a test injects failures.
#[async_trait]
pub trait ModelTable: Send + Sync {
    async fn create(
        &self,
        model: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError>;

    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError>;
}

// _add_model_to_db's slot: the capability-init transaction wins over the plain table when a create carries one.
pub struct ModelWriter<'model> {
    pub table: &'model dyn ModelTable,
    pub slot: Option<&'model dyn ModelTable>,
    pub cipher: &'model DbCipher,
    pub new_master_key: Option<&'model SecretString>,
    pub actor: Option<&'model str>,
}

// Everything the team assignment helpers reach: the append store, the deployment scan, team access and the cache.
pub struct TeamAssignment<'team, S: TeamModelStore + ?Sized> {
    pub store: Option<&'team S>,
    pub deployments: Option<&'team dyn DeploymentRows>,
    pub access: Option<&'team TeamAccess>,
    pub cache: &'team dyn TeamObjectCache,
    pub caller: &'team TeamCaller,
}

// The row writer plus the authorization port update_team_model_in_db runs before touching anything.
pub struct TeamUpdateContext<'writer, 'access> {
    pub writer: &'writer dyn ModelTable,
    pub model_write: &'writer ModelWriteAccess<'access>,
}

// The live cost map, the loaded catalog and the PTU flag update_db_model reads.
pub struct PatchSources<'sources> {
    pub cipher: &'sources DbCipher,
    pub live: &'sources dyn LiveCostMap,
    pub loaded: &'sources (dyn LoadedCatalog + Send + Sync),
    pub attribution: &'sources dyn PtuAttribution,
}

// Prisma's transaction handle, the config sync publication and the eviction delete_team_models orders.
pub struct DeleteEffects<'effects> {
    pub deletion: &'effects dyn TeamDeletion,
    pub publisher: &'effects dyn ConfigChangePublisher,
    pub lock: &'effects ModelReconcileLock,
    pub eviction: &'effects dyn ModelEviction,
}

#[async_trait]
pub trait TeamDeletion: Send + Sync {
    async fn delete_team_rows(
        &self,
        team_ids: &[String],
    ) -> Result<Vec<String>, ModelTeamAssignmentError>;
}

#[async_trait]
pub trait ConfigChangePublisher: Send + Sync {
    async fn publish(&self, object_type: &str) -> Result<(), ModelTeamAssignmentError>;
}

// The auto-router catalog and the live router, which a route evicts deleted models from while it holds the reconcile lock
pub trait ModelEviction: Send + Sync {
    fn remove_catalog_entries(&self, model_ids: &BTreeSet<String>);

    fn delete_deployment(&self, model_id: &str);
}
