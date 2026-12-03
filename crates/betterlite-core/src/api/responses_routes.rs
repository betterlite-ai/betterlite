pub mod configs;
pub mod interception;
pub mod public_dispatch;

mod tests;

// Package-level compatibility exports share the original implementations.
pub use crate::{
    api::{
        responses_poll_state::{
            selection::should_use_polling_for_request, store::ResponsePollingStore,
        },
        responses_poll_stream::worker::BackgroundStreaming,
    },
    responses_bridge::responses_api_bridge_check,
};
