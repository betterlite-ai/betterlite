use betterlite_policy::records::attachment::PolicyAttachmentCreateRequest;
use betterlite_server_base::json_body::{BodyError, decode_body};

pub type ImpactRequestError = BodyError;

pub fn decode_impact_request(
    bytes: &[u8],
) -> Result<PolicyAttachmentCreateRequest, ImpactRequestError> {
    if bytes.trim_ascii_start().starts_with(b"[") {
        return Err(BodyError::value_error(
            &["body"],
            "expected an object".to_owned(),
        ));
    }
    decode_body(bytes)
}
