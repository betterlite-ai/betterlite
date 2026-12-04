mod tests;

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::auth_errors::conversion::as_proxy_exception;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::request_form::values::FormParts;
use betterlite_mcp::gateway_dcr::models::is_gateway_dcr_client_id;
use betterlite_mcp::gateway_dcr::ports::{MintProxyCredential, ReloadUser};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::gateway_dcr::subject_token::ExchangeSubjectToken;
use betterlite_mcp::gateway_token::grants::{TokenForm, TokenPorts, aggregate_token};
use betterlite_mcp::gateway_token::introspection::introspect_gateway_token;
use betterlite_mcp::gateway_token::revocation::{RevokeRequest, revoke_refresh_token};
use betterlite_mcp::gateway_token::support::SigningSetup;
use betterlite_mcp::gateway_token::support::reply::{TokenBody, TokenReply};
use betterlite_mcp::registry::servers::{RegistrySettings, ServerRegistry, SharedRegistry};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::session_credentials::resolve_session_signing_keys;
use chrono::Utc;
use secrecy::{ExposeSecret as _, SecretString};

use super::{JwtSigner, OauthRoot, SharedRoot, server_by_name_or_id, single_oauth2_server};
use crate::api::request_form::{
    URLENCODED_FORM_CONTENT_TYPES, last_value, read_form, validation_body,
};
use crate::auth::auth_key_lookup::key_headers::extract_key;
use crate::auth::auth_resource_grants::denial_response;
use crate::mcp::oauth_browser::reply::{append_named, oauth_error_response};
use crate::mcp::oauth_routes::ports::{FlowError, OauthFlows, RequestParts, RouteAuth, TokenArgs};
use crate::mcp::oauth_routes::wire::{flow_reply_response, request_snapshot};
use crate::mcp::oauth_routes::{Detail, text_response};

pub(crate) const TOKEN_PATH: &str = "/token";
pub(crate) const NAMED_TOKEN_PATH: &str = "/{mcp_server_name}/token";
pub(crate) const REVOKE_PATH: &str = "/revoke";
pub(crate) const INTROSPECT_PATH: &str = "/introspect";

const SERVER_NOT_FOUND: &str = "MCP server not found";

// The form parse and FastAPI's required fields, then the gateway client branch or a server exchange.
#[rustfmt::skip]
pub(crate) async fn token_endpoint<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): State<SharedRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>>,
    path: Option<Path<String>>,
    request: Request,
) -> Response
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    let (parts, body) = request.into_parts();
    let snapshot = request_snapshot(&parts);
    let form = match read_form_response(Request::from_parts(parts, body)).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Some(response) = missing_fields(&form, &["grant_type", "client_id"]) {
        return response;
    }
    let server_name = path.map(|Path(name)| name);
    if server_name.is_none() && is_gateway_dcr_client_id(last_value(&form, "client_id")) {
        let grant_type = last_value(&form, "grant_type").unwrap_or_default();
        return token_reply_response(aggregate_reply(&root, &snapshot, &form, grant_type).await);
    }
    token_exchange(&root, &snapshot, &form, server_name.as_deref()).await
}

#[rustfmt::skip]
async fn token_exchange<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    root: &OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    snapshot: &RequestParts,
    form: &FormParts,
    server_name: Option<&str>,
) -> Response
where
    Flows: OauthFlows,
{
    let grant_type = last_value(form, "grant_type").unwrap_or_default();
    let client_id = last_value(form, "client_id").unwrap_or_default();
    let client_ip = snapshot.client_ip.as_deref();
    let mut server = server_by_name_or_id(&root.registry, server_name.unwrap_or(client_id), client_ip).await;
    if server.is_none() && server_name.is_none() {
        server = single_oauth2_server(&root.registry, client_ip).await;
    }
    let Some(server) = server else {
        return server_not_found();
    };
    let client_secret = last_value(form, "client_secret").map(|secret| SecretString::from(secret.to_owned()));
    let reply = root.flows.exchange_token_with_server(TokenArgs {
        request: snapshot,
        server: &server,
        grant_type,
        code: last_value(form, "code"),
        redirect_uri: last_value(form, "redirect_uri"),
        client_id,
        client_secret: client_secret.as_ref(),
        code_verifier: last_value(form, "code_verifier"),
        refresh_token: last_value(form, "refresh_token"),
        scope: last_value(form, "scope"),
        // ast-grep-ignore: no-long-names - the token argument struct carries LiteLLM's keyword name
        client_token_endpoint_auth_method: None,
    }).await;
    match reply {
        Ok(reply) => flow_reply_response(reply),
        Err(error) => flow_error_response(error),
    }
}

#[rustfmt::skip]
pub(crate) async fn revoke_endpoint<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): State<SharedRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>>,
    request: Request,
) -> Response
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    let (parts, body) = request.into_parts();
    let form = match read_form_response(Request::from_parts(parts, body)).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Some(response) = missing_fields(&form, &["token", "client_id"]) {
        return response;
    }
    let request = RevokeRequest {
        token: last_value(&form, "token").unwrap_or_default(),
        client_id: Some(last_value(&form, "client_id").unwrap_or_default()),
    };
    let setup = signing_setup(root.master_key.as_ref(), &root.signing);
    token_reply_response(
        revoke_refresh_token(&request, &setup, &root.guard, &root.cipher, root.clock.now().with_timezone(&Utc)).await,
    )
}

