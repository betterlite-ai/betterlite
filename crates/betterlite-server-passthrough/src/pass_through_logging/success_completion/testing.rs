use std::sync::Arc;

use betterlite_logging::passthrough_logging_state::logger::PassThroughEndpointLogging;
use http::Method;

use super::completion::{PassThroughSuccessCompletion, PassthroughNormalizer};
use super::early_exit::{
    AssemblyAiCall, AssemblyAiRelayLogging, EarlyExitHandlers, TinyfishRunBilling,
    TinyfishRunStart, TranscribeJobScheduler, TranscribeScheduleCall,
};

pub fn completion<Normalizes, Bills, Relays, Schedules>(
    normalizer: Arc<Normalizes>,
    tinyfish: Arc<Bills>,
    assemblyai: Arc<Relays>,
    transcribe: Arc<Schedules>,
) -> PassThroughSuccessCompletion
where
    Normalizes: PassthroughNormalizer + 'static,
    Bills: TinyfishRunBilling + 'static,
    Relays: AssemblyAiRelayLogging + 'static,
    Schedules: TranscribeJobScheduler + 'static,
{
    PassThroughSuccessCompletion::new(
        Arc::new(PassThroughEndpointLogging {
            injected_log_dispatch: None,
        }),
        normalizer,
        EarlyExitHandlers {
            tinyfish,
            assemblyai,
            transcribe,
        },
    )
}

// Takes every request the way the crate's own recording fakes do, so a completion ends in the Tinyfish early exit and logs nothing.
pub struct SilentEarlyExits;

impl TinyfishRunBilling for SilentEarlyExits {
    fn should_log_request(&self, _method: &Method, _url_route: &str) -> bool {
        true
    }

    fn is_run_async_route(&self, _url_route: &str) -> bool {
        true
    }

    fn start_async_run_billing(&self, _call: TinyfishRunStart<'_>) {}
}

impl AssemblyAiRelayLogging for SilentEarlyExits {
    fn should_log_request(&self, _method: &Method) -> bool {
        true
    }

    fn log(&self, _call: AssemblyAiCall<'_>) {}
}

impl TranscribeJobScheduler for SilentEarlyExits {
    fn schedule(&self, _call: TranscribeScheduleCall<'_>) {}
}
