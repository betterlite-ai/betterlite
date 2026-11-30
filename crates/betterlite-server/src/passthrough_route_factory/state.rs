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

impl PassThroughState {
    // no attribute of LiteLLM's three was set, which request.state cannot tell apart from a missing attribute
    const fn has_entries(&self) -> bool {
        if self.custom_body.is_some() {
            return true;
        }
        self.raw_body.is_some() || self.deployment_model_info.is_some()
    }
}

// LiteLLM sets the three request.state attributes one at a time, so a set keeps the entries an earlier set made
pub fn set_passthrough_state(extensions: &mut Extensions, state: PassThroughState) {
    let mut held = extensions
        .remove::<PassThroughState>()
        .unwrap_or_else(PassThroughState::default);
    held.custom_body = state.custom_body.or(held.custom_body);
    held.raw_body = state.raw_body.or(held.raw_body);
    held.deployment_model_info = state.deployment_model_info.or(held.deployment_model_info);
    extensions.insert(held);
}

// the relay's finally step: every take after the first answers None, and so does a state with no entries
#[must_use]
pub fn take_passthrough_state(extensions: &mut Extensions) -> Option<PassThroughState> {
    match extensions.remove::<PassThroughState>() {
        Some(state) if state.has_entries() => Some(state),
        _ => None,
    }
}