// The virtual-key dependency runs before the form is read, so no key is a 401 even with no body.
#[rustfmt::skip]
pub(crate) async fn introspect_endpoint<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    State(root): State<SharedRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>>,
    request: Request,
) -> Response
where
    Flows: OauthFlows + 'static,
    Signer: JwtSigner + 'static,
    Guard: ClaimBackend + 'static,
    Reload: ReloadUser + 'static,
    Mint: MintProxyCredential + 'static,
    Subject: ExchangeSubjectToken<Context> + Send + Sync + 'static,
    Context: Send + Sync + 'static,
    Auth: RouteAuth + 'static,
{
    let (parts, body) = request.into_parts();
    let snapshot = request_snapshot(&parts);
    let api_key = extract_key(&snapshot.headers).map_or_else(String::new, |key| key.expose_secret().to_owned());
    if let Err(failure) = root.route_auth.authenticate(&snapshot, &api_key, &RequestData::new()).await {
        return denial_response(as_proxy_exception(&failure).exception());
    }
    let form = match read_form_response(Request::from_parts(parts, body)).await {
        Ok(form) => form,
        Err(response) => return response,
    };
    if let Some(response) = missing_fields(&form, &["token"]) {
        return response;
    }
    let setup = signing_setup(root.master_key.as_ref(), &root.signing);
    token_reply_response(
        introspect_gateway_token(
            last_value(&form, "token").unwrap_or_default(),
            &setup,
            &root.reload_user,
            &root.guard,
            root.clock.now().with_timezone(&Utc),
        )
        .await,
    )
}

// The aggregate grant: the request-scoped ports B4676 reads, with a registry snapshot it can hold.
#[rustfmt::skip]
async fn aggregate_reply<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>(
    root: &OauthRoot<Flows, Signer, Guard, Reload, Mint, Subject, Context, Auth>,
    snapshot: &RequestParts,
    form: &FormParts,
    grant_type: &str,
) -> TokenReply
where
    Flows: OauthFlows, Guard: ClaimBackend, Reload: ReloadUser, Mint: MintProxyCredential,
    Subject: ExchangeSubjectToken<Context> + Sync, Context: Sync,
{
    let setup = signing_setup(root.master_key.as_ref(), &root.signing);
    let token_form = TokenForm {
        grant_type: Some(grant_type),
        code: last_value(form, "code"),
        redirect_uri: last_value(form, "redirect_uri"),
        client_id: last_value(form, "client_id"),
        code_verifier: last_value(form, "code_verifier"),
        refresh_token: last_value(form, "refresh_token"),
        resource: last_value(form, "resource"),
        subject_token: last_value(form, "subject_token"),
        subject_token_type: last_value(form, "subject_token_type"),
        requested_token_type: last_value(form, "requested_token_type"),
    };
    let base_url = root.flows.request_base_url(snapshot);
    let registry = registry_snapshot(&root.registry).await;
    let ports = TokenPorts {
        registry: &registry,
        cipher: &root.cipher,
        base_url: &base_url,
        entropy: root.entropy.as_ref(),
        reload_user: &root.reload_user,
        mint_proxy_credential: &root.mint_proxy_credential,
        guard: &root.guard,
        exchange_subject_token: &root.subject_tokens,
        exchange_context: &root.exchange_context,
    };
    aggregate_token(&setup, &token_form, &ports, root.clock.now().with_timezone(&Utc)).await
}

// B4676 holds a &ServerRegistry across awaits, so the live registry is copied out of its lock first.
async fn registry_snapshot(registry: &SharedRegistry) -> ServerRegistry {
    let servers: Vec<MCPServer> = {
        let read = registry.read().await;
        read.get_registry().into_iter().cloned().collect()
    };
    ServerRegistry::new(
        RegistrySettings {
            public_mcp_servers: Vec::new(),
            public_hub_strict: false,
            internal_ip_ranges: None,
        },
        Vec::new(),
        servers,
    )
}

fn signing_setup(master_key: Option<&SecretString>, signing: &SigningConfig) -> SigningSetup {
    let Some(key) = master_key else {
        return SigningSetup::NoMasterKey;
    };
    match resolve_session_signing_keys(key, signing) {
        Ok(keys) => SigningSetup::Ready(keys),
        Err(error) => SigningSetup::Invalid(error),
    }
}

async fn read_form_response(request: Request) -> Result<FormParts, Response> {
    read_form(request, URLENCODED_FORM_CONTENT_TYPES)
        .await
        .map_err(|error| text_response(error.detail().to_owned()))
}

// FastAPI's required Form(...) fields, one validation entry per missing field in declared order.
fn missing_fields(form: &FormParts, required: &[&'static str]) -> Option<Response> {
    let missing: Vec<&'static str> = required
        .iter()
        .copied()
        .filter(|field| last_value(form, field).is_none())
        .collect();
    if missing.is_empty() {
        return None;
    }
    Some(
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(validation_body(&missing)),
        )
            .into_response(),
    )
}

fn server_not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(Detail {
            detail: SERVER_NOT_FOUND,
        }),
    )
        .into_response()
}

fn flow_error_response(error: FlowError) -> Response {
    (
        error.status,
        Json(Detail {
            detail: error.detail,
        }),
    )
        .into_response()
}

// A gateway token reply keeps its status, body and headers; an OAuth error keeps its public body.
fn token_reply_response(reply: TokenReply) -> Response {
    match reply {
        TokenReply::Json {
            status,
            body,
            headers,
        } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut response = token_body_response(*body);
            *response.status_mut() = status;
            for (name, value) in &headers {
                append_named(&mut response, name, value);
            }
            response
        }
        TokenReply::Error(error) => oauth_error_response(&error),
    }
}

// B4676's four token bodies, each serialized through its own wire model.
fn token_body_response(body: TokenBody) -> Response {
    match body {
        TokenBody::SessionPair(pair) => Json(pair).into_response(),
        TokenBody::ProxyCredential(credential) => Json(credential).into_response(),
        TokenBody::Revoked(revoked) => Json(revoked).into_response(),
        TokenBody::Introspection(introspection) => Json(introspection).into_response(),
    }
}
