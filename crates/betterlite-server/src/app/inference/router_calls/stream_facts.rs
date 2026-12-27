use betterlite_models::decisions::{HiddenParams, Json};
use betterlite_sdk::router_generic::ports::MessagesStreamSource;

// What the messages dispatch knew when it answered; a native provider stream exposes no live reader past it.
pub(crate) struct StreamFacts {
    pub(crate) model: String,
}

impl MessagesStreamSource for StreamFacts {
    fn hidden_params(&self) -> HiddenParams {
        HiddenParams::new()
    }

    fn has_buffered_provider_output(&self) -> bool {
        false
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        None
    }

    fn messages(&self) -> Option<Vec<Json>> {
        None
    }

    fn model(&self) -> Option<String> {
        Some(self.model.clone())
    }
}
