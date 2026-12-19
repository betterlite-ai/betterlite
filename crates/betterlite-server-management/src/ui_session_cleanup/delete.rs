use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_db::budget_permission_rows::JsonData;

use super::error::SessionDeletionError;
use super::ports::{SessionDeletion, VerificationTokenDeleter};
use crate::key_delete::caller::DeleteCaller;
use crate::key_delete::ports::{KeyDeleteTables, KeyGroupSync, KeyInvalidation};
use crate::key_delete::service::KeyDeleteService;
use crate::proxy_request_contracts::key::KeyRequest;

// B777's delete_verification_tokens; the auth cache it evicts through is the invalidation port
pub struct KeyDeleteDeletion<'deps> {
    pub tables: &'deps dyn KeyDeleteTables,
    pub jwt: &'deps dyn JwtMappingSource,
    pub invalidation: &'deps dyn KeyInvalidation,
    pub groups: &'deps dyn KeyGroupSync,
}

#[async_trait]
impl VerificationTokenDeleter for KeyDeleteDeletion<'_> {
    async fn delete(
        &self,
        tokens: &[String],
        caller: &DeleteCaller,
        litellm_changed_by: Option<&str>,
    ) -> Result<SessionDeletion, SessionDeletionError> {
        let request = KeyRequest {
            keys: Some(tokens.to_vec()),
            key_aliases: None,
        };
        let service = KeyDeleteService {
            tables: self.tables,
            jwt: self.jwt,
            invalidation: self.invalidation,
            groups: self.groups,
        };
        let outcome = service
            .delete(&request, caller, litellm_changed_by)
            .await
            .map_err(SessionDeletionError::Delete)?;
        let response = serde_json::to_value(&outcome.response)
            .and_then(serde_json::from_value::<JsonData>)
            .map_err(SessionDeletionError::Response)?;
        Ok(SessionDeletion {
            response,
            rows: outcome.rows,
        })
    }
}
