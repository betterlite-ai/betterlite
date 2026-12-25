use super::request::{InteractionEndpoint, PollingDeps};
use betterlite_interactions::polling::registry::{BackgroundPollRequest, maybe_schedule_poll};
use betterlite_interactions::types::response::InteractionsApiResponse;
use betterlite_logging::logging_interactions::completion::{
    InteractionLoggingObject, InteractionLoggingState,
};
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_logging::logging_success::owned::OwnedSuccessHandler;
use std::fmt::Display;
use std::sync::{Arc, Mutex};
pub(crate) struct PollSchedule<'call, Release> {
    pub(crate) logging: &'call Arc<Mutex<Option<InteractionLoggingState>>>,
    pub(crate) callbacks: &'call Arc<OwnedSuccessHandler>,
    pub(crate) release: Release,
    pub(crate) provider: &'call str,
    pub(crate) endpoint: &'call InteractionEndpoint,
}
pub(crate) fn schedule<Release, FetchError>(
    polling: &mut PollingDeps<'_, InteractionLoggingObject<Release>, FetchError>,
    call: PollSchedule<'_, Release>,
    response: &InteractionsApiResponse,
) -> bool
where
    Release: ReservationRelease + Clone + 'static,
    FetchError: Display + Send + 'static,
{
    let provider = call.provider.to_owned();
    let host = InteractionLoggingObject {
        state: Arc::clone(call.logging),
        callbacks: Arc::clone(call.callbacks),
        release: call.release,
    };
    let settings = polling.settings;
    let request = BackgroundPollRequest {
        response: response.clone(),
        host: Some(host),
        custom_llm_provider: provider,
        api_key: call.endpoint.api_key.clone(),
        api_base: call.endpoint.api_base.clone(),
        polling_enabled: settings.enabled,
        initial_interval: settings.initial_interval,
        max_interval: settings.max_interval,
        timeout: settings.timeout,
    };
    let fetch = Arc::clone(&polling.fetch);
    maybe_schedule_poll(&mut *polling.registry, request, fetch)
}
