use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_openai::cohere_rerank::{self, RerankVersion};
use betterlite_openai::deepinfra::rerank;
use betterlite_openai::deepinfra::rerank::response::error::decode_deepinfra_error;
use betterlite_openai::host_rerank::{self, HostProvider};
use betterlite_openai::openai_base_config::Headers;
use indexmap::IndexMap;
use secrecy::SecretString;

use super::FamilyRerankConfig;
use super::voyage::{voyage_headers, voyage_params};
use crate::api::rerank_contracts::{
    BaseLlmException, BaseRerankConfig, EnvironmentRequest, HeaderMap, MapCohereRerankParams,
    Params, ResponseTransform,
};
use crate::embedding_rerank_providers::error::FamilyError;

// LiteLLM's supported_rerank_params names, in the order each family's config lists them
const V1_PARAMS: &str = "query documents top_n max_chunks_per_doc rank_fields return_documents";
const V2_PARAMS: &str = "query documents top_n max_tokens_per_doc rank_fields return_documents";
const JINA_PARAMS: &str = "query top_n documents return_documents";
const VOYAGE_PARAMS: &str = "query documents top_n return_documents";

fn map_family_params(config: RerankConfig, request: &MapCohereRerankParams<'_>) -> Params {
    let options: &Params = request.non_default_params;
    match config {
        RerankConfig::Cohere => {
            cohere_rerank::map_rerank_params(RerankVersion::V1, options, options)
        }
        RerankConfig::CohereV2 => {
            cohere_rerank::map_rerank_params(RerankVersion::V2, options, options)
        }
        RerankConfig::Infinity => host_rerank::map_params(HostProvider::Infinity, options, options),
        RerankConfig::JinaAi => host_rerank::map_params(HostProvider::Jina, options, options),
        RerankConfig::Deepinfra => {
            let non_default_params = indexmap_params(request.non_default_params);
            rerank::map_cohere_rerank_params(&rerank::MapRequest {
                non_default_params: &non_default_params,
                query: request.query,
                documents: request.documents,
            })
            .into_iter()
            .collect()
        }
        RerankConfig::Voyage => voyage_params(request),
    }
}

