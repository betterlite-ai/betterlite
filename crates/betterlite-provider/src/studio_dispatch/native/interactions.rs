use betterlite_config::sections::studio_identity::Settings;
use betterlite_models::call_helpers::headers::{
    AdditionalHeaders, HeaderSource, process_response_headers,
};
use betterlite_vertex::studio_interactions::credentials::{
    RequestHeaders, StudioParams, validate_environment,
};
use betterlite_vertex::studio_interactions::decode::{RawResponse, transform_response};
use betterlite_vertex::studio_interactions::error::StudioInteractionError;
use betterlite_vertex::studio_interactions::records::InteractionResponse;
use betterlite_vertex::studio_interactions::urls::{Lifecycle, create_url, lifecycle_request};
use indexmap::IndexMap;

// B1370's interactions calls with B206's reply-header projection; B8589 and B8647 mount them later.
#[derive(Clone, Debug, Default)]
pub struct GeminiInteractions {
    pub settings: Settings,
}

#[derive(Clone, Debug)]
pub struct InteractionCall {
    pub url: String,
    pub headers: RequestHeaders,
}

impl GeminiInteractions {
    // B1370's body is the caller's, so the create call builds only the address and the headers.
    pub fn create(
        &self,
        caller: &IndexMap<String, String>,
        api_base: Option<&str>,
        stream: bool,
        params: &StudioParams,
    ) -> Result<InteractionCall, StudioInteractionError> {
        Ok(InteractionCall {
            url: create_url(api_base, params, stream, &self.settings)?,
            headers: validate_environment(caller, Some(params), &self.settings),
        })
    }

    pub fn lifecycle(
        &self,
        action: Lifecycle,
        interaction_id: &str,
        caller: &IndexMap<String, String>,
        api_base: Option<&str>,
        params: &StudioParams,
    ) -> Result<InteractionCall, StudioInteractionError> {
        Ok(InteractionCall {
            url: lifecycle_request(action, interaction_id, api_base, params, &self.settings)?,
            headers: validate_environment(caller, Some(params), &self.settings),
        })
    }

    // Every upstream name gains llm_provider-, and the six OpenAI names repeat bare, as B206 reads them.
    pub fn decode(
        &self,
        status: u16,
        headers: &IndexMap<String, String>,
        body: &[u8],
    ) -> Result<InteractionResponse, StudioInteractionError> {
        transform_response(
            &RawResponse {
                status,
                headers,
                body,
            },
            project_headers,
        )
    }
}

fn project_headers(headers: &IndexMap<String, String>) -> AdditionalHeaders {
    process_response_headers(HeaderSource::Upstream(headers))
}
