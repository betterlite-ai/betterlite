use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::StatusCode;
use betterlite_mcp::credential_contracts::token_endpoint_auth::{
    TokenEndpointAuthMethod, normalize_token_auth_method,
};
use betterlite_mcp::oauth_resource::base_url::RequestOrigin;
use betterlite_mcp::redirect_trust::RedirectAllowlists;
use betterlite_mcp::redirect_trust::trusted::validate_trusted_redirect_uri;
use betterlite_mcp::server_build::Decryptor;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use chrono::{DateTime, Duration, FixedOffset};
use indexmap::IndexMap;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::persisted::registration_from_json;
use super::shared::{redirect_rejection, require_s256};
use super::{ClientStore, DcrFlows, DiscoveryJoin, FaultRenderer, UpstreamHttp, UpstreamReply};
use crate::mcp::oauth_routes::ports::{FlowError, ResolveArgs};

pub const EPHEMERAL_CLIENT_TTL_SECONDS: i64 = 600;
const EPHEMERAL_CLIENT_MAX_ENTRIES: usize = 200;
const CACHE_KEY_PREFIX: &str = "mcp_ephemeral_dcr_client";
const NO_USABLE_CLIENT_ID: &str = "MCP upstream registration endpoint returned no usable client_id";

// A DCR client minted for a single authorize round trip and never stored by the gateway.
#[derive(Clone, Debug)]
pub struct EphemeralDcrClient {
    pub client_id: String,
    pub client_secret: Option<SecretString>,
    pub token_endpoint_auth_method: Option<TokenEndpointAuthMethod>,
}

#[derive(Clone)]
struct CacheEntry {
    client: EphemeralDcrClient,
    expires_at: DateTime<FixedOffset>,
}

// The per-process mint cache and the per-server single-flight locks, owned by one DcrFlows value.
#[derive(Default)]
pub struct MintState {
    entries: Mutex<BTreeMap<String, CacheEntry>>,
    locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
}

impl MintState {
    fn cached(&self, key: &str, now: DateTime<FixedOffset>) -> Option<EphemeralDcrClient> {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        let expired = entries.get(key).is_some_and(|entry| entry.expires_at < now);
        if expired {
            entries.remove(key);
            return None;
        }
        entries.get(key).map(|entry| entry.client.clone())
    }

    fn store(&self, key: &str, client: EphemeralDcrClient, now: DateTime<FixedOffset>) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_, entry| entry.expires_at > now);
        while entries.len() >= EPHEMERAL_CLIENT_MAX_ENTRIES {
            let candidate = entries
                .iter()
                .min_by_key(|(_, entry)| entry.expires_at)
                .map(|(entry_key, _)| entry_key.clone());
            let Some(oldest) = candidate else {
                break;
            };
            entries.remove(&oldest);
        }
        let expires_at = now
            .checked_add_signed(Duration::seconds(EPHEMERAL_CLIENT_TTL_SECONDS))
            .unwrap_or(now);
        if let Some(entry) = entries.get_mut(key) {
            entry.client = client;
        } else {
            entries.insert(key.to_owned(), CacheEntry { client, expires_at });
        }
    }

    fn lock_for(&self, server_id: &str) -> Arc<AsyncMutex<()>> {
        let mut locks = self.locks.lock().unwrap_or_else(PoisonError::into_inner);
        // A lock only the map still holds is idle, so dropping it keeps the registry bounded by live mints.
        locks.retain(|_, lock| Arc::strong_count(lock) > 1);
        let entry = locks.entry(server_id.to_owned()).or_default();
        let handle = Arc::clone(entry);
        drop(locks);
        handle
    }
}

// _post_dcr_registration: a 2xx reply returns as is, and every other status is a classified rejection.
pub async fn post_registration<Http, Faults>(
    http: &Http,
    faults: &Faults,
    url: &str,
    body: &Json,
    server_id: &str,
) -> Result<UpstreamReply, FlowError>
where
    Http: UpstreamHttp,
    Faults: FaultRenderer,
{
    let reply = http
        .post_json(url, body)
        .await
        .map_err(|failure| FlowError {
            status: StatusCode::BAD_GATEWAY,
            detail: Json::Text(failure.message),
        })?;
    if (200..300).contains(&reply.status) {
        return Ok(reply);
    }
    let (status, detail) = faults.dcr_rejection(&reply, server_id);
    Err(FlowError {
        status: StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
        detail,
    })
}

