use betterlite_policy::records::attachment::PolicyAttachmentCreateRequest;
use betterlite_server_base::json_body::{BodyError, decode_body};

pub type ImpactRequestError = BodyError;

pub fn decode_impact_request(
    bytes: &[u8],
) -> Result<PolicyAttachmentCreateRequest, ImpactRequestError> {
    match bytes.trim_ascii_start().first() {
        Some(b'[') => Err(BodyError::value_error(
            &["body"],
            "expected an object".to_owned(),
        )),
        None | Some(_) => decode_body(bytes),
    }
}
