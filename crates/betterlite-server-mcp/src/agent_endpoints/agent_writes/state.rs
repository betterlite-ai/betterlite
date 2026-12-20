use std::sync::Arc;

use axum::body::Body;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_redact::structured::SensitiveDataMasker;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::caller_identity::caller_identity;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_base::json_body::decode_body;
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use serde::de::DeserializeOwned;

use super::error::AgentWriteError;
use super::registry::AgentWriteRegistry;
use super::{AgentWriteStore, ProxyUrls};
use crate::agent_credentials::response::JwtAgentSettings;
use crate::agent_endpoints::agent_listing::error::ListingRefusal;
use crate::agent_endpoints::agent_reads::AgentReads;
use crate::agent_endpoints::agent_reads::features::AgentFeatureGate;
use crate::agent_endpoints::identity_admin::issuers::IdentitySettings;
// ast-grep-ignore: no-long-names - B4781's shared management check keeps its published name
use crate::agent_endpoints::identity_admin::permission::check_agent_management_permission;

// Every dependency of the four routes, built once when the server mounts the agents API.
pub struct AgentWriteState<Store, Reads, Urls, Registry, Features> {
    pub store: Arc<Store>,
    pub reads: Arc<Reads>,
    pub urls: Arc<Urls>,
    pub registry: Arc<Registry>,
    pub features: Arc<Features>,
    pub identity: IdentitySettings,
    pub jwt: JwtAgentSettings,
    pub masker: Arc<SensitiveDataMasker>,
}

impl<Store, Reads, Urls, Registry, Features> Clone
    for AgentWriteState<Store, Reads, Urls, Registry, Features>
{
    fn clone(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            reads: Arc::clone(&self.reads),
            urls: Arc::clone(&self.urls),
            registry: Arc::clone(&self.registry),
            features: Arc::clone(&self.features),
            identity: self.identity.clone(),
            jwt: self.jwt,
            masker: Arc::clone(&self.masker),
        }
    }
}

// The caller facts a route body reads once the prologue passed.
pub(crate) struct RequestFacts {
    pub(crate) user_id: Option<String>,
    pub(crate) request_base_url: String,
    pub(crate) root_path: String,
}

pub(crate) struct Prepared<Body> {
    pub(crate) facts: RequestFacts,
    pub(crate) body: Body,
}

// The caller's UserApiKeyAuth; the auth middleware already put the context on the request.
fn caller_auth(parts: &Parts) -> Result<UserAPIKeyAuth, Box<Response>> {
    let Some(context) = parts.extensions.get::<AuthContext>() else {
        return Err(Box::new(unauthenticated()));
    };
    match default_management_auth(context.principal.source_key.0.as_ref()) {
        Ok(auth) => Ok(auth),
        Err(_error) => Err(Box::new(AgentWriteError::UnreadableCaller.into_response())),
    }
}

// auth first; every route after that reads the body, except DELETE, which has none.
fn authenticated_request(request: Request) -> Result<(Parts, Body, UserAPIKeyAuth), Box<Response>> {
    let (parts, body) = request.into_parts();
    let auth = caller_auth(&parts)?;
    Ok((parts, body, auth))
}

// FastAPI solves the auth dependency, then validates the body, and only then calls the handler's own checks.
pub(crate) async fn route_input<Data, Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    request: Request,
    database_detail: &'static str,
) -> Result<Prepared<Data>, Box<Response>>
where
    Data: DeserializeOwned,
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let (parts, body, auth) = authenticated_request(request)?;
    let bytes = match to_bytes(body, TransportLimits::DEFAULT.body_bytes).await {
        Ok(bytes) => bytes,
        Err(_error) => {
            return Err(Box::new(AgentWriteError::PayloadTooLarge.into_response()));
        }
    };
    let decoded = match decode_body::<Data>(&bytes) {
        Ok(decoded) => decoded,
        Err(error) => return Err(Box::new(error.into_response())),
    };
    let facts = route_checks(state, &parts, &auth, database_detail).await?;
    Ok(Prepared {
        facts,
        body: decoded,
    })
}

// DELETE carries no body parameter, so only the auth dependency runs before the handler's checks.
pub(crate) async fn route_call<Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    request: Request,
    database_detail: &'static str,
) -> Result<RequestFacts, Box<Response>>
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let (parts, _body, auth) = authenticated_request(request)?;
    route_checks(state, &parts, &auth, database_detail).await
}

// The feature check, the admin check and the database check, in LiteLLM's order.
async fn route_checks<Store, Reads, Urls, Registry, Features>(
    state: &AgentWriteState<Store, Reads, Urls, Registry, Features>,
    parts: &Parts,
    auth: &UserAPIKeyAuth,
    database_detail: &'static str,
) -> Result<RequestFacts, Box<Response>>
where
    Store: AgentWriteStore,
    Reads: AgentReads,
    Urls: ProxyUrls,
    Registry: AgentWriteRegistry,
    Features: AgentFeatureGate,
{
    let Some(context) = parts.extensions.get::<AuthContext>() else {
        return Err(Box::new(unauthenticated()));
    };
    if let Err(error) = state.features.check(&context.principal).await {
        return Err(Box::new(ListingRefusal::Feature(error).into_response()));
    }
    // ast-grep-ignore: no-long-names - B4781's shared management check keeps its published name
    if let Err(error) = check_agent_management_permission(auth) {
        return Err(Box::new(error.into_response()));
    }
    if !state.reads.has_database() {
        return Err(Box::new(
            AgentWriteError::NoDatabase {
                detail: database_detail,
            }
            .into_response(),
        ));
    }
    let identity = match caller_identity(&context.principal) {
        Ok(identity) => identity,
        Err(_error) => {
            return Err(Box::new(AgentWriteError::UnreadableCaller.into_response()));
        }
    };
    let root_path = get_request_root_path(&parts.extensions, "");
    let request_base_url = RequestHost::read(&parts.uri, &parts.headers).base_url(&root_path);
    Ok(RequestFacts {
        user_id: identity.user_id,
        request_base_url,
        root_path,
    })
}
