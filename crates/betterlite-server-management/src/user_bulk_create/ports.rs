use std::collections::BTreeMap;
use std::error::Error;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::key::KeyInput;
use crate::bulk_user_write::error_message::{Failure, error_message};
use crate::member_request_contracts::members::OrganizationMemberAddRequest;

#[derive(Debug, Clone)]
pub struct Identity {
    pub user_id: String,
    pub user_email: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuditRow {
    pub user_id: String,
    #[serde(flatten)]
    pub fields: Payload,
}

#[derive(Deserialize)]
pub struct KeyResponse {
    pub token: SecretString,
}

// Wiring injects B816, B893 and B828 without introducing a dependency from management back to the server.
#[async_trait]
pub trait Collaborators: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn new_id(&self) -> Uuid;
    fn error_kind(error: &Self::Error) -> &str;
    fn http_detail(error: &Self::Error) -> Option<&JsonData>;

    fn failure_message(error: &Self::Error) -> String {
        let text = error.to_string();
        let failure = Self::http_detail(error).map_or(Failure::Other(&text), Failure::Http);
        error_message(&failure)
    }

    async fn users_by_ids(&self, ids: &[String]) -> Result<Vec<Identity>, Self::Error>;
    async fn users_by_emails(
        &self,
        original_emails: &[String],
    ) -> Result<Vec<Identity>, Self::Error>;
    async fn teams(&self, ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, Self::Error>;
    async fn billable_count(&self) -> Result<u64, Self::Error>;
    async fn set_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), Self::Error>;
    async fn generate_key(&self, input: KeyInput<'_>) -> Result<KeyResponse, Self::Error>;
    async fn add_organization(&self, call: OrganizationCall<'_>) -> Result<(), Self::Error>;
    async fn audit_rows(&self, ids: &[String]) -> Result<Vec<AuditRow>, Self::Error>;
}

pub struct OrganizationCall<'call> {
    pub request: OrganizationMemberAddRequest,
    pub path: &'static str,
    pub caller: &'call UserAPIKeyAuth,
}
