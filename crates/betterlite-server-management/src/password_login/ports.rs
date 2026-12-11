use super::error::LoginError;
use crate::user_bulk_create::key::KeyOperation;
use async_trait::async_trait;
use betterlite_auth::sso_types::identity::LoginMethod;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use secrecy::SecretString;
use serde::Serialize;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize)]
pub struct SessionRequest {
    pub request_type: KeyOperation,
    pub llm_router: Option<()>,
    pub models: Vec<String>,
    pub aliases: BTreeMap<String, String>,
    pub config: BTreeMap<String, String>,
    pub user_id: String,
    pub user_role: Option<String>,
    pub duration: String,
    #[serde(with = "rust_decimal::serde::float_option")]
    pub key_max_budget: Option<Decimal>,
    pub team_id: &'static str,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    pub spend: Decimal,
    pub metadata: Option<PasswordMetadata>,
    pub allowed_routes: Option<Vec<&'static str>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PasswordMetadata {
    pub login_method: LoginMethod,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password_reset_required: Option<bool>,
}

// The host adapts this request to B893's key-only generator, without importing the server into management.
#[async_trait]
pub trait SessionIssuer: Send + Sync {
    async fn create(&self, request: &SessionRequest) -> Result<SecretString, LoginError>;
}

#[async_trait]
pub trait LoginRows: Send + Sync {
    async fn find_email(&self, email: &str) -> Result<Option<LiteLLMUserTable>, LoginError>;
    async fn rehash(&self, user_id: &str, password: &SecretString) -> Result<(), LoginError>;
    async fn stamp(
        &self,
        user_id: &str,
        now: DateTime<Utc>,
        breached: bool,
    ) -> Result<(), LoginError>;
}