fn indexmap_params(params: &Params) -> IndexMap<String, Json> {
    params
        .iter()
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

impl BaseRerankConfig for FamilyRerankConfig<'_> {
    type Error = FamilyError;

    fn validate_environment(
        &self,
        request: EnvironmentRequest<'_>,
    ) -> Result<Headers, Self::Error> {
        let headers = match self.config {
            RerankConfig::Cohere | RerankConfig::CohereV2 => {
                cohere_rerank::request_headers(request.headers, request.api_key, self.cohere)?
            }
            RerankConfig::Infinity => {
                host_rerank::infinity_request_headers(request.headers, request.api_key, self.host)
            }
            RerankConfig::JinaAi => host_rerank::jina_request_headers(request.api_key)?,
            RerankConfig::Deepinfra => {
                let environment_key = self
                    .environment
                    .lookup("DEEPINFRA_API_KEY")
                    .filter(|value| !value.is_empty())
                    .map(SecretString::from);
                rerank::validate_environment(&rerank::EnvironmentRequest {
                    headers: request.headers,
                    api_key: request.api_key,
                    environment_key: environment_key.as_ref(),
                })
                .map_err(super::deepinfra_failure)?
            }
            RerankConfig::Voyage => voyage_headers(self.environment, request.api_key)?,
        };
        Ok(headers)
    }

    fn transform_rerank_request(
        &self,
        model: &str,
        optional_rerank_params: &Params,
        _headers: &Headers,
        _litellm_params: Option<&Params>,
    ) -> Result<Params, Self::Error> {
        let body = match self.config {
            RerankConfig::Cohere => cohere_rerank::transform_rerank_request(
                RerankVersion::V1,
                model,
                optional_rerank_params,
            )?,
            RerankConfig::CohereV2 => cohere_rerank::transform_rerank_request(
                RerankVersion::V2,
                model,
                optional_rerank_params,
            )?,
            RerankConfig::Infinity => host_rerank::transform_request(
                HostProvider::Infinity,
                model,
                optional_rerank_params,
            )?,
            RerankConfig::JinaAi => {
                host_rerank::transform_request(HostProvider::Jina, model, optional_rerank_params)?
            }
            RerankConfig::Deepinfra => {
                rerank::transform_rerank_request(Some(&indexmap_params(optional_rerank_params)))
                    .into_iter()
                    .collect()
            }
            // LiteLLM's Voyage transform adds the model to the mapped parameters and nothing else
            RerankConfig::Voyage => {
                let mut body = optional_rerank_params.clone();
                body.insert(String::from("model"), Json::Text(model.to_owned()));
                body
            }
        };
        Ok(body)
    }

    fn transform_rerank_response(
        &self,
        model_response: RerankResponse,
        request: ResponseTransform<'_>,
    ) -> Result<RerankResponse, Self::Error> {
        if self.config == RerankConfig::Deepinfra {
            return Ok(super::deepinfra_response(
                &request.raw_response.body,
                request.model,
                model_response,
            ));
        }
        super::decode(
            self.config,
            request.raw_response.status_code,
            &request.raw_response.body,
        )
    }

    fn get_complete_url(
        &self,
        api_base: Option<&str>,
        model: &str,
        _optional_params: Option<&Params>,
    ) -> String {
        self.endpoint(api_base, model).unwrap_or_default()
    }

    fn supported_rerank_params(&self, _model: &str) -> Vec<String> {
        let names = match self.config {
            RerankConfig::Cohere | RerankConfig::Infinity => V1_PARAMS,
            RerankConfig::CohereV2 => V2_PARAMS,
            RerankConfig::JinaAi => JINA_PARAMS,
            RerankConfig::Deepinfra => {
                return rerank::SUPPORTED_RERANK_PARAMS
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect();
            }
            RerankConfig::Voyage => VOYAGE_PARAMS,
        };
        names.split_whitespace().map(str::to_owned).collect()
    }

    fn map_cohere_rerank_params(
        &self,
        request: MapCohereRerankParams<'_>,
    ) -> Result<Params, Self::Error> {
        let params = map_family_params(self.config, &request);
        Ok(params)
    }

    // DeepInfra's error may carry {"detail": {"error": ...}}, which LiteLLM unwraps before raising the error class.
    fn get_error_class(
        &self,
        error_message: &str,
        status_code: u16,
        headers: HeaderMap,
    ) -> BaseLlmException {
        let message = match self.config {
            RerankConfig::Deepinfra => decode_deepinfra_error(
                error_message,
                rerank::RerankLimits {
                    max_body_bytes: super::LIMITS.max_json_bytes,
                },
            ),
            RerankConfig::Cohere
            | RerankConfig::CohereV2
            | RerankConfig::Infinity
            | RerankConfig::JinaAi
            | RerankConfig::Voyage => error_message.to_owned(),
        };
        BaseLlmException {
            status_code,
            message,
            headers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use betterlite_openai::api::rerank_contracts::records::RerankDocument;

    #[test]
    fn deepinfra_maps_queries_and_supported_overlays() {
        let mut options = Params::from([
            (
                String::from("instruction"),
                Json::Text(String::from("rank")),
            ),
            (
                String::from("webhook"),
                Json::Text(String::from("https://hook")),
            ),
        ]);
        let documents = [RerankDocument::Text(String::from("one"))];
        let request = MapCohereRerankParams {
            non_default_params: &mut options,
            model: "deepinfra/model",
            drop_params: false,
            query: "find it",
            documents: &documents,
            custom_llm_provider: Some("deepinfra"),
            top_n: None,
            rank_fields: None,
            return_documents: None,
            max_chunks_per_doc: None,
            max_tokens_per_doc: None,
            instruction: None,
        };
        let mapped = map_family_params(RerankConfig::Deepinfra, &request);
        assert_eq!(
            mapped.get("queries"),
            Some(&Json::List(vec![Json::Text(String::from("find it"))]))
        );
        assert_eq!(mapped.get("instruction"), options.get("instruction"));
        assert_eq!(mapped.get("webhook"), options.get("webhook"));
    }
}
