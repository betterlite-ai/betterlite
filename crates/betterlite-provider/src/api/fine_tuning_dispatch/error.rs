use std::collections::BTreeMap;

use betterlite_config::sections::vertex_credential_sources::credential_source::CredentialDecodeError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::url_policy::error::UrlPolicyError;
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::error::FineTuneError;
use betterlite_vertex::vertex_fine_tuning::execution::TuningExecutionError;
use http::Method;
use http::header::InvalidHeaderValue;
use thiserror::Error;

// OpenAI and Azure raise SDK exceptions. Vertex raises the HTTP handler's status error.
#[derive(Clone, Copy, Debug)]
pub enum ResponseOrigin {
    Sdk,
    Vertex,
}

#[derive(Clone, Debug, Default)]
pub struct WireResponse {
    pub method: Method,
    pub url: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Error)]
pub enum FineTuningDispatchError {
    #[error("the provider answer is not JSON of the expected shape: {source}")]
    Body {
        #[source]
        source: serde_json::Error,
    },
    #[error("the fine-tuning request body could not be written: {source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
    #[error("the fine-tuning job record is not valid: {source}")]
    Decode {
        #[source]
        source: FineTuneError,
    },
    #[error(transparent)]
    Base(#[from] UrlPolicyError),
    #[error("the provider request URL is not valid: {source}")]
    Url {
        #[source]
        source: url::ParseError,
    },
    #[error("the provider request header {name} is not valid: {source}")]
    Header {
        name: &'static str,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the provider answered with status {status}")]
    Provider {
        origin: ResponseOrigin,
        status: u16,
        body: Json,
        wire: Box<WireResponse>,
        headers: BTreeMap<String, String>,
    },
    #[error("the provider request failed: {source}")]
    Transport {
        #[source]
        source: Box<TransportError>,
    },
    #[error("the openai fine-tuning client needs an api key")]
    MissingOpenAiKey,
    #[error("the azure fine-tuning client needs an api_base")]
    MissingAzureBase,
    #[error("the azure fine-tuning client needs an api key")]
    MissingAzureKey,
    #[error("the vertex credentials could not be read: {source}")]
    VertexCredentials {
        #[source]
        source: CredentialDecodeError,
    },
    #[error("the vertex tuning job could not be created: {source}")]
    VertexTuning {
        // boxed to keep the error under result_large_err's 128-byte limit
        #[source]
        source: Box<TuningExecutionError>,
    },
    #[error(transparent)]
    JobId(#[from] HttpError),
}
