use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::ResourceGrantPort;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::table::AuthReadError;
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::{ObjectPermissionTable, RowError};
use betterlite_auth::auth_resource_grants::vector_store::{
    ObjectPermissionRows, VectorStoreCheckError, VectorStoreLookupFailure, VectorStoreRequest,
    vector_store_access_check,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use tokio_util::task::TaskTracker;

use super::read_context::{read_context, session_fault};

// B749's vector store check over one fresh object-permission row read; without a store it skips as LiteLLM's prisma_client None does, and no row read happens until a vector store id and a permission id both exist
pub(super) struct ObjectPermissions {
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) deadline_seconds: f64,
    pub(super) tasks: TaskTracker,
}
#[async_trait]
impl ResourceGrantPort for ObjectPermissions {
    async fn check_vector_stores(
        &self,
        body: &JsonObject,
        token: Option<&UserAPIKeyAuth>,
        team: Option<&LiteLLMTeamTable>,
    ) -> Result<(), VectorStoreCheckError> {
        let Some(store) = self.store.as_ref() else {
            return Ok(());
        };
        let permissions = DeferredPermissions {
            store: Arc::clone(store),
            deadline_seconds: self.deadline_seconds,
            tasks: self.tasks.clone(),
        };
        let projected = database_body(body);
        let request = VectorStoreRequest {
            database: true,
            body: &projected,
            key: token,
            team,
        };
        vector_store_access_check(request, None, &permissions).await
    }
}

// LiteLLM's find_unique runs only after the request names a vector store and the object carries a permission id, so the session opens inside the read
struct DeferredPermissions {
    store: Arc<PostgresStore>,
    deadline_seconds: f64,
    tasks: TaskTracker,
}
#[async_trait]
impl ObjectPermissionRows for DeferredPermissions {
    async fn by_id(
        &self,
        object_permission_id: &str,
    ) -> Result<Option<LiteLLMObjectPermissionTable>, VectorStoreLookupFailure> {
        let session = self
            .store
            .session()
            .await
            .map_err(|error| VectorStoreLookupFailure {
                source: Box::new(AuthReadError::<RowError>::Lookup(DbLookupError::Database(
                    session_fault(&error),
                ))),
            })?;
        let rows = open_grant_rows(
            Arc::new(session),
            ObjectPermissionTable,
            AuthReadAdapter::ObjectPermission,
            read_context(self.deadline_seconds, &self.tasks),
        );
        rows.by_id(object_permission_id).await
    }
}

// the row projection's own JSON type, converted once per call so the request keeps its map type
fn database_body(body: &JsonObject) -> BTreeMap<String, JsonData> {
    body.iter()
        .map(|(key, value)| (key.clone(), json_data(value)))
        .collect()
}
fn json_data(value: &Json) -> JsonData {
    match value {
        Json::Null => JsonData::Null,
        Json::Bool(flag) => JsonData::Bool(*flag),
        Json::Number(number) => JsonData::Number(number.clone()),
        Json::Text(text) => JsonData::String(text.clone()),
        Json::List(items) => JsonData::Array(items.iter().map(json_data).collect()),
        Json::Object(fields) => JsonData::Object(database_body(fields)),
    }
}
