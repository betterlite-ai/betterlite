use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_common_checks::context::ResourceGrantPort;
use betterlite_auth::auth_common_checks::denial::proxy_exception;
use betterlite_auth::auth_read::adapter::AuthReadAdapter;
use betterlite_auth::auth_read::table::{AuthReadError, ReadContext};
use betterlite_auth::auth_resource_grants::postgres::open_grant_rows;
use betterlite_auth::auth_resource_grants::rows::{ObjectPermissionTable, RowError};
use betterlite_auth::auth_resource_grants::vector_store::{
    ObjectPermissionRows as _, VectorStoreCheckError, VectorStoreLookupFailure,
    can_object_call_vector_stores, rag_query_vector_store_id,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::own_grant_view;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_error_types::{ProxyErrorTypes, VectorStoreObject};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::read_context::session_fault;
use crate::state::health::lookup::tracked_lookup;

pub(super) struct ObjectPermissions {
    pub(super) stores: Option<RoutedStores>,
    pub(super) reads: ReadContext,
}

#[async_trait]
impl ResourceGrantPort for ObjectPermissions {
    async fn check_vector_stores(
        &self,
        body: &JsonObject,
        token: Option<&UserAPIKeyAuth>,
        team: Option<&LiteLLMTeamTable>,
    ) -> Result<(), VectorStoreCheckError> {
        let Some(stores) = self.stores.as_ref() else {
            return Ok(());
        };
        let Some(store_id) = rag_query_vector_store_id(&projected_body(body)) else {
            return Ok(());
        };
        let store_ids = [store_id];
        let key_permission = token.and_then(|key| own_grant_view(key).object_permission_id);
        let team_permission = team.and_then(|row| row.fields.object_permission_id.as_deref());
        // The shared vector_store_access_check skips missing rows. Here a revoked grant must deny access.
        for (object, reference) in [
            (VectorStoreObject::Key, key_permission),
            (VectorStoreObject::Team, team_permission),
        ] {
            if let Some(permission_id) = reference {
                let row = permission_row(&stores.writer, permission_id, &self.reads)
                    .await?
                    .ok_or_else(|| missing_permission(object))?;
                can_object_call_vector_stores(object, &store_ids, Some(&row))?;
            }
        }
        Ok(())
    }
}

fn missing_permission(object: VectorStoreObject) -> VectorStoreCheckError {
    let denial = proxy_exception(
        "The referenced vector store permission is missing".to_owned(),
        ProxyErrorTypes::vector_store_access_denied_for(object).to_string(),
        Some("vector_store".to_owned()),
        401,
    );
    VectorStoreCheckError::Denied(Box::new(denial))
}

async fn permission_row(
    writer: &PostgresStore,
    object_permission_id: &str,
    context: &ReadContext,
) -> Result<Option<LiteLLMObjectPermissionTable>, VectorStoreLookupFailure> {
    let failure = |error| VectorStoreLookupFailure {
        source: Box::new(AuthReadError::<RowError>::Lookup(error)),
    };
    let read = async {
        let session = writer
            .session()
            .await
            .map_err(|error| failure(DbLookupError::Database(session_fault(&error))))?;
        let rows = open_grant_rows(
            Arc::new(session),
            ObjectPermissionTable,
            AuthReadAdapter::ObjectPermission,
            ReadContext {
                default_deadline_seconds: context.default_deadline_seconds,
                tracker: Arc::clone(&context.tracker),
                tasks: context.tasks.clone(),
            },
        );
        rows.by_id(object_permission_id).await
    };
    tracked_lookup(context, "object_permission", read)
        .await
        .map_err(|deadline| failure(DbLookupError::Deadline(deadline)))?
}

// the row projection's own JSON type, converted once per call so the request keeps its map type
fn projected_body(body: &JsonObject) -> BTreeMap<String, JsonData> {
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
        Json::Object(fields) => JsonData::Object(projected_body(fields)),
    }
}
