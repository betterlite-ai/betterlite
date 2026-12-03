use axum::http::StatusCode;
use betterlite_db::mcp_stored_contracts::JsonValue;
use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeTokenBody};
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use chrono::Utc;
use serde_json::Number;

use super::super::{
    AuthFlows, BridgeMint, GrantContext, PreparedGrant, no_cache_headers, oauth_error_reply,
};
use super::json::{ExpiresIn, TextValue, TokenText, UpstreamToken};
use crate::mcp::dcr_flows::FaultRenderer;
use crate::mcp::oauth_routes::ports::{FlowBody, FlowReply, ReplyExpiresIn, TokenReplyBody};

const NO_ACCESS_TOKEN: &str = "the upstream token response has no usable access_token";

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Bridge: BridgeMint,
    Faults: FaultRenderer,
{
    // _finish_bridge_mint (L1327-L1335): the upstream grant becomes the client-held envelope.
    pub(super) fn finish_bridge(
        &self,
        ready: &BridgeMintReady,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        body: &UpstreamToken,
    ) -> FlowReply {
        let injected = match &body.fields {
            Some(fields) if !has_scope(fields.scope.as_ref()) => grant
                .refresh_scope
                .as_deref()
                .and_then(|scope| mint_with_refresh_scope(&body.raw, scope)),
            Some(_) | None => None,
        };
        let response = injected.as_ref().unwrap_or(&body.mint);
        let now = self.clock.now().with_timezone(&Utc);
        match self
            .bridge
            .finish_mint(ready, context.server, response, now)
        {
            Ok(minted) => minted_reply(&minted),
            Err(error) => oauth_error_reply(&error),
        }
    }

    // The plain arm keeps the upstream token fields LiteLLM forwards, under no-cache headers.
    pub(super) fn plain_token_reply(&self, body: &UpstreamToken) -> FlowReply {
        let Some(fields) = body.fields.as_ref() else {
            return self.faults.protocol_fault(NO_ACCESS_TOKEN);
        };
        let Some(access_token) = fields
            .access_token
            .as_ref()
            .and_then(TokenText::secret_non_empty)
        else {
            return self.faults.protocol_fault(NO_ACCESS_TOKEN);
        };
        let reply = TokenReplyBody {
            access_token: access_token.clone(),
            token_type: reply_token_type(fields.token_type.as_ref()),
            expires_in: reply_expires_in(fields.expires_in.as_ref()),
            refresh_token: fields
                .refresh_token
                .as_ref()
                .and_then(TokenText::secret_non_empty)
                .cloned(),
            scope: fields
                .scope
                .as_ref()
                .and_then(TextValue::text_non_empty)
                .map(str::to_owned),
        };
        FlowReply {
            status: StatusCode::OK,
            headers: no_cache_headers(),
            body: FlowBody::Token(Box::new(reply)),
        }
    }
}

// token_response.get("token_type", "Bearer"), with null and a non-text value both taking the default.
fn reply_token_type(value: Option<&TextValue>) -> String {
    match value {
        Some(TextValue::Text(text)) => text.clone(),
        Some(TextValue::Other(_)) | None => "Bearer".to_owned(),
    }
}

// expires_in is echoed with the type it arrived in; a null or unmodeled value stays out of the reply.
fn reply_expires_in(value: Option<&ExpiresIn>) -> Option<ReplyExpiresIn> {
    match value {
        Some(ExpiresIn::Flag(flag)) => Some(ReplyExpiresIn::Flag(*flag)),
        Some(ExpiresIn::Text(text)) => Some(ReplyExpiresIn::Text(text.clone())),
        Some(ExpiresIn::Number(number)) => Some(ReplyExpiresIn::Number(number.clone())),
        Some(ExpiresIn::Other(_)) | None => None,
    }
}

// _BridgeMintReady's sealed grant as the wire body: both tokens are envelopes, never upstream text.
fn minted_reply(minted: &BridgeTokenBody) -> FlowReply {
    let reply = TokenReplyBody {
        access_token: minted.access_token.clone(),
        token_type: "Bearer".to_owned(),
        expires_in: Some(ReplyExpiresIn::Number(Number::from(minted.expires_in))),
        refresh_token: minted.refresh_token.clone(),
        scope: None,
    };
    FlowReply {
        status: StatusCode::OK,
        headers: no_cache_headers(),
        body: FlowBody::Token(Box::new(reply)),
    }
}

// The refresh request scope answers a mint input whose body has none (L1328).
fn mint_with_refresh_scope(raw: &JsonValue, scope: &str) -> Option<MintTokenResponse> {
    let JsonValue::Object(fields) = raw else {
        return None;
    };
    let mut with_scope = fields.clone();
    with_scope.insert("scope".to_owned(), JsonValue::String(scope.to_owned()));
    let text = serde_json::to_string(&JsonValue::Object(with_scope)).ok()?;
    serde_json::from_str(&text).ok()
}

fn has_scope(scope: Option<&TextValue>) -> bool {
    match scope {
        Some(TextValue::Text(text)) => !text.is_empty(),
        Some(TextValue::Other(_)) => true,
        None => false,
    }
}
