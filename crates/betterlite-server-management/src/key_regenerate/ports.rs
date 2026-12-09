use std::convert::Infallible;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_repository::decode::TokenDecodeError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use secrecy::SecretString;

use crate::key_create_caller::CreateCaller;
use crate::key_management::error::CaughtFailure;
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::service::{RotationSettings, RotationTime};

#[derive(Debug, thiserror::Error)]
pub enum KeyRowError {
    #[error("the key row could not be read: {0}")]
    Read(#[source] DbError<Infallible>),
    #[error("the stored key row is invalid")]
    Decode(#[source] TokenDecodeError),
}

// The find_unique(where={"token": hashed}) read the route runs before any guard.
#[async_trait]
pub trait KeyRows: Send + Sync {
    async fn find(&self, hashed: &str) -> Result<Option<LiteLLMVerificationToken>, KeyRowError>;
}

// The permission, team and admin facts the two read-only resource gates check.
#[derive(Debug, Clone, Copy)]
pub struct GrantContext<'request> {
    pub permission: Option<&'request JsonData>,
    pub team: Option<&'request TeamFields>,
    pub is_proxy_admin: bool,
}

// B818's MCP, search-tool and vector-store grants, in the order the route runs them.
#[async_trait]
pub trait ResourceGrants: Send + Sync {
    async fn mcp_servers(
        &self,
        permission: Option<&mut JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure>;

    async fn search_tools(&self, grants: GrantContext<'_>) -> Result<(), CaughtFailure>;

    async fn vector_stores(&self, grants: GrantContext<'_>) -> Result<(), CaughtFailure>;
}

// B785's master-key rotation, as regenerate_key_fn's master branch reaches it.
#[async_trait]
pub trait MasterKeyRotation: Send + Sync {
    async fn rotate(
        &self,
        caller: &CreateCaller,
        new_master_key: &SecretString,
    ) -> Result<(), CaughtFailure>;
}

// Everything the route decides before it opens a row; kept apart so a proxy without a database still answers the master branch and the 500.
pub struct EarlyDeps<'deps> {
    pub caller: &'deps CreateCaller,
    pub principal: &'deps Principal,
    pub master: &'deps dyn MasterKeyRotation,
    pub master_key: Option<&'deps str>,
    pub has_database: bool,
}

// The collaborators a row passes through once the database is there; the request body and the target key arrive separately.
pub struct DatabaseDeps<'deps, G: ResourceGrants + ?Sized> {
    pub rows: &'deps dyn KeyRows,
    pub teams: &'deps TeamLookup,
    pub grants: &'deps G,
    pub effects: &'deps dyn RotationEffects,
    pub settings: &'deps RotationSettings<'deps>,
    pub time: &'deps RotationTime<'deps>,
    pub changed_by: Option<&'deps str>,
}

// The typed outcome of one regeneration, so the scheduler can tell a GenerateKeyResponse from anything else.
pub enum Regenerated {
    Typed(Box<GenerateKeyResponse>),
    Untyped,
}
