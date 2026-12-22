use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::{
    Logging, Params, PreparedRequest, RequestHeaders, UpstreamResponse,
};
use betterlite_http::interactions::get::{EnvironmentRequest, InteractionIdRequest};
use betterlite_http::interactions::lifecycle::InteractionLifecycleConfig;
use betterlite_interactions::types::response::{CancelInteractionResult, DeleteInteractionResult};

use crate::studio_interactions::credentials::StudioParams;
use crate::studio_interactions::decode::{self, RawResponse};
use crate::studio_interactions::records::CancelInteractionResult as StudioCancelResult;
use crate::studio_interactions::urls::{self, Lifecycle};

use super::convert::{reply_headers, via_serde};
use super::error::GoogleInteractionError;
use super::{GoogleInteractionsConfig, vertex_environment};

impl InteractionLifecycleConfig for GoogleInteractionsConfig {
    type DeleteOutput = DeleteInteractionResult;
    type CancelOutput = CancelInteractionResult;

    fn validate_environment(
        &self,
        request: &EnvironmentRequest<'_>,
    ) -> Result<RequestHeaders, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => Ok(self.studio_environment(request)),
            InteractionsProvider::VertexAi => Ok(vertex_environment(request)),
        }
    }

    fn transform_delete_request(
        &self,
        request: &InteractionIdRequest<'_>,
    ) -> Result<PreparedRequest, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio => {
                let params = StudioParams {
                    api_key: request.api_key.cloned(),
                };
                let url = urls::lifecycle_request(
                    Lifecycle::Delete,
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
                let url = self.vertex_interaction_url(request, Lifecycle::Delete)?;
                Ok(PreparedRequest {
                    url,
                    params: Params::new(),
                })
            }
        }
    }

    fn transform_delete_response(
        &self,
        response: &UpstreamResponse,
        _logging: &mut Logging,
        interaction_id: &str,
    ) -> Result<Self::DeleteOutput, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                let headers = reply_headers(response);
                let raw = RawResponse {
                    status: response.status_code,
                    headers: &headers,
                    body: &response.body,
                };
                let record = decode::transform_delete_response(&raw, interaction_id)?;
                let converted: DeleteInteractionResult =
                    via_serde(&record).map_err(GoogleInteractionError::Record)?;
                Ok(converted)
            }
        }
    }

    fn transform_cancel_request(
        &self,
        request: &InteractionIdRequest<'_>,
    ) -> Result<PreparedRequest, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                self.prepared_lifecycle_request(request, Lifecycle::Cancel)
            }
        }
    }

    fn transform_cancel_response(
        &self,
        response: &UpstreamResponse,
        _logging: &mut Logging,
    ) -> Result<Self::CancelOutput, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                cancel_response(response)
            }
        }
    }
}

impl GoogleInteractionsConfig {
    fn prepared_lifecycle_request(
        &self,
        request: &InteractionIdRequest<'_>,
        action: Lifecycle,
    ) -> Result<PreparedRequest, GoogleInteractionError> {
        let url = match self.provider {
            InteractionsProvider::GoogleAiStudio => {
                let params = StudioParams {
                    api_key: request.api_key.cloned(),
                };
                urls::lifecycle_request(
                    action,
                    request.interaction_id,
                    Some(request.api_base),
                    &params,
                    &self.shared.studio,
                )?
            }
            InteractionsProvider::VertexAi => self.vertex_interaction_url(request, action)?,
        };
        Ok(PreparedRequest {
            url,
            params: Params::new(),
        })
    }
}

fn cancel_response(
    response: &UpstreamResponse,
) -> Result<CancelInteractionResult, GoogleInteractionError> {
    let headers = reply_headers(response);
    let raw = RawResponse {
        status: response.status_code,
        headers: &headers,
        body: &response.body,
    };
    let record = decode::decode_studio_interaction::<StudioCancelResult>(&raw)?;
    let converted: CancelInteractionResult =
        via_serde(&record).map_err(GoogleInteractionError::Record)?;
    Ok(converted)
}
