use axum::http::StatusCode;
use betterlite_mcp::bridge_mint::grant::TokenResponse as MintTokenResponse;
use betterlite_mcp::oauth_identity_binding::BindingDenied;
pub(crate) use betterlite_mcp::oauth_state::token_rules::response::{
    ExpiresIn, ParsedTokenResponse, TextValue, TokenFields, TokenText, parse_token_response,
};
use betterlite_mcp::oauth_state::token_rules::{TokenValidationFailure, TokenValidationInput};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::de::IgnoredAny;

use crate::mcp::oauth_routes::ports::FlowError;

// The 2xx reply keeps the shared typed fields for validation and storage, plus the bridge mint view.
pub(crate) struct UpstreamToken {
    pub(crate) parsed: ParsedTokenResponse,
    pub(crate) mint: MintTokenResponse,
}

impl UpstreamToken {
    pub(crate) fn parse(body: &str) -> Result<Self, serde_json::Error> {
        let parsed = parse_token_response(body)?;
        let mint = if parsed.fields.is_some() {
            serde_json::from_str::<MintTokenResponse>(body)?
        } else {
            MintTokenResponse::Other(IgnoredAny)
        };
        Ok(Self { parsed, mint })
    }

    pub(crate) fn validation_input(&self) -> TokenValidationInput<'_> {
        self.parsed.validation_input()
    }
}

// _validate_token_response's 403 detail (L595-L615).
pub(super) fn validation_rejection(failure: TokenValidationFailure) -> FlowError {
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text("token_validation_failed".to_owned()),
    );
    detail.insert("server_id".to_owned(), Json::Text(failure.server_id));
    detail.insert("field".to_owned(), Json::Text(failure.field));
    detail.insert("message".to_owned(), Json::Text(failure.message));
    FlowError {
        status: StatusCode::FORBIDDEN,
        detail: Json::Object(detail),
    }
}

// B10066's five-key detail: the identity-binding refusal reaches the client with nothing stored.
pub(super) fn binding_rejection(denied: BindingDenied) -> FlowError {
    let denial = denied.detail();
    let mut detail = IndexMap::new();
    detail.insert(
        "error".to_owned(),
        Json::Text(denial.error.as_str().to_owned()),
    );
    detail.insert(
        "error_description".to_owned(),
        Json::Text(denial.error_description.to_owned()),
    );
    detail.insert(
        "server_id".to_owned(),
        Json::Text(denial.server_id.to_owned()),
    );
    detail.insert(
        "credential_owner".to_owned(),
        Json::Text(denial.credential_owner.to_owned()),
    );
    detail.insert(
        "credential_stored".to_owned(),
        Json::Bool(denial.credential_stored),
    );
    FlowError {
        status: denied.status(),
        detail: Json::Object(detail),
    }
}

mod tests;
