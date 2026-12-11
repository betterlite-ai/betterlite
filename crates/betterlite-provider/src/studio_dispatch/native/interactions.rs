use betterlite_config::sections::studio_identity::Settings;
use betterlite_models::call_helpers::headers::{HeaderSource, process_response_headers};
use betterlite_models::decisions::Json;
use betterlite_vertex::studio_interactions::credentials::{
    RequestHeaders, StudioParams, validate_environment,
};
use betterlite_vertex::studio_interactions::decode::{RawResponse, transform_response};
use betterlite_vertex::studio_interactions::error::StudioInteractionError;
use betterlite_vertex::studio_interactions::records::InteractionResponse;
use betterlite_vertex::studio_interactions::request::{
    InteractionOptions, InteractionRequest, transform_request,
};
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
    pub body: InteractionRequest,
}

#[derive(Clone, Debug)]
pub struct LifecycleCall {
    pub url: String,
    pub headers: RequestHeaders,
}

// The caller fields B1370's transform turns into the create body's target and input.
pub struct InteractionCreate<'call> {
    pub model: Option<&'call str>,
    pub agent: Option<&'call str>,
    pub input: Option<&'call Json>,
    pub options: &'call InteractionOptions,
}

impl GeminiInteractions {
    // B1370's transform turns the caller's model, input and options into the create body and the stream flag.
    pub fn create(
        &self,
        request: &InteractionCreate<'_>,
        caller: &IndexMap<String, String>,
        api_base: Option<&str>,
        params: &StudioParams,
    ) -> Result<InteractionCall, StudioInteractionError> {
        let body = transform_request(request.model, request.agent, request.input, request.options)?;
        let stream = request.options.stream.unwrap_or(false);
        Ok(InteractionCall {
            url: create_url(api_base, params, stream, &self.settings)?,
            headers: validate_environment(caller, Some(params), &self.settings),
            body,
        })
    }

    pub fn lifecycle(
        &self,
        action: Lifecycle,
        interaction_id: &str,
        caller: &IndexMap<String, String>,
        api_base: Option<&str>,
        params: &StudioParams,
    ) -> Result<LifecycleCall, StudioInteractionError> {
        let url = lifecycle_request(action, interaction_id, api_base, params, &self.settings)?;
        let headers = validate_environment(caller, Some(params), &self.settings);
        Ok(LifecycleCall { url, headers })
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
            |upstream| process_response_headers(HeaderSource::Upstream(upstream)),
        )
    }
}
