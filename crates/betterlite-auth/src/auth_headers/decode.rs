use std::collections::BTreeMap;

use betterlite_config::sections::auth_headers::PassThroughEndpoint;
use betterlite_error::proxy_exception::ProxyException;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::auth_errors::conversion::other_message_exception;
use crate::auth_headers::credential;

pub const MAX_CREDENTIAL_BYTES: usize = 1_048_576;

// The credential document the service writes and reads back through the one bounded decoder.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TypedValue {
    pub route: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_key_header_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pass_through_endpoints: Option<Vec<PassThroughEndpoint>>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub server_root_path: String,
    #[serde(default = "metrics_required")]
    pub require_auth_for_metrics_endpoint: bool,
}

// The struct default and the wire default agree: a credential document without the flag requires auth.
impl Default for TypedValue {
    fn default() -> Self {
        Self {
            route: String::new(),
            headers: BTreeMap::new(),
            query_key: None,
            custom_key_header_name: None,
            pass_through_endpoints: None,
            server_root_path: String::new(),
            require_auth_for_metrics_endpoint: metrics_required(),
        }
    }
}

const fn metrics_required() -> bool {
    true
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("the credential document is {size} bytes, over the {limit}-byte limit")]
    TooLarge { size: usize, limit: usize },
    #[error("the credential document is not valid")]
    Json(#[source] serde_json::Error),
    #[error("the credential document could not be written")]
    Write(#[source] serde_json::Error),
}

// Outside bytes stop here: the size cap runs before any policy function sees the document.
pub fn decode_auth_headers(bytes: &[u8]) -> Result<TypedValue, DecodeError> {
    if bytes.len() > MAX_CREDENTIAL_BYTES {
        return Err(DecodeError::TooLarge {
            size: bytes.len(),
            limit: MAX_CREDENTIAL_BYTES,
        });
    }
    let document: TypedValue = serde_json::from_slice(bytes).map_err(DecodeError::Json)?;
    // The policy selects this credential again, so the fuzzer and the corpus replay reach the same selection here.
    let _selection = credential::select(&document.credential_input());
    Ok(document)
}

pub fn encode_auth_headers(document: &TypedValue) -> Result<Vec<u8>, DecodeError> {
    serde_json::to_vec(document).map_err(DecodeError::Write)
}

// auth_exception_handler._as_proxy_exception: a failure in this path becomes this public 401.
// The message names the size or the parser, never a credential value.
#[must_use]
pub fn auth_error(error: &DecodeError) -> ProxyException {
    other_message_exception(&error.to_string())
}
