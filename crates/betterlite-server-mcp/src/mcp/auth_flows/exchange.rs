use axum::http::StatusCode;
use betterlite_mcp::bridge_mint::error::BridgeMintError;
use betterlite_mcp::oauth_identity_binding::EnforceCall;
use betterlite_mcp::oauth_state::token_rules::validate_token_response;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use secrecy::SecretString;
use tracing::info;

use self::json::{TokenText, UpstreamToken, binding_rejection, validation_rejection};
use super::authorize::enforce_mode;
use super::refresh_grant::prepare_refresh_grant;
use super::token_request::{client_auth, credential_source};
use super::{
    AuthFlows, BridgeMint, GrantContext, GrantPrep, IdentityBinding, PreparedGrant, TokenOutcome,
    UpstreamForm, UserAccess, UserTokenStore, oauth_error_reply,
};
use crate::mcp::dcr_flows::shared::{
    endpoint_not_configured_detail, server_not_oauth2, server_with_endpoints, token_needed_endpoint,
};
use crate::mcp::dcr_flows::{DiscoveryJoin, FaultRenderer, UpstreamReply};
use crate::mcp::oauth_routes::oauth2_gate::ensure_oauth2;
use crate::mcp::oauth_routes::ports::{FlowError, FlowReply, TokenArgs};

pub(crate) mod json;
mod reply;
mod tests;

