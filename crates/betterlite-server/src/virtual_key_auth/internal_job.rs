use crate::auth::auth_identity::StageFailure;
use crate::auth::failures::stage_failure_response;
use crate::auth::master_database_auth;
use crate::auth::route_match::decoded_route_path;
use crate::state::ServerState;
use axum::http::{HeaderMap, Uri};
use axum::response::Response;
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_route_patterns::canonical::{RequestRouteSource, get_request_route};
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::{MasterKeyResolver, PresentedCredential};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
pub struct Job<'request> {
    pub key_hash: &'request SecretString,
    pub request_data: JsonObject,
    pub uri: &'request Uri,
    pub headers: &'request HeaderMap,
    pub bytes: &'request [u8],
}
#[derive(Debug)]
pub struct Authorized {
    pub token: UserAPIKeyAuth,
    pub principal: Option<AuthContext>,
}
#[derive(Debug, thiserror::Error)]
#[error("internal job authentication failed")]
pub struct InternalJobError {
    pub(super) failure: Box<StageFailure>,
}

impl InternalJobError {
    #[must_use]
    pub fn into_response(self) -> Response {
        stage_failure_response(&self.failure)
    }
}

pub async fn authorize(
    state: &Arc<ServerState>,
    master: &SecretString,
    job: Job<'_>,
) -> Result<Authorized, InternalJobError> {
    let decoded = decoded_route_path(job.uri.path());
    let url_path = decoded.as_deref().unwrap_or_else(|| job.uri.path());
    let route = get_request_route(&RequestRouteSource {
        scope: Ok(None),
        url_path,
    });
    let (resolver, request_data, identity) = resolve_identity(state, &job, &route).await?;
    let request = MasterDatabaseRequest {
        presented: PresentedCredential::Text(job.key_hash.clone()),
        is_master_key_valid: false,
        resolved_token: Some(identity),
        request_data,
        route: route.clone(),
        start_time: Utc::now().fixed_offset(),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    };
    let outcome = master_database_auth::resolve(state, Some(resolver), request, master)
        .await
        .map_err(|failure| InternalJobError {
            failure: Box::new(failure),
        })?;
    complete_identity(state, outcome.token, &job, route, outcome.request_data).await
}

async fn complete_identity(
    state: &Arc<ServerState>,
    mut token: UserAPIKeyAuth,
    job: &Job<'_>,
    route: String,
    request_data: JsonObject,
) -> Result<Authorized, InternalJobError> {
    *request_identity(&mut token).reservation = None;
    if let Some(port) = state.virtual_key_auth.internal_admission.as_deref()
        && let Some(recovered) =
            port.admit(&token, &route, &request_data)
                .await
                .map_err(|failure| InternalJobError {
                    failure: Box::new(failure),
                })?
    {
        return Ok(Authorized {
            token: recovered,
            principal: None,
        });
    }
    seed_request_destinations(
        state.auth_admission.destinations.as_deref(),
        &token,
        Some(job.headers),
    );
    *request_identity(&mut token).route = Some(route);
    let principal_request = PrincipalRequest {
        peer: None,
        scheme: job.uri.scheme_str().unwrap_or("http"),
        headers: job.headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    };
    let principal = state
        .virtual_key_auth
        .principal
        .project(&principal_request, &token)
        .map_err(|_error| InternalJobError {
            failure: Box::new(StageFailure::Unhandled),
        })?;
    Ok(Authorized {
        token,
        principal: Some(principal),
    })
}

async fn resolve_identity(
    state: &Arc<ServerState>,
    job: &Job<'_>,
    route: &str,
) -> Result<(Arc<dyn MasterKeyResolver>, JsonObject, UserAPIKeyAuth), InternalJobError> {
    let Some(resolver) = master_database_auth::resolver_for(state) else {
        return Err(denied(
            job.request_data.clone(),
            AuthFailure::Other {
                message: "No connected db.".to_owned(),
                param: None,
            },
        ));
    };
    let identity = resolver
        .resolve(job.key_hash.expose_secret())
        .await
        .map_err(|source| denied(job.request_data.clone(), source))?;
    super::preflight(super::Preflight {
        state: state.as_ref(),
        route,
        headers: job.headers,
        body: &job.request_data,
        bytes: job.bytes,
    })
    .map_err(|failure| InternalJobError {
        failure: Box::new(failure),
    })?;
    Ok((resolver, job.request_data.clone(), identity))
}
fn denied(request_data: JsonObject, source: AuthFailure) -> InternalJobError {
    InternalJobError {
        failure: Box::new(StageFailure::ResolvedKey(Box::new(ValidationFailure {
            source: Box::new(source),
            identity: None,
            request_data,
        }))),
    }
}
