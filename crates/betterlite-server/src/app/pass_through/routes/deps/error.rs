use betterlite_bedrock::aws_endpoints::error::AwsEndpointError;
use betterlite_config::tls::TlsPolicyError;
use betterlite_logging::worker::WorkerError;
use betterlite_redact::error::RedactionError;
use betterlite_tokenizer::count::error::CountError;
use thiserror::Error;

use crate::app::inference::router_calls::error::RouterCallsError;
use crate::server::ServerError;
use crate::server::logging_start::SuccessInputsError;

// What stops the pass-through area from building its shared runtime, handler and pipeline at mount
#[derive(Debug, Error)]
pub enum PassThroughStateError {
    #[error("the logging pipeline could not be read: {source}")]
    Logging {
        #[source]
        source: Box<ServerError>,
    },
    #[error("the cost service slot holds its startup error, so no pass-through call can be priced")]
    CostService,
    #[error("the pass-through token counter could not be built: {source}")]
    Counter {
        #[source]
        source: CountError,
    },
    #[error("the bundled cl100k_base vocabulary the pass-through usage counter needs is missing")]
    Vocabulary,
    #[error("the pass-through logging worker could not start: {source}")]
    Worker {
        #[source]
        source: WorkerError,
    },
    #[error("the pass-through redactor could not be built: {source}")]
    Redactor {
        #[source]
        source: RedactionError,
    },
    #[error("the STS client settings of the pass-through pricing could not be read: {source}")]
    Sts {
        #[source]
        source: AwsEndpointError,
    },
    #[error("the pass-through failure logging could not be built: {source}")]
    Failure {
        #[source]
        source: SuccessInputsError,
    },
    #[error("the LLM pass-through pipeline could not be built: {source}")]
    Pipeline {
        #[source]
        source: RouterCallsError,
    },
    #[error("the startup TLS policy could not be read: {source}")]
    Tls {
        #[source]
        source: TlsPolicyError,
    },
}
