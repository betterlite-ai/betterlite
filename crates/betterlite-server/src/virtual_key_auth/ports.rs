use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::master_database_auth;
use crate::state::ServerState;
use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use betterlite_auth::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::request_state::{ReceivedClock, RequestTelemetry};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::spend_counter_batch::scope::{SpendCounterScope, SpendCounterScopeGuard};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use opentelemetry::Context;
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
pub(crate) trait CustomAuth: Send + Sync {
    async fn authenticate(&self, request: CustomRequest<'_>) -> Result<JsonData, AuthFailure>;
}
#[async_trait]
pub(crate) trait PostCustomAuth: Send + Sync {
    async fn check(
        &self,
        auth: UserAPIKeyAuth,
        request: CustomRequest<'_>,
    ) -> Result<UserAPIKeyAuth, AuthFailure>;
}
#[derive(Debug, thiserror::Error)]
#[error("the request principal could not be projected")]
pub(crate) struct ProjectionError;
pub(crate) trait PrincipalProjection: Send + Sync {
    fn project(
        &self,
        request: &PrincipalRequest<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AuthContext, ProjectionError>;
}
pub(crate) struct RequestPrincipal;
impl PrincipalProjection for RequestPrincipal {
    fn project(
        &self,
        request: &PrincipalRequest<'_>,
        auth: &UserAPIKeyAuth,
    ) -> Result<AuthContext, ProjectionError> {
        if let Some(master) = master_database_auth::master_context(auth) {
            return Ok(master);
        }
        Ok(AuthContext {
            principal: resolve_request_principal(request, auth),
        })
    }
}
#[async_trait]
pub(crate) trait InternalAdmission: Send + Sync {
    async fn admit(
        &self,
        auth: &mut UserAPIKeyAuth,
        state: &Arc<ServerState>,
        route: &str,
        request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure>;
}
pub(crate) trait IdentitySeal: Send + Sync {
    // the identity baggage the handler runs under once the auth phase closed, None when nothing was seeded
    fn seal(&self, auth: &UserAPIKeyAuth, model: Option<&str>) -> Option<Context>;
}
// one entered auth scope: the context spans opened inside it parent on, and the stamp of a failure that leaves it
pub(crate) trait AuthScope: Send + Sync {
    fn context(&self) -> Context;
    fn fail(&self, raised: Option<&ProxyException>, status: StatusCode);
}
pub(crate) trait AuthScopes: Send + Sync {
    fn enter(&self, route: &str) -> Box<dyn AuthScope + '_>;
}
pub(crate) struct SpendScopes {
    pub(crate) scope: Arc<SpendCounterScope>,
}
impl AuthScope for SpendCounterScopeGuard<'_> {
    fn context(&self) -> Context {
        Context::current()
    }
    fn fail(&self, _raised: Option<&ProxyException>, _status: StatusCode) {}
}
impl AuthScopes for SpendScopes {
    fn enter(&self, _route: &str) -> Box<dyn AuthScope + '_> {
        Box::new(self.scope.enter(None, &BTreeSet::new()))
    }
}
pub(crate) type Clock = Arc<dyn ReceivedClock + Send + Sync>;
pub(crate) type Telemetry = Arc<dyn RequestTelemetry + Send + Sync>;
