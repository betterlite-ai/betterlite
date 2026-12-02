use crate::auth::auth_identity::{AuthContext, StageFailure};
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
pub struct CustomRequest<'request> {
    pub headers: &'request HeaderMap,
    pub route: &'request str,
    pub body: &'request JsonObject,
    pub api_key: Option<&'request SecretString>,
}
#[async_trait]
pub trait CustomAuth: Send + Sync {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure>;
}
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
        Ok(AuthContext {
            principal: resolve_request_principal(request, auth),
        })
    }
}
#[async_trait]
pub trait InternalAdmission: Send + Sync {
    async fn admit(
        &self,
        auth: &UserAPIKeyAuth,
        route: &str,
        request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure>;
}
pub trait IdentitySeal: Send + Sync {
    fn seal(&self, _auth: &UserAPIKeyAuth, _model: Option<&str>) {}
}
pub struct NoIdentitySeal;
impl IdentitySeal for NoIdentitySeal {}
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
