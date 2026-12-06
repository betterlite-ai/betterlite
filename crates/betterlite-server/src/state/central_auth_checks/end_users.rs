use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::central_auth_checks::error::CentralChecksError;
use betterlite_auth::central_auth_checks::input::EndUserIdResolution;
use betterlite_logging::end_user::extraction::{IdSettings, request_end_user_id};
use betterlite_models::model_registration::JsonObject;
use http::HeaderMap;
use tokio_util::task::TaskTracker;

use crate::auth::end_user_identity::{ResolveCall, installed_for, resolve_id};
use crate::state::ServerState;

// B880's extraction and validation, over the end-user slot's settings and the shared resolver
pub(super) struct ProductionEndUsers {
    pub(super) state: Arc<ServerState>,
    pub(super) tasks: TaskTracker,
    pub(super) rows: Option<Arc<DatabaseEndUsers>>,
}

#[async_trait]
impl EndUserIdResolution for ProductionEndUsers {
    fn raw_id(&self, body: &JsonObject, headers: &HeaderMap) -> Option<String> {
        let slot = &self.state.end_user_identity;
        let settings = IdSettings {
            request_headers: &slot.request_headers,
            validate_end_user_id_in_db: slot.validate_end_user_id_in_db,
        };
        request_end_user_id(body, Some(headers), &settings)
    }

    async fn resolve(
        &self,
        raw: Option<&str>,
        key_end_user_budget_id: Option<&str>,
    ) -> Result<Option<String>, CentralChecksError> {
        let state = Arc::clone(&self.state);
        let tasks = self.tasks.clone();
        let call = ResolveCall {
            installed: None,
            // no database client is LiteLLM's prisma_client None, where the supplied id passes through
            database: self.rows.is_some(),
            state: Some(&state),
            tasks: Some(&tasks),
        };
        let production_resolver = installed_for(&call).await;
        resolve_id(
            call,
            production_resolver.as_deref(),
            raw,
            key_end_user_budget_id,
        )
        .await
        .map_err(CentralChecksError::Proxy)
    }
}
