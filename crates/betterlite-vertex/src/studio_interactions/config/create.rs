use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::{Logging, Params, RequestHeaders, UpstreamResponse};
use betterlite_http::interactions::create::{
    CompleteUrlRequest, CreateInteractionConfig, TransformRequest,
};
use betterlite_http::interactions::get::EnvironmentRequest;
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json as DecisionJson;
use betterlite_models::utf8_text::decode_replacing_invalid;
use indexmap::IndexMap;

use crate::studio_interactions::credentials::StudioParams;
use crate::studio_interactions::decode::{self, RawResponse};
use crate::studio_interactions::request as studio_request;
use crate::studio_interactions::urls;

use super::convert::{interaction_response, reply_headers, via_serde};
use super::error::GoogleInteractionError;
use super::params::interaction_options;
use super::{GoogleInteractionsConfig, vertex_environment};

impl CreateInteractionConfig for GoogleInteractionsConfig {
    type Output = InteractionsApiResponse;

    fn validate_environment(
        &self,
        request: &EnvironmentRequest<'_>,
    ) -> Result<RequestHeaders, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => Ok(self.studio_environment(request)),
            InteractionsProvider::VertexAi => Ok(vertex_environment(request)),
        }
    }

    fn get_complete_url(&self, request: &CompleteUrlRequest<'_>) -> Result<String, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => {
                let params = StudioParams {
                    api_key: request.api_key.cloned(),
                };
                let url = urls::create_url(
                    Some(request.api_base),
                    &params,
                    request.stream,
                    &self.shared.studio,
                )?;
                Ok(url)
            }
            InteractionsProvider::VertexAi => {
                let target = self.vertex_target(request)?;
                let url = target.collection_url();
                Ok(if request.stream {
                    format!("{url}?alt=sse")
                } else {
                    url
                })
            }
        }
    }

    fn transform_request(&self, request: &TransformRequest<'_>) -> Result<Params, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                let options = interaction_options(request.optional_params)?;
                let input = match request.input {
                    None => None,
                    Some(given) => {
                        let value: DecisionJson =
                            via_serde(given).map_err(GoogleInteractionError::Record)?;
                        Some(value)
                    }
                };
                let body = studio_request::transform_request(
                    request.model,
                    request.agent,
                    input.as_ref(),
                    &options,
                )?;
                let params: Params = via_serde(&body).map_err(GoogleInteractionError::Record)?;
                Ok(params)
            }
        }
    }

    fn transform_response(
        &self,
        _model: Option<&str>,
        response: &UpstreamResponse,
        logging: &mut Logging,
    ) -> Result<Self::Output, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                let text = decode_replacing_invalid(&response.body);
                logging.record_post_call(
                    &text,
                    Params::from([(
                        "complete_input_dict".to_owned(),
                        JsonValue::Object(IndexMap::new()),
                    )]),
                );
                let headers = reply_headers(response);
                let raw = RawResponse {
                    status: response.status_code,
                    headers: &headers,
                    body: &response.body,
                };
                let decoded = decode::transform_response(&raw, |upstream| {
                    process_response_headers(HeaderSource::Upstream(upstream))
                })?;
                interaction_response(&decoded)
            }
        }
    }
}
