use std::sync::Arc;

use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_generic::ports::FallbackControls;

use crate::router_source::RouterSource;

const CONTROL_KEYS: [&str; 5] = [
    "fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
    "num_retries",
    "model_group_retry_policy",
];

pub struct FallbackControlsAdapter {
    pub source: Arc<dyn RouterSource>,
}

impl FallbackControls for FallbackControlsAdapter {
    fn controls(&self, request: &RequestMap) -> JsonObject {
        if self.source.current().is_err() {
            return JsonObject::new();
        }
        let mut controls = JsonObject::new();
        for key in CONTROL_KEYS {
            if let Some(value) = request.get(key) {
                controls.insert(key.to_owned(), value.clone());
            }
        }
        controls
    }
}
