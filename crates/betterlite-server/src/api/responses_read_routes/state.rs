use std::sync::Arc;

use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_poll_state::DEFAULT_TTL;
use betterlite_core::api::responses_poll_state::store::ResponsePollingStore;
use betterlite_core::api::responses_read_routes::polling::PollingRouteStore;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_read_routes::policy::{IdSecurity, ResponsesIdPolicy};
use crate::api::responses_read_routes::processor::{ResponsesProcessor, ServerProcessor};
use crate::cache_settings_read::route::stored_cipher;
use crate::pre_call::rewrites::CliOverrides;
use crate::pre_call_step::{PreCall, PreCallSettings, PreCallStep};
use crate::state::ServerState;

// everything the four handlers read from config, snapshotted once when the router is built
pub(crate) struct ResponsesReadState {
    pub(crate) version: String,
    pub(crate) pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub(crate) polling: Arc<dyn PollingRouteStore>,
    pub(crate) processor: Arc<dyn ResponsesProcessor>,
    pub(crate) policy: Arc<dyn ResponsesIdPolicy>,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) limits: ApiLimits,
    pub(crate) detailed_timing: DetailedTiming,
}

impl ResponsesReadState {
    pub(crate) fn from_server(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let settings = PreCallSettings {
            fallback_errors: config.sections.fallback_errors.clone(),
            pre_call: config.sections.pre_call.clone(),
            overrides: CliOverrides::default(),
            user_model: None,
            model_defaults: ModelDefaults::default(),
        };
        // no Redis cache adapter is mounted on this build path, so the polling routes answer their no-Redis branch
        let polling: Arc<dyn PollingRouteStore> = Arc::new(ResponsePollingStore {
            cache: None,
            ttl: DEFAULT_TTL,
            limits: ApiLimits::default(),
        });
        let policy: Arc<dyn ResponsesIdPolicy> = Arc::new(IdSecurity {
            settings: config.sections.responses_id_security.clone(),
            cipher: stored_cipher(config.general_settings.cipher.clone()),
        });
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pre_call: Arc::new(PreCallStep::<MessagesKey>::standalone(settings)),
            polling,
            processor: Arc::new(ServerProcessor::new(state)),
            policy,
            request_body: config.sections.request_body,
            limits: ApiLimits::default(),
            detailed_timing: config.sections.detailed_timing,
        }
    }
}
