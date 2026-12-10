use std::time::Duration;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::api::responses_shapes::wire::WireDecodeLimits;
use betterlite_openai::cohere_rerank::{self, RerankVersion};
use betterlite_openai::deepinfra::rerank::response::{
    LoggingFailure, RerankLogging, ResponseRequest, transform_rerank_response,
};
use betterlite_openai::deepinfra::rerank::{self as deepinfra_rerank, RerankError, RerankLimits};
use betterlite_openai::host_rerank::error::HostRerankError;
use betterlite_openai::host_rerank::{self, HostProvider};
use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::voyage_rerank;
use uuid::Uuid;

use crate::api::rerank_contracts::Params;
use crate::embedding_rerank_providers::error::FamilyError;
use crate::embedding_rerank_providers::request::{http_headers, url};
use crate::embedding_rerank_providers::{Call, Decode, EmbeddingRerankPrepared};

mod config;
mod voyage;

// a rerank answer is small next to an embedding batch, and these are the limits the host leaves use
const LIMITS: WireDecodeLimits = WireDecodeLimits {
    max_json_bytes: 0x0080_0000,
    max_event_bytes: 0x0080_0000,
    max_items: 200_000,
};

// B1014's dispatch builds this for the family it selected and calls the preparation contract on it
pub struct FamilyRerankConfig<'settings> {
    pub config: RerankConfig,
    pub cohere: &'settings cohere_rerank_settings::Settings,
    pub host: &'settings jina_infinity_rerank::Settings,
    pub environment: &'settings (dyn EnvironmentLookup + Send + Sync),
}

// The DeepInfra response keeps its own logging hook, and the rerank records this family keeps carry no call details to write.
pub(super) struct NoRerankLogging;

impl RerankLogging for NoRerankLogging {
    fn post_call(&mut self, _original_response: &str) -> Result<(), LoggingFailure> {
        Ok(())
    }
}

impl FamilyRerankConfig<'_> {
    // The model-free URL is useful to callers that only need the family's route.
    pub fn url(&self, api_base: Option<&str>) -> Result<String, FamilyError> {
        match self.config {
            RerankConfig::Cohere => Ok(cohere_rerank::complete_url(RerankVersion::V1, api_base)),
            RerankConfig::CohereV2 => Ok(cohere_rerank::complete_url(RerankVersion::V2, api_base)),
            RerankConfig::Infinity => Ok(host_rerank::infinity_complete_url(api_base)?),
            RerankConfig::JinaAi => Ok(host_rerank::jina_complete_url(api_base)?),
            RerankConfig::Deepinfra => {
                deepinfra_rerank::complete_url(api_base, "").map_err(deepinfra_failure)
            }
            RerankConfig::Voyage => Ok(voyage_rerank::endpoint(api_base)),
        }
    }

    // DeepInfra names the model in its endpoint, and the HTTP driver always has the model the caller asked for
    pub(super) fn endpoint(
        &self,
        api_base: Option<&str>,
        model: &str,
    ) -> Result<String, FamilyError> {
        match self.config {
            RerankConfig::Deepinfra => {
                deepinfra_rerank::complete_url(api_base, model).map_err(deepinfra_failure)
            }
            RerankConfig::Cohere
            | RerankConfig::CohereV2
            | RerankConfig::Infinity
            | RerankConfig::JinaAi
            | RerankConfig::Voyage => self.url(api_base),
        }
    }
}

// LiteLLM raises the leaf's own ValueError text for a missing base or key, and this family keeps no variant that carries it.
fn deepinfra_failure(error: RerankError) -> FamilyError {
    FamilyError::HostRerank(HostRerankError::Status {
        status_code: 500,
        message: error.to_string(),
    })
}

// LiteLLM's DeepInfra transform reads the body and falls back to the supplied response when it cannot.
pub(super) fn deepinfra_response(
    body: &[u8],
    model: &str,
    fallback: RerankResponse,
) -> RerankResponse {
    transform_rerank_response(
        fallback,
        ResponseRequest {
            model,
            body,
            logging: &mut NoRerankLogging,
            generated: Uuid::new_v4(),
            limits: RerankLimits {
                max_body_bytes: LIMITS.max_json_bytes,
            },
        },
    )
}

// the prepared call the dispatch sends, built from the contract's URL, headers and transformed body
pub fn prepare(
    config: RerankConfig,
    endpoint: &str,
    headers: &Headers,
    body: &Params,
    timeout: Duration,
) -> Result<EmbeddingRerankPrepared, FamilyError> {
    let family = match config {
        RerankConfig::Cohere | RerankConfig::CohereV2 => "cohere",
        RerankConfig::Infinity => "infinity",
        RerankConfig::JinaAi => "jina",
        RerankConfig::Deepinfra => "deepinfra",
        RerankConfig::Voyage => "voyage",
    };
    Ok(EmbeddingRerankPrepared(Call {
        url: url(family, endpoint)?,
        headers: http_headers(headers)?,
        body: serde_json::to_vec(body)?,
        timeout,
        stream: false,
        client_model: None,
        decode: Decode::Rerank(config),
    }))
}

// a rerank answer from any of the four families, in the shared rerank response records
pub fn decode(
    config: RerankConfig,
    status: u16,
    body: &[u8],
) -> Result<RerankResponse, FamilyError> {
    Ok(match config {
        RerankConfig::Cohere | RerankConfig::CohereV2 => {
            cohere_rerank::transform_rerank_response(status, body, LIMITS)?
        }
        RerankConfig::Infinity => host_rerank::decode_host_rerank(
            HostProvider::Infinity,
            status,
            body,
            Uuid::new_v4,
            |_| {},
        )?,
        RerankConfig::JinaAi => {
            host_rerank::decode_host_rerank(HostProvider::Jina, status, body, Uuid::new_v4, |_| {})?
        }
        RerankConfig::Deepinfra => deepinfra_response(body, "", RerankResponse::default()),
        RerankConfig::Voyage => voyage::voyage_response(status, body)?,
    })
}
