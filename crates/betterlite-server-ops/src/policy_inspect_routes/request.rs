use betterlite_policy::context::PolicyMatchContext;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::resolution::PolicyResolveRequest;
use indexmap::IndexMap;
use serde::Deserialize;

use betterlite_server_base::json_body::decode_body;

use super::error::InspectRequestError;

// LiteLLM's PolicyValidateRequest: the policies object is required and every other key is extra
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyValidateRequest {
    pub policies: IndexMap<String, JsonValue>,
}

pub fn decode_validate_request(bytes: &[u8]) -> Result<PolicyValidateRequest, InspectRequestError> {
    match decode_body::<PolicyValidateRequest>(bytes) {
        Ok(request) => Ok(request),
        Err(error) => Err(InspectRequestError::from(error.typed(&[]))),
    }
}

pub fn decode_resolve_request(bytes: &[u8]) -> Result<PolicyResolveRequest, InspectRequestError> {
    match decode_body::<PolicyResolveRequest>(bytes) {
        Ok(request) => Ok(request),
        Err(error) => Err(InspectRequestError::from(error.typed(&[]))),
    }
}

pub fn decode_match_context(bytes: &[u8]) -> Result<PolicyMatchContext, InspectRequestError> {
    match decode_body::<PolicyMatchContext>(bytes) {
        Ok(context) => Ok(context),
        Err(error) => Err(InspectRequestError::from(error.typed(&[]))),
    }
}
