use betterlite_mcp::server_record::MCPServer;
use tracing::{info, warn};

use super::exchange::json::{ExpiresIn, TextValue, TokenFields, TokenText, UpstreamToken};
use super::{
    AuthFlows, GrantContext, PreparedGrant, StoredToken, TokenWrite, UserAccess, UserTokenStore,
};

// _store_per_user_token_server_side's field extraction (L637-L648); no usable access_token gives None.
#[must_use]
pub(crate) fn stored_token_fields(fields: &TokenFields) -> Option<StoredToken<'_>> {
    let access_token = fields
        .access_token
        .as_ref()
        .and_then(TokenText::secret_non_empty)?;
    let refresh_token = fields
        .refresh_token
        .as_ref()
        .and_then(TokenText::secret_non_empty);
    let expires_in = fields.expires_in.as_ref().and_then(ExpiresIn::seconds);
    let scopes = fields
        .scope
        .as_ref()
        .and_then(TextValue::text_non_empty)
        .map(|scope| scope.split_whitespace().map(str::to_owned).collect());
    Some(StoredToken {
        access_token,
        refresh_token,
        expires_in,
        scopes,
    })
}

// The per-user row and the cache warm never fail the token reply.
pub(crate) async fn store_user_token<Tokens>(
    tokens: &Tokens,
    server: &MCPServer,
    user_id: &str,
    fields: Option<&TokenFields>,
    identity_binding_proof: Option<&str>,
) where
    Tokens: UserTokenStore,
{
    let Some(token) = fields.and_then(stored_token_fields) else {
        return;
    };
    let write = TokenWrite {
        server,
        user_id,
        token: &token,
        identity_binding_proof,
    };
    if let Err(failure) = tokens.store(&write).await {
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
    if let Err(failure) = tokens.warm_cache(&write).await {
        warn!(
            "_store_per_user_token_server_side: token cache warm failed for user={} server={}: {}",
            user_id, server.fields.server_id, failure.message
        );
    }
}

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Join: Sync,
    Users: UserAccess,
    Bridge: Sync,
    Binding: Sync,
    Form: Sync,
    Faults: Sync,
    Tokens: UserTokenStore,
    Entropy: Sync,
{
    // L1268-L1304: a sealed identity decides storage rights by its user, a presented one by the request.
    pub(super) async fn store_per_user_token(
        &self,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        body: &UpstreamToken,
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
                "exchange_token_with_server: could not resolve a LiteLLM user_id for the request, so the per-user token for server={} was NOT stored. The authorization_code egress requires the stored token, so the client will be challenged with 401 on reconnect. Ensure the request carries a valid LiteLLM key or enabled JWT identity (x-litellm-api-key or Authorization), or store it via POST /v1/mcp/server/{{id}}/oauth-user-credential.",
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
        store_user_token(
            &self.tokens,
            context.server,
            user_id,
            body.parsed.fields.as_ref(),
            proof,
        )
        .await;
    }
}

mod tests;
