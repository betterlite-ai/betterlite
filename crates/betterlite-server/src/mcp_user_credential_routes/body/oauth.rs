use axum::http::HeaderValue;
use secrecy::SecretString;

use crate::mcp_user_credential_routes::types::MCPOAuthUserCredentialRequest;

use super::{
    InputRefusal, Want, checked, int_value, list_items, object_body, take, text_value, texts_at,
};

pub fn decode_oauth_request(
    content_type: Option<&HeaderValue>,
    body: &[u8],
) -> Result<MCPOAuthUserCredentialRequest, InputRefusal> {
    let mut fields = object_body(content_type, body)?;
    let mut issues = Vec::new();
    let access_token = take(
        &mut fields,
        "access_token",
        Want::RequiredText,
        &mut issues,
        text_value,
    );
    let refresh_token = take(
        &mut fields,
        "refresh_token",
        Want::OptionalText,
        &mut issues,
        text_value,
    );
    let expires_in = take(
        &mut fields,
        "expires_in",
        Want::Integer,
        &mut issues,
        int_value,
    );
    let scopes = take(&mut fields, "scopes", Want::Texts, &mut issues, list_items)
        .map(|items| texts_at(items, "scopes", &mut issues));
    checked(access_token, issues).map(|access_token| MCPOAuthUserCredentialRequest {
        access_token: SecretString::from(access_token),
        refresh_token: refresh_token.map(SecretString::from),
        expires_in,
        scopes,
    })
}
