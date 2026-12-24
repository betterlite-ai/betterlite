use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::{
    Logging, Params, PreparedRequest, RequestHeaders, UpstreamResponse,
};
use betterlite_http::interactions::get::{
    EnvironmentRequest, GetInteractionConfig, InteractionIdRequest,
};
use betterlite_interactions::types::response::InteractionsApiResponse;

use crate::studio_interactions::credentials::StudioParams;
use crate::studio_interactions::decode::{self, RawResponse};
use crate::studio_interactions::urls::{self, Lifecycle};

use super::convert::{interaction_response, reply_headers};
use super::{GoogleInteractionsConfig, vertex_environment};

impl GetInteractionConfig for GoogleInteractionsConfig {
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

    fn transform_get_request(
        &self,
        request: &InteractionIdRequest<'_>,
    ) -> Result<PreparedRequest, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => {
                let params = StudioParams {
                    api_key: request.api_key.cloned(),
                };
                let url = urls::lifecycle_request(
                    Lifecycle::Get,
                    request.interaction_id,
                    Some(request.api_base),
                    &params,
                    &self.shared.studio,
                )?;
                Ok(PreparedRequest {
                    url,
                    params: Params::new(),
                })
            }
            InteractionsProvider::VertexAi => {
                let url = self.vertex_interaction_url(request, Lifecycle::Get)?;
                Ok(PreparedRequest {
                    url,
                    params: Params::new(),
                })
            }
        }
    }

    fn transform_get_response(
        &self,
        response: &UpstreamResponse,
        _logging: &mut Logging,
    ) -> Result<Self::Output, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                let headers = reply_headers(response);
                let raw = RawResponse {
                    status: response.status_code,
                    headers: &headers,
                    body: &response.body,
                };
                let decoded = decode::transform_get_response(&raw)?;
                interaction_response(&decoded)
            }
        }
    }
}
