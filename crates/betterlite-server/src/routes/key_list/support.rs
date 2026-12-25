use std::future::Future;
use std::sync::Arc;

use axum::Json;
use axum::extract::Extension;
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_credentials::catalog::{CredentialCatalog, DeploymentRow};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::key_list::error::http_exception;
use betterlite_server_management::key_list::query::QueryIssue;
use indexmap::IndexMap;
use serde::Serialize;
use tokio_util::task::TaskTracker;

use crate::auth::auth_identity::AuthContext;
use crate::error_handlers::handlers::proxy_exception_response;
use crate::error_handlers::request::{ErrorRequest, ProxyFailure};
use crate::management_effects::wrapper::{
    ManagementCall, ManagementFailure, NoEffects, default_management_auth,
    management_endpoint_wrapper, no_effect_deps,
};
use crate::state::ServerState;
use crate::state::entity_model_access::content::production_rule;
use betterlite_logging::logging_metadata::exception::failure_facts;

// the request facts the local exception handler needs, the same ones LiteLLM's FastAPI handler reads
#[derive(Clone, Copy)]
pub(super) struct RouteRequest<'request> {
    pub method: &'request Method,
    pub path: &'request str,
    pub headers: &'request HeaderMap,
}

// FastAPI rejects a malformed query before the endpoint runs, so the wrapper never sees it
#[cfg_attr(test, mutants::skip)]
pub(super) fn validation_response(detail: Vec<QueryIssue>) -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        Json(DetailBody { detail }),
    )
        .into_response()
}

// the canonical ProxyException handler the other routes answer through
#[cfg_attr(test, mutants::skip)]
pub(super) fn failure_response(
    state: &Arc<ServerState>,
    request: RouteRequest<'_>,
    exception: &ProxyException,
) -> Response {
    proxy_exception_response(
        ErrorRequest {
            method: request.method,
            path: request.path,
            headers: request.headers,
            span: None,
            span_logger: None,
            otel_v2: false,
            notices: state.proxy_diagnostics.notices.as_ref(),
            include_call_id_in_error_body: state
                .config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
        },
        ProxyFailure::Exception(exception),
    )
}

// the wrapper's auth: the caller's resolved key, or LiteLLM's bare auth when the middleware left none
#[cfg_attr(test, mutants::skip)]
fn management_auth(
    state: &Arc<ServerState>,
    request: RouteRequest<'_>,
    source_key: Option<&UserAPIKeyAuth>,
) -> Result<UserAPIKeyAuth, Box<Response>> {
    match default_management_auth(source_key) {
        Ok(auth) => Ok(auth),
        Err(error) => {
            let exception = http_exception(format!("Authentication Error, {error}"), 500);
            Err(Box::new(failure_response(state, request, &exception)))
        }
    }
}

// B865's wrapper around one key-list handler: no alert, no span and no cached key, as the decorator runs with defaults
#[cfg_attr(test, mutants::skip)]
pub(super) async fn manage<R, Body, Fut>(
    state: &Arc<ServerState>,
    caller: Option<&Extension<AuthContext>>,
    request: RouteRequest<'_>,
    function_name: &'static str,
    body: Body,
) -> Result<R, Box<Response>>
where
    R: Serialize + Send + Sync,
    Body: FnOnce(UserAPIKeyAuth) -> Fut + Send,
    Fut: Future<Output = Result<R, Box<ProxyException>>> + Send,
{
    let source_key = caller.and_then(|extension| extension.0.principal.source_key.0.clone());
    let auth = management_auth(state, request, source_key.as_ref())?;
    let limits = ApiLimits::default();
    let body_settings = RequestBodySettings::default();
    let effects = NoEffects;
    let deps = no_effect_deps(&body_settings, &limits, &effects, &auth);
    let call = ManagementCall {
        function_name,
        request_kwargs: JsonObject::new(),
        data: None,
        user_api_key_dict: source_key.as_ref(),
        parent_otel_span: None,
        http_request: None,
    };
    let body_auth = auth.clone();
    let wrapped =
        management_endpoint_wrapper::<R, ProxyException, _, NoEffects, NoEffects, NoEffects>(
            call,
            deps,
            async move {
                body(body_auth).await.map_err(|error| ManagementFailure {
                    exception: failure_facts(
                        "ProxyException",
                        error.message.clone(),
                        error.code.parse().ok(),
                    ),
                    error: *error,
                })
            },
        );
    // the wrapper future is past clippy's size limit, so it lives on the heap here
    match Box::pin(wrapped).await {
        Ok(response) => Ok(response),
        Err(exception) => Err(Box::new(failure_response(state, request, &exception))),
    }
}

// an empty catalog: the key-list routes need only the team lookup production_rule builds
struct NoCatalog;

#[cfg_attr(test, mutants::skip)]
impl CredentialSource for NoCatalog {
    type Error = ProxyException;

    fn credentials_with_provider(
        &self,
        _model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
    }
}

#[cfg_attr(test, mutants::skip)]
impl CredentialCatalog for NoCatalog {
    fn model_names(&self, _team_id: Option<&str>) -> Result<Vec<String>, ProxyException> {
        Ok(Vec::new())
    }

    fn model_access_groups(&self) -> Result<IndexMap<String, Vec<String>>, ProxyException> {
        Ok(IndexMap::new())
    }

    fn deployments(&self) -> Result<Vec<DeploymentRow>, ProxyException> {
        Ok(Vec::new())
    }

    fn resolved_model_info(&self, _model_id: &str) -> Result<Option<JsonObject>, ProxyException> {
        Ok(None)
    }
}

// the proxy's request-local team lookup, built by the same production rule the inference routes use
#[cfg_attr(test, mutants::skip)]
pub(super) fn team_lookup(
    state: &Arc<ServerState>,
    auth: &UserAPIKeyAuth,
) -> Result<Arc<TeamLookup>, Box<ProxyException>> {
    let rule = production_rule(state, auth, &TaskTracker::new(), None::<&NoCatalog>)?;
    let Some(teams) = rule.teams.clone() else {
        return Err(Box::new(http_exception(
            String::from("Authentication Error, Database not connected"),
            500,
        )));
    };
    Ok(teams)
}
