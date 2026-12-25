mod body;

use axum::http::{HeaderMap, StatusCode};
use betterlite_mcp::server_build::Decryptor;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;

use self::body::{
    client_facing_redirect_uris, dummy_return, registration_body, with_client_redirect_uris,
};
use super::mint::post_registration;
use super::persisted::write::persist_registration;
use super::persisted::{PersistOutcome, redirect_uri_is_stale, reuse_persisted_client};
use super::shared::{
    bridge_relays_registration, endpoint_not_configured_detail, register_needed_endpoint,
    server_not_oauth2, server_with_endpoints,
};
use super::{ClientStore, DcrFlows, DiscoveryJoin, FaultRenderer, UpstreamHttp, UpstreamReply};
use crate::mcp::oauth_routes::oauth2_gate::ensure_oauth2;
use crate::mcp::oauth_routes::ports::{FlowBody, FlowError, FlowReply, RegisterArgs};

const NO_REDIRECT_URIS: &str = "redirect_uris is required to register a client with this server";
const INVALID_RESPONSE: &str = "MCP upstream registration endpoint returned an invalid response";

// A 200 reply built from the upstream's own JSON body.
impl From<Json> for FlowReply {
    fn from(value: Json) -> Self {
        Self {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: FlowBody::Json(value),
        }
    }
}

enum RegisterOutcome {
    Reply(Json),
    Reused,
    NoRegistrationUrl,
}

// register_client_with_server: the dummy, reuse, stale, relay, persist and rewrite rules in LiteLLM's order.
pub async fn register_client_with_server<Join, Http, Faults, Store, Crypt>(
    flows: &DcrFlows<Join, Http, Faults, Store, Crypt>,
    args: RegisterArgs<'_>,
    request_base_url: &str,
) -> Result<FlowReply, FlowError>
where
    Join: DiscoveryJoin,
    Http: UpstreamHttp,
    Faults: FaultRenderer,
    Store: ClientStore,
    Crypt: Decryptor,
{
    ensure_oauth2(args.server).map_err(|rejection| server_not_oauth2(rejection.message))?;
    let current_redirect_uri = format!("{request_base_url}/callback");
    let client_facing =
        client_facing_redirect_uris(args.client_redirect_uris, &current_redirect_uri);
    let dummy = dummy_return(args.fallback_client_id, args.server, &client_facing);
    let mut server = args.server.clone();
    if early_dummy(
        &flows.store,
        &flows.decryptor,
        &mut server,
        args.persist_credentials,
        &current_redirect_uri,
    )
    .await
    {
        return Ok(FlowReply::from(dummy));
    }
    let resolved = server_with_endpoints(&flows.join, server, register_needed_endpoint).await?;
    if resolved.effective_authorization_url().is_none() {
        return Err(FlowError {
            status: StatusCode::BAD_REQUEST,
            detail: Json::Text(endpoint_not_configured_detail(
                &resolved,
                "authorization url",
                "set Authorization URL and Token URL manually",
                "set Issuer to discover them from the identity provider (RFC 8414)",
            )),
        });
    }
    match register_upstream(flows, args, resolved, &current_redirect_uri, &client_facing).await? {
        RegisterOutcome::Reply(value) => Ok(FlowReply::from(value)),
        RegisterOutcome::Reused | RegisterOutcome::NoRegistrationUrl => Ok(FlowReply::from(dummy)),
    }
}

async fn early_dummy<Store, Crypt>(
    store: &Store,
    decryptor: &Crypt,
    server: &mut MCPServer,
    persist_credentials: bool,
    current_redirect_uri: &str,
) -> bool
where
    Store: ClientStore,
    Crypt: Decryptor,
{
    let has_client_id = server
        .fields
        .client_id
        .as_deref()
        .is_some_and(|client_id| !client_id.is_empty());
    if has_client_id
        && !persisted_client_is_stale(store, server, persist_credentials, current_redirect_uri)
            .await
    {
        return true;
    }
    let reuse_current = persist_credentials.then_some(current_redirect_uri);
    reuse_persisted_client(store, decryptor, server, reuse_current).await
}

async fn persisted_client_is_stale<Store>(
    store: &Store,
    server: &MCPServer,
    persist_credentials: bool,
    current_redirect_uri: &str,
) -> bool
where
    Store: ClientStore,
{
    persist_credentials
        && server
            .fields
            .registration_url
            .as_deref()
            .is_some_and(|url| !url.is_empty())
        && redirect_uri_is_stale(store, &server.fields.server_id, current_redirect_uri).await
}

async fn register_upstream<Join, Http, Faults, Store, Crypt>(
    flows: &DcrFlows<Join, Http, Faults, Store, Crypt>,
    args: RegisterArgs<'_>,
    mut resolved: MCPServer,
    current_redirect_uri: &str,
    client_facing: &[String],
) -> Result<RegisterOutcome, FlowError>
where
    Join: DiscoveryJoin,
    Http: UpstreamHttp,
    Faults: FaultRenderer,
    Store: ClientStore,
    Crypt: Decryptor,
{
    let Some(registration_url) = resolved.effective_registration_url() else {
        return Ok(RegisterOutcome::NoRegistrationUrl);
    };
    let bridge_relay = bridge_relays_registration(&resolved);
    let supplied = supplied_redirect_uris(&args, bridge_relay)?;
    let body = registration_body(&args, current_redirect_uri, client_facing, bridge_relay);
    let reply = post_registration(
        &flows.http,
        &flows.faults,
        registration_url,
        &body,
        &resolved.fields.server_id,
    )
    .await?;
    let mut value = registration_reply(&reply)?;
    let persists = args.persist_credentials && !bridge_relay;
    if persists
        && persist_reused(
            &flows.store,
            &flows.decryptor,
            &mut resolved,
            &value,
            current_redirect_uri,
        )
        .await
    {
        return Ok(RegisterOutcome::Reused);
    }
    if supplied && !bridge_relay {
        value = with_client_redirect_uris(value, client_facing);
    }
    Ok(RegisterOutcome::Reply(value))
}

fn supplied_redirect_uris(args: &RegisterArgs<'_>, bridge_relay: bool) -> Result<bool, FlowError> {
    let supplied = args
        .client_redirect_uris
        .is_some_and(|uris| !uris.is_empty());
    if bridge_relay && !supplied {
        return Err(FlowError {
            status: StatusCode::BAD_REQUEST,
            detail: Json::Text(NO_REDIRECT_URIS.to_owned()),
        });
    }
    Ok(supplied)
}

async fn persist_reused<Store, Crypt>(
    store: &Store,
    decryptor: &Crypt,
    resolved: &mut MCPServer,
    value: &Json,
    current_redirect_uri: &str,
) -> bool
where
    Store: ClientStore,
    Crypt: Decryptor,
{
    persist_registration(store, decryptor, resolved, value, current_redirect_uri).await
        == PersistOutcome::Reused
}

fn registration_reply(reply: &UpstreamReply) -> Result<Json, FlowError> {
    serde_json::from_str(reply.body.as_str()).map_err(|_error| FlowError {
        status: StatusCode::BAD_GATEWAY,
        detail: Json::Text(INVALID_RESPONSE.to_owned()),
    })
}

mod tests;
