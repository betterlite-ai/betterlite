use axum::http::StatusCode;
use betterlite_mcp::bridge_mint::finish::{BridgeMintReady, BridgeTokenBody};
use betterlite_models::decisions::Json;
use chrono::Utc;
use indexmap::IndexMap;
use secrecy::ExposeSecret as _;
use serde_json::Number;

use super::super::{
    AuthFlows, BridgeMint, FaultRenderer, GrantContext, PreparedGrant, no_cache_headers,
    oauth_error_reply,
};
use crate::mcp::auth_flows::store::{non_empty_text, token_field};
use crate::mcp::oauth_routes::ports::{FlowBody, FlowReply};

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
        body: &Json,
    ) -> FlowReply {
        let body = with_refresh_scope(body, grant.refresh_scope.as_deref());
        let now = self.clock.now().with_timezone(&Utc);
        match self.bridge.finish_mint(ready, context.server, &body, now) {
            Ok(minted) => minted_reply(&minted),
            Err(error) => oauth_error_reply(&error),
        }
    }

    // The plain arm keeps the upstream token fields LiteLLM forwards, under no-cache headers.
    pub(super) fn plain_token_reply(&self, body: &Json) -> FlowReply {
        let Some(access_token) = token_field(body, "access_token").and_then(non_empty_text) else {
            return self
                .faults
                .protocol_fault("the upstream token response has no usable access_token");
        };
        let mut reply = IndexMap::new();
        reply.insert(
            "access_token".to_owned(),
            Json::Text(access_token.to_owned()),
        );
        let token_type = token_field(body, "token_type")
            .filter(|value| !matches!(value, Json::Null))
            .cloned()
            .unwrap_or_else(|| Json::Text("Bearer".to_owned()));
        reply.insert("token_type".to_owned(), token_type);
        let expires_in =
            token_field(body, "expires_in").filter(|value| !matches!(value, Json::Null));
        if let Some(expires_in) = expires_in {
            reply.insert("expires_in".to_owned(), expires_in.clone());
        }
        if let Some(refresh_token) = token_field(body, "refresh_token").and_then(non_empty_text) {
            reply.insert(
                "refresh_token".to_owned(),
                Json::Text(refresh_token.to_owned()),
            );
        }
        if let Some(scope) = token_field(body, "scope").and_then(non_empty_text) {
            reply.insert("scope".to_owned(), Json::Text(scope.to_owned()));
        }
        FlowReply {
            status: StatusCode::OK,
            headers: no_cache_headers(),
            body: FlowBody::Json(Json::Object(reply)),
        }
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
fn with_refresh_scope(body: &Json, refresh_scope: Option<&str>) -> Json {
    let Some(scope) = refresh_scope else {
        return body.clone();
    };
    let Json::Object(fields) = body else {
        return body.clone();
    };
    if has_scope(fields) {
        return body.clone();
    }
    let mut updated = fields.clone();
    updated.insert("scope".to_owned(), Json::Text(scope.to_owned()));
    Json::Object(updated)
}

fn has_scope(fields: &IndexMap<String, Json>) -> bool {
    match fields.get("scope") {
        Some(Json::Text(text)) => !text.is_empty(),
        Some(Json::Null) | None => false,
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => true,
    }
}
