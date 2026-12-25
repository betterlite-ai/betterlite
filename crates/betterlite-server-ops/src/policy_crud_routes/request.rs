use betterlite_policy::records::attachment::PolicyAttachmentCreateRequest;
use betterlite_policy::records::crud::{PolicyCreateRequest, PolicyUpdateRequest};

use betterlite_server_base::json_body::decode_body;

use super::error::PolicyCrudRequestError;

pub fn decode_policy_create(bytes: &[u8]) -> Result<PolicyCreateRequest, PolicyCrudRequestError> {
    match decode_body::<PolicyCreateRequest>(bytes) {
        Ok(request) => Ok(request),
        Err(error) => Err(PolicyCrudRequestError::from(error)),
    }
}

pub fn decode_policy_update(bytes: &[u8]) -> Result<PolicyUpdateRequest, PolicyCrudRequestError> {
    match decode_body::<PolicyUpdateRequest>(bytes) {
        Ok(request) => Ok(request),
        Err(error) => Err(PolicyCrudRequestError::from(error)),
    }
}

pub fn decode_attachment_create(
    bytes: &[u8],
) -> Result<PolicyAttachmentCreateRequest, PolicyCrudRequestError> {
    match decode_body::<PolicyAttachmentCreateRequest>(bytes) {
        Ok(request) => Ok(request),
        Err(error) => Err(PolicyCrudRequestError::from(error)),
    }
}
