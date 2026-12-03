use axum::http::HeaderValue;
use secrecy::SecretString;

use crate::mcp_user_credential_routes::types::MCPUserCredentialRequest;

use super::{InputRefusal, Want, bool_value, checked, object_body, take, text_value};

pub fn decode_user_credential_request(
    content_type: Option<&HeaderValue>,
    body: &[u8],
) -> Result<MCPUserCredentialRequest, InputRefusal> {
    let mut fields = object_body(content_type, body)?;
    let mut issues = Vec::new();
    let credential = take(
        &mut fields,
        "credential",
        Want::RequiredText,
        &mut issues,
        text_value,
    );
    let save = take(&mut fields, "save", Want::Bool, &mut issues, bool_value).unwrap_or(true);
    checked(credential, issues).map(|credential| MCPUserCredentialRequest {
        credential: SecretString::from(credential),
        save,
    })
}
