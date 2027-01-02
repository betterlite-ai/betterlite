use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use opentelemetry::Context;

// An in-process caller such as Lens can disable message logging for the duration of a call.
pub(crate) fn inherited_privacy() -> bool {
    Context::map_current(|context| {
        context
            .get::<PrivacyContext>()
            .is_some_and(|inherited| inherited.message_logging_disabled)
    })
}

pub(crate) fn apply_privacy(state: &mut LoggingState) {
    if inherited_privacy() {
        let params = &mut state.callback_dynamic_params;
        params.insert("turn_off_message_logging".to_owned(), Json::Bool(true));
    }
}
