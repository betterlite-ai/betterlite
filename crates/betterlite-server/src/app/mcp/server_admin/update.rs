mod tests;

use axum::body::{Body, Bytes};
use axum::extract::{FromRequest as _, Request};
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_mcp::server_payload::request::UpdateMCPServerRequest;
use betterlite_server_base::json_body::BodyError;
use serde_ignored::Path;
use serde_json::Deserializer;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("{0}")]
    Invalid(#[from] serde_json::Error),
    #[error("Unsupported MCP server update field: {field}")]
    Unsupported { field: String },
}

impl IntoResponse for UpdateError {
    fn into_response(self) -> Response {
        let message = self.to_string();
        match self {
            Self::Invalid(_) => BodyError::value_error(&["body"], message),
            Self::Unsupported { field } => BodyError::value_error(&["body", &field], message),
        }
        .into_response()
    }
}

pub fn validate_update_fields(bytes: &[u8]) -> Result<(), UpdateError> {
    let mut decoder = Deserializer::from_slice(bytes);
    let mut unsupported = None;
    // The derived request decoder sees duplicate fields before the handler's map can overwrite them.
    let _model: UpdateMCPServerRequest = serde_ignored::deserialize(&mut decoder, |path| {
        if let Path::Map {
            parent: &Path::Root,
            key,
        } = path
        {
            unsupported.get_or_insert(key);
        }
    })?;
    decoder.end()?;
    if let Some(field) = unsupported {
        return Err(UpdateError::Unsupported { field });
    }
    Ok(())
}

// The handler maps every store error to a generic 500, so name unsupported fields at the body boundary.
pub(super) async fn check_update_fields(request: Request, next: Next) -> Response {
    let (parts, bytes) = match <(Parts, Bytes)>::from_request(request, &()).await {
        Ok(buffered) => buffered,
        Err(response) => return response,
    };
    if let Err(error) = validate_update_fields(&bytes) {
        return error.into_response();
    }
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}
