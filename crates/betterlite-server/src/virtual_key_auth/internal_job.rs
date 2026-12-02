use crate::auth::auth_identity::{AuthContext, StageFailure};
use crate::auth::master_database_auth;
use crate::auth::route_match::decoded_route_path;
use crate::state::ServerState;
use axum::http::{HeaderMap, Uri};
use betterlite_auth::auth_admission::destinations::seed_request_destinations;
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_key_validation::ValidationFailure;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::auth_route_patterns::canonical::{RequestRouteSource, get_request_route};
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::model_registration::JsonObject;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;
pub(crate) struct Job<'request> {
    pub key_hash: &'request SecretString,
    pub request_data: JsonObject,
    pub uri: &'request Uri,
    pub headers: &'request HeaderMap,
    pub bytes: &'request [u8],
}
#[derive(Debug)]
pub(crate) struct Authorized {
    pub token: UserAPIKeyAuth,
    pub principal: Option<AuthContext>,
}
pub(crate) async fn authorize(
    state: &Arc<ServerState>,
    master: &SecretString,
    job: Job<'_>,
) -> Result<Authorized, StageFailure> {
    let Job {
        key_hash,
        request_data,
        uri,
        headers,
        bytes,
    } = job;
    let Some(resolver) = master_database_auth::resolver_for(state) else {
        let source = AuthFailure::Other {
            message: "No connected db.".to_owned(),
            param: None,
        };
        return Err(denied(request_data, source));
    };
    let identity = match resolver.resolve(key_hash.expose_secret()).await {
        Ok(identity) => identity,
        Err(source) => return Err(denied(request_data, source)),
    };
    let decoded = decoded_route_path(uri.path());
    let url_path = decoded.as_deref().unwrap_or_else(|| uri.path());
    let route = get_request_route(&RequestRouteSource {
        scope: Ok(None),
        url_path,
    });
    super::preflight(super::Preflight {
        state: state.as_ref(),
        route: &route,
        headers,
        body: &request_data,
        bytes,
    })?;
    let request = MasterDatabaseRequest {
        presented: PresentedCredential::Text(key_hash.clone()),
        is_master_key_valid: false,
        resolved_token: Some(identity),
        request_data,
        route: route.clone(),
        start_time: Utc::now().fixed_offset(),
        parent_otel_span: None,
        end_user_params: EndUserParams::default(),
        end_user_object: None,
    };
    let outcome = master_database_auth::resolve(state, Some(resolver), request, master).await?;
    let mut token = outcome.token;
    *request_identity(&mut token).reservation = None;
    if let Some(port) = state.virtual_key_auth.internal_admission.as_deref()
        && let Some(recovered) = port.admit(&token, &route, &outcome.request_data).await?
    {
        return Ok(Authorized {
            token: recovered,
            principal: None,
        });
    }
    seed_request_destinations(
        state.auth_admission.destinations.as_deref(),
        &token,
        Some(headers),
    );
    *request_identity(&mut token).route = Some(route);
    let principal_request = PrincipalRequest {
        peer: None,
        scheme: uri.scheme_str().unwrap_or("http"),
        headers,
        trusted_proxy_ranges: state.trusted_network.settings.trusted_proxy_ranges.as_ref(),
    };
    let principal = state
        .virtual_key_auth
        .principal
        .project(&principal_request, &token)
        .map_err(|_error| StageFailure::Unhandled)?;
    Ok(Authorized {
        token,
        principal: Some(principal),
    })
}
fn denied(request_data: JsonObject, source: AuthFailure) -> StageFailure {
    StageFailure::ResolvedKey(Box::new(ValidationFailure {
        source: Box::new(source),
        identity: None,
        request_data,
    }))
}
