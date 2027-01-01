use crate::auth::auth_admission::install::{AdmissionFacts, install_rule};
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_admission::{prefetched, stage_input};
use crate::auth::auth_identity::{StageFailure, StageInput};
use crate::auth::master_database_auth;
use crate::auth::route_match::decoded_route_path;
use crate::spend::callbacks::reservation::handle_from_metadata;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::{InternalAdmission, ProjectionError};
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
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::auth_context::AuthContext;
use chrono::Utc;
use opentelemetry::Context;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};
pub struct Job<'request> {
    pub key_hash: &'request SecretString,
    pub request_data: JsonObject,
    pub uri: &'request Uri,
    pub headers: &'request HeaderMap,
    pub bytes: &'request [u8],
}
// the metadata key the spend callback reads a stamped reservation from
const RESERVATION_KEY: &str = "user_api_key_budget_reservation";

// the Request.client host a caller such as Lens puts in the context around authorize, since Job has no field for it
#[derive(Clone)]
pub struct JobClient(pub String);

#[derive(Debug)]
pub struct Authorized {
    pub token: UserAPIKeyAuth,
    pub principal: Option<AuthContext>,
    // request.state.budget_reservation: the admission's reservation, for the caller to release when no callback took it
    pub reservation: Option<ReservationHandle>,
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
        && let Some(mut recovered) = port
            .admit(&mut token, state, &route, &request_data)
            .await
            .map_err(|failure| InternalJobError {
                failure: Box::new(failure),
            })?
    {
        let reservation = stamped_reservation(&mut recovered)?;
        return Ok(Authorized {
            token: recovered,
            principal: None,
            reservation,
        });
    }
    seed_request_destinations(
        state.auth_admission.destinations.as_deref(),
        &token,
        Some(job.headers),
    );
    *request_identity(&mut token).route = Some(route);
    let client = Context::map_current(|context| context.get::<JobClient>().cloned());
    let principal = project_principal(
        state,
        &token,
        client.as_ref().map(|held| held.0.as_str()),
        job.uri.scheme_str().unwrap_or("http"),
        job.headers,
    )
    .map_err(|_error| InternalJobError {
        failure: Box::new(StageFailure::Unhandled),
    })?;
    let reservation = stamped_reservation(&mut token)?;
    Ok(Authorized {
        token,
        principal: Some(principal),
        reservation,
    })
}

// A recovered key needs the same network policy when the chat runner projects it later.
pub(crate) fn project_principal(
    state: &ServerState,
    token: &UserAPIKeyAuth,
    peer: Option<&str>,
    scheme: &str,
    headers: &HeaderMap,
) -> Result<AuthContext, ProjectionError> {
    let request = PrincipalRequest {
        peer,
        scheme,
        headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    };
    state.virtual_key_auth.principal.project(&request, token)
}

// the admission stamps its reservation on the key, so the handle is rebuilt from that stamp as the spend callback rebuilds it
fn stamped_reservation(
    token: &mut UserAPIKeyAuth,
) -> Result<Option<ReservationHandle>, InternalJobError> {
    let identity = request_identity(token);
    let Some(payload) = identity.reservation.as_ref() else {
        return Ok(None);
    };
    let stamped = serde_json::to_string(payload)
        .and_then(|text| serde_json::from_str::<Json>(&text))
        .map_err(|error| {
            tracing::error!(%error, "the internal job's budget reservation could not be read back");
            InternalJobError {
                failure: Box::new(StageFailure::Unhandled),
            }
        })?;
    let metadata = JsonObject::from([(RESERVATION_KEY.to_owned(), stamped)]);
    Ok(handle_from_metadata(&metadata))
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
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        let rule = Box::pin(admit_job(state, auth, route, request_data)).await?;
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
) -> Result<Arc<AuthAdmissionRule>, StageFailure> {
    let bytes = Bytes::new();
    let mut request = Request::new(Body::empty());
    *request.method_mut() = Method::POST;
    *request.uri_mut() = route.parse().unwrap_or_else(|_error| Uri::from_static("/"));
    request.extensions_mut().insert(Arc::clone(state));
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
