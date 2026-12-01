use std::collections::BTreeMap;

use betterlite_config::sections::auth_headers::PassThroughEndpoint;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::auth_headers::credential;

pub const MAX_CREDENTIAL_BYTES: usize = 0x0010_0000;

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
    #[serde(default = "default_metrics_required")]
    pub metrics_required: bool,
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
            metrics_required: default_metrics_required(),
        }
    }
}

const fn default_metrics_required() -> bool {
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
