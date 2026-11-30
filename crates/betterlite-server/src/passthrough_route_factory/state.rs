use axum::http::Extensions;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;

// LiteLLM's three request.state entries, in one typed value; the key constants stay in crate::passthrough for callers that name them
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PassThroughState {
    pub custom_body: Option<JsonMap>,
    pub raw_body: Option<Bytes>,
    pub deployment_model_info: Option<JsonMap>,
}

// request.state.LITELLM_PASS_THROUGH_*_STATE_KEY = value, the three keys in one insertion
pub fn set_passthrough_state(extensions: &mut Extensions, state: PassThroughState) {
    extensions.insert(state);
}

// the relay's finally step: every take after the first answers None
#[must_use]
pub fn take_passthrough_state(extensions: &mut Extensions) -> Option<PassThroughState> {
    extensions.remove::<PassThroughState>()
}
