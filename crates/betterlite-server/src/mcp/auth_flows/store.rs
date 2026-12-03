use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use tracing::{info, warn};

use super::{AuthFlows, GrantContext, PreparedGrant, UserAccess, UserTokenStore};

// The values _store_per_user_token_server_side hands B4713's typed credential row.
pub struct StoredTokenFields<'token> {
    pub access_token: &'token str,
    pub refresh_token: Option<&'token str>,
    pub expires_in: Option<i64>,
    pub scopes: Option<Vec<String>>,
}

// _store_per_user_token_server_side's field extraction (L637-L648); no usable access_token gives None.
#[must_use]
pub fn stored_token_fields(token_response: &Json) -> Option<StoredTokenFields<'_>> {
    let access_token = token_field(token_response, "access_token").and_then(non_empty_text)?;
    let refresh_token = token_field(token_response, "refresh_token").and_then(non_empty_text);
    let expires_in = token_field(token_response, "expires_in").and_then(expires_in_seconds);
    let scopes = token_field(token_response, "scope")
        .and_then(non_empty_text)
        .map(|scope| scope.split_whitespace().map(str::to_owned).collect());
    Some(StoredTokenFields {
        access_token,
        refresh_token,
        expires_in,
        scopes,
    })
}

// The per-user row and the cache warm never fail the token reply.
pub(crate) async fn store_user_token<Tokens: UserTokenStore>(
    tokens: &Tokens,
    server: &MCPServer,
    user_id: &str,
    token_response: &Json,
    identity_binding_proof: Option<&str>,
) {
    let Some(token) = stored_token_fields(token_response) else {
        return;
    };
    if let Err(failure) = tokens
        .store(server, user_id, token_response, identity_binding_proof)
        .await
    {
        warn!(
            "_store_per_user_token_server_side: DB storage failed for user={} server={}: {}",
            user_id, server.fields.server_id, failure.message
        );
        return;
    }
    info!(
        "_store_per_user_token_server_side: stored token for user={} server={}",
        user_id, server.fields.server_id
    );
    if let Err(failure) = tokens
        .warm_cache(
            server,
            user_id,
            token.access_token,
            token.expires_in,
            identity_binding_proof,
        )
        .await
    {
        warn!(
            "_store_per_user_token_server_side: token cache warm failed for user={} server={}: {}",
            user_id, server.fields.server_id, failure.message
        );
    }
}

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Users: UserAccess,
    Tokens: UserTokenStore,
{
    // L1268-L1304: a sealed identity decides storage rights by its user, a presented one by the request.
    pub(super) async fn store_per_user_token(
        &self,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        body: &Json,
        proof: Option<&str>,
    ) {
        let sealed_user = grant
            .bridge_identity
            .as_ref()
            .map(|identity| identity.litellm_user_id.as_str());
        let resolved_user = sealed_user
            .or(context.request_user_id)
            .filter(|user_id| !user_id.is_empty());
        let Some(user_id) = resolved_user else {
            warn!(
                "exchange_token_with_server: could not resolve a LiteLLM user_id for the request, so the per-user token for server={} was NOT stored. The authorization_code egress requires the stored token, so the client will be challenged with 401 on reconnect. Ensure the request carries a valid LiteLLM key or enabled JWT identity (x-litellm-api-key or Authorization), or store it via POST /v1/mcp/server/{id}/oauth-user-credential.",
                context.server.fields.server_id
            );
            return;
        };
        let server_id = &context.server.fields.server_id;
        let can_store = if grant.bridge_identity.is_some() {
            self.users
                .can_store_credential(context.args.request, Some(user_id), server_id)
                .await
        } else {
            self.users
                .authorize_credential_user(context.args.request, server_id)
                .await
                .as_deref()
                == Some(user_id)
        };
        if !can_store {
            warn!("OAuth credential storage not authorized for user={user_id} server={server_id}");
            return;
        }
        store_user_token(&self.tokens, context.server, user_id, body, proof).await;
    }
}

pub(crate) fn token_field<'json>(token_response: &'json Json, name: &str) -> Option<&'json Json> {
    match token_response {
        Json::Object(fields) => fields.get(name),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => None,
    }
}

pub(crate) fn non_empty_text(value: &Json) -> Option<&str> {
    match value {
        Json::Text(text) if !text.is_empty() => Some(text.as_str()),
        Json::Null
        | Json::Bool(_)
        | Json::Number(_)
        | Json::Text(_)
        | Json::List(_)
        | Json::Object(_) => None,
    }
}

// int(raw_expires): the integer value, a numeric text, or None where Python's int() raises.
fn expires_in_seconds(value: &Json) -> Option<i64> {
    match value {
        Json::Number(number) => number.as_i64(),
        Json::Text(text) => text.trim().parse::<i64>().ok(),
        Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
    }
}

mod tests;
