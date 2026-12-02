use async_trait::async_trait;
use axum::http::HeaderMap;
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::auth::auth_identity::{AuthContext, StageFailure};

// The request facts a user-defined auth function reads; the body is the parsed request_data LiteLLM hands it.
pub struct CustomRequest<'request> {
    pub headers: &'request HeaderMap,
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub api_key: Option<&'request SecretString>,
}

// B054 installs this port; the MIT build has no shipped implementation and startup rejects a configured hook.
#[async_trait]
pub trait CustomAuth: Send + Sync {
    // the hook's raw answer, validated as a UserAPIKeyAuth the way the model validator would
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure>;
}

// enable_post_custom_auth_checks runs the validated identity through B054's checks before it is returned.
#[async_trait]
pub trait PostCustomAuth: Send + Sync {
    async fn check(
        &self,
        auth: UserAPIKeyAuth,
        request: CustomRequest<'_>,
    ) -> Result<UserAPIKeyAuth, AuthFailure>;
}

#[derive(Debug, thiserror::Error)]
#[error("the request principal could not be projected")]
pub struct ProjectionError;

// One projection per request from the key the builder already fetched; consumers must deny when it is absent.
pub trait PrincipalProjection: Send + Sync {
    fn project(
        &self,
        request: &PrincipalRequest<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AuthContext, ProjectionError>;
}

pub struct RequestPrincipal;

impl PrincipalProjection for RequestPrincipal {
    fn project(
        &self,
        request: &PrincipalRequest<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AuthContext, ProjectionError> {
        Ok(resolve_request_principal(request, auth))
    }
}

// B855 installs the central admission the internal-job adapter runs with force_virtual_key_checks=true.
#[async_trait]
pub trait InternalAdmission: Send + Sync {
    // the recovered object replaces the job's identity when the exception handler answered for it
    async fn admit(
        &self,
        auth: &UserAPIKeyAuth,
        route: &str,
        request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure>;
}

// B110 owns the identity baggage; until it installs a port the seam is present and silent.
pub trait IdentitySeal: Send + Sync {
    fn seal(&self, _auth: &UserAPIKeyAuth, _model: Option<&str>) {}
}

pub struct NoIdentitySeal;

impl IdentitySeal for NoIdentitySeal {}

// LiteLLM's spend-counter batch scope. The guard closes the batch when it drops, before identity is seeded.
pub trait AuthScopes: Send + Sync {
    fn enter(&self) -> Box<dyn Send + '_>;
}

pub struct SpendScopes {
    scope: SpendCounterScope,
}

impl Default for SpendScopes {
    fn default() -> Self {
        Self {
            scope: SpendCounterScope::default(),
        }
    }
}

impl AuthScopes for SpendScopes {
    fn enter(&self) -> Box<dyn Send + '_> {
        Box::new(self.scope.enter(None, &BTreeSet::new()))
    }
}

pub type Clock = Arc<dyn betterlite_auth::auth_errors::request_state::ReceivedClock + Send + Sync>;

pub type Telemetry =
    Arc<dyn betterlite_auth::auth_errors::request_state::RequestTelemetry + Send + Sync>;
