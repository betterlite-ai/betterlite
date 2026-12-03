use axum::http::StatusCode;
use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeTokenBody};
use betterlite_models::decisions::Json;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Number;

use super::super::{
    AuthFlows, BridgeMint, GrantContext, PreparedGrant, no_cache_headers, oauth_error_reply,
};
use super::json::{ExpiresIn, TextValue, TokenFields, TokenResponse, TokenText};
use crate::mcp::dcr_flows::FaultRenderer;
use crate::mcp::oauth_routes::ports::{FlowBody, FlowReply};

const NO_ACCESS_TOKEN: &str = "the upstream token response has no usable access_token";

impl<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
    AuthFlows<Join, Users, Bridge, Binding, Form, Faults, Tokens, Entropy>
where
    Bridge: BridgeMint,
    Faults: FaultRenderer,
{
    // _finish_bridge_mint (L894-L990): the upstream grant becomes the client-held envelope.
    pub(super) fn finish_bridge(
        &self,
        ready: &BridgeMintReady,
        context: &GrantContext<'_>,
        grant: &PreparedGrant,
        body: &TokenResponse,
    ) -> FlowReply {
        let token_response = match body {
            TokenResponse::Fields(fields) => Json::Object(
                with_refresh_scope(fields, grant.refresh_scope.as_deref()).wire_fields(),
            ),
            TokenResponse::Other(_) => Json::Null,
        };
        let now = self.clock.now().with_timezone(&Utc);
        match self
            .bridge
            .finish_mint(ready, context.server, &token_response, now)
        {
            Ok(minted) => minted_reply(&minted),
            Err(error) => oauth_error_reply(&error),
        }
    }

    // The plain arm keeps the upstream token fields LiteLLM forwards, under no-cache headers.
    pub(super) fn plain_token_reply(&self, body: &TokenResponse) -> FlowReply {
        let Some(fields) = body.fields() else {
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
            access_token,
            token_type: fields.token_type.as_ref(),
            expires_in: fields.expires_in.as_ref(),
            refresh_token: fields
                .refresh_token
                .as_ref()
                .and_then(TokenText::secret_non_empty),
            scope: fields.scope.as_ref().and_then(TextValue::text_non_empty),
        };
        FlowReply {
            status: StatusCode::OK,
            headers: no_cache_headers(),
            body: FlowBody::Json(reply.into_json()),
        }
    }
}

// The RFC 6749 5.1 reply; the bearer values stay SecretString until the wire body is built.
struct TokenReplyBody<'body> {
    access_token: &'body SecretString,
    token_type: Option<&'body TextValue>,
    expires_in: Option<&'body ExpiresIn>,
    refresh_token: Option<&'body SecretString>,
    scope: Option<&'body str>,
}

impl TokenReplyBody<'_> {
    fn into_json(self) -> Json {
        let mut body = IndexMap::new();
        body.insert(
            "access_token".to_owned(),
            Json::Text(self.access_token.expose_secret().clone()),
        );
        body.insert("token_type".to_owned(), reply_token_type(self.token_type));
        if let Some(expires_in) = self.expires_in.and_then(ExpiresIn::to_json) {
            body.insert("expires_in".to_owned(), expires_in);
        }
        if let Some(refresh_token) = self.refresh_token {
            body.insert(
                "refresh_token".to_owned(),
                Json::Text(refresh_token.expose_secret().clone()),
            );
        }
        if let Some(scope) = self.scope {
            body.insert("scope".to_owned(), Json::Text(scope.to_owned()));
        }
        Json::Object(body)
    }
}

// token_response.get("token_type", "Bearer"), with null and a non-text value both taking the default.
fn reply_token_type(value: Option<&TextValue>) -> Json {
    match value {
        Some(TextValue::Text(text)) => Json::Text(text.clone()),
        Some(TextValue::Other(_)) | None => Json::Text("Bearer".to_owned()),
    }
}

// _BridgeMintReady's sealed grant as the wire body: both tokens are envelopes, never upstream text.
fn minted_reply(minted: &BridgeTokenBody) -> FlowReply {
    let mut body = IndexMap::new();
    body.insert(
        "access_token".to_owned(),
        Json::Text(minted.access_token.expose_secret().to_owned()),
    );
    body.insert("token_type".to_owned(), Json::Text("Bearer".to_owned()));
    body.insert(
        "expires_in".to_owned(),
        Json::Number(Number::from(minted.expires_in)),
    );
    if let Some(refresh_token) = &minted.refresh_token {
        body.insert(
            "refresh_token".to_owned(),
            Json::Text(refresh_token.expose_secret().to_owned()),
        );
    }
    FlowReply {
        status: StatusCode::OK,
        headers: no_cache_headers(),
        body: FlowBody::Json(Json::Object(body)),
    }
}

// The refresh request scope answers a body without scope, so the client keeps the renewed grant.
fn with_refresh_scope(fields: &TokenFields, refresh_scope: Option<&str>) -> TokenFields {
    let Some(scope) = refresh_scope else {
        return fields.clone();
    };
    if has_scope(fields.scope.as_ref()) {
        return fields.clone();
    }
    let mut updated = fields.clone();
    updated.scope = Some(TextValue::Text(scope.to_owned()));
    updated
}

fn has_scope(scope: Option<&TextValue>) -> bool {
    match scope {
        Some(TextValue::Text(text)) => !text.is_empty(),
        Some(TextValue::Other(_)) => true,
        None => false,
    }
}
