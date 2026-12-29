use super::{super::http::headers::Headers, CompletionFailure, Object, TransportRequest, convert};

pub struct PreparedText {
    pub request: TransportRequest,
    pub headers: Headers,
}

impl PreparedText {
    pub fn from_chat(mut request: TransportRequest) -> Result<Self, CompletionFailure> {
        let fields = request.optional_params.remove("extra_headers");
        let headers = convert::<Option<Headers>, _>(&fields)?.unwrap_or_default();
        Ok(Self { request, headers })
    }
}

#[derive(Debug, Default, Clone)]
pub struct PreparedOptions {
    pub params: Object,
    pub headers: Headers,
}
