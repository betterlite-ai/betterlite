use crate::auth::auth_admission::install::{AdmissionFacts, install_rule};
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_admission::{prefetched, stage_input};
use crate::auth::auth_identity::{StageFailure, StageInput};
use crate::auth::master_database_auth;
use crate::auth::route_match::decoded_route_path;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::InternalAdmission;
use async_trait::async_trait;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, Request, Uri};
use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_route_patterns::canonical::{RequestRouteSource, get_request_route};
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::{MasterKeyResolver, PresentedCredential};
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
pub struct Job<'request> {
    pub key_hash: &'request SecretString,
    pub request_data: JsonObject,
    pub uri: &'request Uri,
    pub headers: &'request HeaderMap,
    pub bytes: &'request [u8],
    // request.state.budget_reservation: the admission stamps the reservation it makes here
    pub reservation: ReservationSlot<ReservationHandle>,
}
#[derive(Debug)]
pub struct Authorized {
    pub token: UserAPIKeyAuth,
    pub principal: Option<AuthContext>,
}
#[derive(Debug, thiserror::Error)]
#[error("internal job authentication failed")]
pub struct InternalJobError {
    pub(crate) failure: Box<StageFailure>,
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
        && let Some(recovered) = port
            .admit(&mut token, state, &route, &request_data, &job.reservation)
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
    let principal = job_principal(state, job.uri, job.headers, &token)?;
    Ok(Authorized {
        token,
        principal: Some(principal),
    })
}

// _resolve_request_principal over the job's own request, which a recovered key has not run yet
pub(crate) fn job_principal(
    state: &Arc<ServerState>,
    uri: &Uri,
    headers: &HeaderMap,
    token: &UserAPIKeyAuth,
) -> Result<AuthContext, InternalJobError> {
    let principal_request = PrincipalRequest {
        peer: None,
        scheme: uri.scheme_str().unwrap_or("http"),
        headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    };
    state
        .virtual_key_auth
        .principal
        .project(&principal_request, token)
        .map_err(|_error| InternalJobError {
            failure: Box::new(StageFailure::Unhandled),
        })
}

async fn resolve_identity(
    state: &Arc<ServerState>,
    job: &Job<'_>,
    route: &str,
) -> Result<(Arc<dyn MasterKeyResolver>, JsonObject, UserAPIKeyAuth), InternalJobError> {
    let Some(resolver) = master_database_auth::resolver_for(state).await else {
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
// _authorize_authenticated_request with force_virtual_key_checks=True and api_key the key hash
pub struct ProductionAdmission;

#[async_trait]
impl InternalAdmission for ProductionAdmission {
    async fn admit(
        &self,
        auth: &mut UserAPIKeyAuth,
        state: &Arc<ServerState>,
        route: &str,
        request_data: &JsonObject,
        reservation: &ReservationSlot<ReservationHandle>,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        let rule = Box::pin(admit_job(state, auth, route, request_data, reservation)).await?;
        let Some(applied) = rule
            .applied
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        else {
            return Ok(None);
        };
        if rule.recovered.load(Ordering::Acquire) {
            return Ok(Some(applied));
        }
        *auth = applied;
        Ok(None)
    }
}

async fn admit_job(
    state: &Arc<ServerState>,
    auth: &UserAPIKeyAuth,
    route: &str,
    request_data: &JsonObject,
    reservation: &ReservationSlot<ReservationHandle>,
) -> Result<Arc<AuthAdmissionRule>, StageFailure> {
    let bytes = Bytes::new();
    let mut request = Request::new(Body::empty());
    *request.method_mut() = Method::POST;
    *request.uri_mut() = route.parse().unwrap_or_else(|_error| Uri::from_static("/"));
    request.extensions_mut().insert(Arc::clone(state));
    request.extensions_mut().insert(reservation.clone());
    let (parts, body) = request.into_parts();
    let context = super::lifecycle::context(state, &parts, auth);
    let mut staged_request = Request::from_parts(parts, body);
    install_rule(
        &mut staged_request,
        AdmissionFacts {
            token: auth,
            context: &context,
            bytes: &bytes,
            master: state.config.general_settings.master_key.as_ref(),
            force_virtual_key_checks: true,
            stage_loop: false,
            api_key: SecretString::from(
                key_identity(auth).token_hash.unwrap_or_default().to_owned(),
            ),
            cli_model: state.shared.cli.user_model.clone(),
        },
    )
    .await?;
    let input = stage_input(&staged_request, Some(&context), Some(&bytes))?;
    let StageInput::AuthAdmission(mut admission) = input else {
        return Err(StageFailure::Unhandled);
    };
    admission.body = request_data.clone();
    prefetched(admission).await?;
    staged_request
        .extensions()
        .get::<Arc<AuthAdmissionRule>>()
        .cloned()
        .ok_or(StageFailure::Unhandled)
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
