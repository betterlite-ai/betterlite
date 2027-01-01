use super::{super::http::headers::Headers, CompletionFailure as Failure, INVALID_TYPE, Object};

pub struct PreparedText {
    pub request: super::TransportRequest,
    pub headers: Headers,
}

impl PreparedText {
    pub fn from_chat(mut request: super::TransportRequest) -> Result<Self, Failure> {
        let fields = request.optional_params.remove("extra_headers");
        let headers = serde_json::from_value::<Option<Headers>>(fields.unwrap_or_default())
            .map_err(|_err| Failure::new(400, INVALID_TYPE, "invalid extra_headers".to_owned()))?
            .unwrap_or_default();
        Ok(Self { request, headers })
    }
}

#[derive(Debug, Default, Clone)]
pub struct PreparedOptions {
    pub params: Object,
    pub headers: Headers,
}
