use std::collections::BTreeMap;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::error::FineTuneError;
use http::header::InvalidHeaderValue;
use thiserror::Error;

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
        status: u16,
        body: Json,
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
    #[error("the vertex_ai fine-tuning call is not implemented yet")]
    Vertex,
    #[error(transparent)]
    JobId(#[from] HttpError),
}
