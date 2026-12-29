use super::super::{TransportRequest, http::headers::Headers};
use super::{CompletionFailure, INVALID_TYPE, Object};

pub struct PreparedText {
    pub request: TransportRequest,
    pub headers: Headers,
}

impl PreparedText {
    pub fn from_chat(mut request: TransportRequest) -> Result<Self, CompletionFailure> {
        let fields = request.optional_params.remove("extra_headers");
        let message = "invalid extra_headers";
        let headers = serde_json::from_value::<Option<Headers>>(fields.unwrap_or_default())
            .map_err(|_source| CompletionFailure::new(400, INVALID_TYPE, message.to_owned()))?
            .unwrap_or_default();
        Ok(Self { request, headers })
    }
}

#[derive(Debug, Default, Clone)]
pub struct PreparedOptions {
    pub params: Object,
    pub headers: Headers,
}