const INVALID_JSON_BODY: &str = "the upstream token response is not valid JSON";

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Join: DiscoveryJoin + Sync,
    Users: UserAccess,
    Bridge: BridgeMint,
    Binding: IdentityBinding,
    Form: UpstreamForm,
    Faults: FaultRenderer,
    Tokens: UserTokenStore,
    Entropy: Sync,
{
    // exchange_token_with_server (L1050-L1354): the grant is prepared and the mint armed before the code is spent.
    pub async fn exchange_token_with_server(
        &self,
        args: TokenArgs<'_>,
    ) -> Result<FlowReply, FlowError> {
        ensure_oauth2(args.server).map_err(|rejection| server_not_oauth2(rejection.message))?;
        if !matches!(args.grant_type, "authorization_code" | "refresh_token") {
            return Err(FlowError {
                status: StatusCode::BAD_REQUEST,
                detail: Json::Text("Unsupported grant_type".to_owned()),
            });
        }
        let server =
            server_with_endpoints(&self.join, args.server.clone(), token_needed_endpoint).await?;
        let token_url = token_url(&server)?;
        let token_request = client_auth(&server, &args)?;
        let request_base_url = self.base_url.request_base_url(args.request);
        let request_user_id =
            if server.needs_user_oauth_token() || server.fields.oauth_identity_binding.is_some() {
                self.users.extract_user_id(args.request).await
            } else {
                None
            };
        let context = GrantContext {
            server: &server,
            args: &args,
            token_request: &token_request,
            request_base_url: &request_base_url,
            request_user_id: request_user_id.as_deref(),
        };
        let grant = match self.prepare_grant(&context).await? {
            GrantPrep::Ready(grant) => grant,
            GrantPrep::Reply(reply) => return Ok(reply),
        };
        self.enforce_refresh_precondition(&context, &grant).await?;
        match self.post_token(&token_url, &context, &grant).await? {
            TokenOutcome::Reply(reply) => Ok(reply),
            TokenOutcome::Body(body) => self.finish_token_reply(&context, &grant, body).await,
        }
    }

    async fn prepare_grant(&self, context: &GrantContext<'_>) -> Result<GrantPrep, FlowError> {
        if context.args.grant_type == "refresh_token" {
            prepare_refresh_grant(&self.bridge, context).await
        } else {
            self.prepare_code_grant(context).await
        }
    }

    // A refresh under enforce binding proves its ownership before the upstream rotates the token.
    async fn enforce_refresh_precondition(
        &self,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
    ) -> Result<(), FlowError> {
        if context.args.grant_type != "refresh_token" || !enforce_mode(context.server) {
            return Ok(());
        }
        let call = EnforceCall {
            server: context.server,
            id_token: None,
            litellm_user_id: context.request_user_id,
            grant_type: context.args.grant_type,
            refresh_ownership: grant.refresh_ownership.as_ref(),
            expected_nonce: None,
        };
        self.binding
            .enforce_oauth_identity_binding(&call)
            .await
            .map_err(|denied| binding_rejection(&denied))?;
        Ok(())
    }

    async fn post_token(
        &self,
        token_url: &str,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
    ) -> Result<TokenOutcome, FlowError> {
        let mut headers = vec![("Accept".to_owned(), SecretString::from("application/json"))];
        for (name, value) in &context.token_request.headers {
            headers.push((name.clone(), value.clone()));
        }
        let reply = self
            .form
            .post_form(token_url, &headers, &grant.token_data)
            .await
            .map_err(|failure| FlowError {
                status: StatusCode::BAD_GATEWAY,
                detail: Json::Text(failure.message),
            })?;
        if !(200..300).contains(&reply.status) {
            return Ok(self.rejected_token(context, grant, &reply));
        }
        let Ok(body) = UpstreamToken::parse(&reply.body) else {
            return Ok(TokenOutcome::Reply(
                self.faults.protocol_fault(INVALID_JSON_BODY),
            ));
        };
        Ok(TokenOutcome::Body(body))
    }

    fn rejected_token(
        &self,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        reply: &UpstreamReply,
    ) -> TokenOutcome {
        let outcome = self.faults.token_rejection(
            reply,
            credential_source(context.server),
            &context.server.fields.server_id,
        );
        let bridge_refresh = grant.is_bridge && context.args.grant_type == "refresh_token";
        if bridge_refresh && outcome.invalid_grant {
            info!(
                "bridge refresh: the upstream rejected the sealed refresh token for server={} with invalid_grant (revoked or expired at the IdP); returning invalid_grant so the client re-runs authorization_code rather than an opaque upstream error",
                context.server.fields.server_id
            );
            return TokenOutcome::Reply(oauth_error_reply(
                &BridgeMintError::InvalidRefresh.to_oauth_error(),
            ));
        }
        TokenOutcome::Reply(outcome.reply)
    }

    async fn finish_token_reply(
        &self,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        body: UpstreamToken,
    ) -> Result<FlowReply, FlowError> {
        let configured_rules = context.server.fields.token_validation.as_ref();
        if let Some(nonempty_rules) = configured_rules.filter(|configured| !configured.is_empty()) {
            let validation = body.parsed.validation_input();
            validate_token_response(
                &validation,
                nonempty_rules,
                &context.server.fields.server_id,
            )
            .map_err(validation_rejection)?;
        }
        let proof = match body.parsed.fields.as_ref() {
            Some(fields) => {
                self.bind_token(
                    context,
                    grant,
                    fields
                        .id_token
                        .as_ref()
                        .and_then(TokenText::secret_non_empty),
                )
                .await?
            }
            None => None,
        };
        if context.server.needs_user_oauth_token() {
            self.store_per_user_token(context, grant, &body, proof.as_deref())
                .await;
        }
        match grant.mint_ready.as_ref() {
            Some(ready) => Ok(self.finish_bridge(ready, context, grant, body)),
            None => Ok(self.plain_token_reply(&body)),
        }
    }

    async fn bind_token(
        &self,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        id_token: Option<&SecretString>,
    ) -> Result<Option<String>, FlowError> {
        let identity_user = grant
            .bridge_identity
            .as_ref()
            .map(|identity| identity.litellm_user_id.as_str());
        let expected_nonce = grant
            .bridge_identity
            .as_ref()
            .and_then(|identity| identity.oauth_nonce.as_deref());
        let call = EnforceCall {
            server: context.server,
            id_token,
            litellm_user_id: identity_user.or(context.request_user_id),
            grant_type: context.args.grant_type,
            refresh_ownership: grant.refresh_ownership.as_ref(),
            expected_nonce,
        };
        self.binding
            .enforce_oauth_identity_binding(&call)
            .await
            .map_err(|denied| binding_rejection(&denied))
    }
}

fn token_url(server: &MCPServer) -> Result<String, FlowError> {
    let Some(url) = server.effective_token_url() else {
        return Err(FlowError {
            status: StatusCode::BAD_REQUEST,
            detail: Json::Text(endpoint_not_configured_detail(
                server,
                "token url",
                "set Token URL manually",
                "set Issuer to discover it from the identity provider (RFC 8414)",
            )),
        });
    };
    Ok(url.to_owned())
}