// mint_ephemeral_dcr_client: one upstream client per server and gateway origin, never persisted.
pub async fn mint_ephemeral_client<Join, Http, Faults, Store, Crypt>(
    flows: &DcrFlows<Join, Http, Faults, Store, Crypt>,
    request_base_url: &str,
    server: &MCPServer,
) -> Result<Option<EphemeralDcrClient>, FlowError>
where
    Join: DiscoveryJoin,
    Http: UpstreamHttp,
    Faults: FaultRenderer,
    Store: ClientStore,
    Crypt: Decryptor,
{
    let Some(registration_url) = server.effective_registration_url() else {
        return Ok(None);
    };
    let cache_key = format!(
        "{CACHE_KEY_PREFIX}:{}:{request_base_url}",
        server.fields.server_id
    );
    let before_lock = flows.clock.now();
    if let Some(cached) = flows.mint.cached(&cache_key, before_lock) {
        return Ok(Some(cached));
    }
    let lock = flows.mint.lock_for(&server.fields.server_id);
    let _guard = lock.lock().await;
    let after_wait = flows.clock.now();
    if let Some(minted_after_wait) = flows.mint.cached(&cache_key, after_wait) {
        return Ok(Some(minted_after_wait));
    }
    let body = registration_request(server, request_base_url);
    let reply = post_registration(
        &flows.http,
        &flows.faults,
        registration_url,
        &body,
        &server.fields.server_id,
    )
    .await?;
    let client = minted_client(&reply)?;
    flows.mint.store(&cache_key, client.clone(), after_wait);
    Ok(Some(client))
}

fn registration_request(server: &MCPServer, request_base_url: &str) -> Json {
    let server_name = server
        .fields
        .server_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(&server.fields.server_id);
    let mut body = IndexMap::new();
    body.insert("client_name".to_owned(), Json::Text(server_name.to_owned()));
    body.insert(
        "redirect_uris".to_owned(),
        Json::List(vec![Json::Text(format!("{request_base_url}/callback"))]),
    );
    body.insert(
        "grant_types".to_owned(),
        Json::List(vec![
            Json::Text("authorization_code".to_owned()),
            Json::Text("refresh_token".to_owned()),
        ]),
    );
    body.insert(
        "response_types".to_owned(),
        Json::List(vec![Json::Text("code".to_owned())]),
    );
    body.insert(
        "token_endpoint_auth_method".to_owned(),
        Json::Text("none".to_owned()),
    );
    Json::Object(body)
}

fn minted_client(reply: &UpstreamReply) -> Result<EphemeralDcrClient, FlowError> {
    let value = serde_json::from_str::<Json>(&reply.body).ok();
    let usable = value
        .as_ref()
        .and_then(registration_from_json)
        .filter(|registration| !registration.client_id.is_empty());
    let Some(registration) = usable else {
        return Err(FlowError {
            status: StatusCode::BAD_GATEWAY,
            detail: Json::Text(NO_USABLE_CLIENT_ID.to_owned()),
        });
    };
    Ok(EphemeralDcrClient {
        client_id: registration.client_id,
        client_secret: registration.client_secret,
        token_endpoint_auth_method: registration
            .token_endpoint_auth_method
            .as_deref()
            .and_then(normalize_token_auth_method),
    })
}

// resolve_ephemeral_dcr_client: the single owner of the gateway-side mint policy for a clientless authorize.
pub async fn resolve_ephemeral_client<Join, Http, Faults, Store, Crypt>(
    flows: &DcrFlows<Join, Http, Faults, Store, Crypt>,
    args: ResolveArgs<'_>,
    request_base_url: &str,
) -> Result<Option<EphemeralDcrClient>, FlowError>
where
    Join: DiscoveryJoin,
    Http: UpstreamHttp,
    Faults: FaultRenderer,
    Store: ClientStore,
    Crypt: Decryptor,
{
    let server = args.server;
    if !(server.is_true_passthrough() || (server.is_oauth_delegate() && !server.is_dcr_bridge())) {
        return Ok(None);
    }
    if server.effective_authorization_url().is_none() {
        return Err(FlowError {
            status: StatusCode::BAD_REQUEST,
            detail: Json::Text("MCP server authorization url is not set".to_owned()),
        });
    }
    require_s256(args.code_challenge, args.code_challenge_method)?;
    validate_redirect(
        &flows.redirect_allowlists,
        args.redirect_uri,
        request_base_url,
    )?;
    mint_ephemeral_client(flows, request_base_url, server).await
}

fn validate_redirect(
    allowlists: &RedirectAllowlists,
    redirect_uri: &str,
    request_base_url: &str,
) -> Result<(), FlowError> {
    let origin = RequestOrigin {
        base_url: request_base_url,
        x_forwarded_proto: None,
        x_forwarded_host: None,
        x_forwarded_port: None,
        from_trusted_proxy: false,
    };
    validate_trusted_redirect_uri(&origin, "", redirect_uri, allowlists)
        .map_err(|rejection| redirect_rejection(&rejection))
}

mod tests;
