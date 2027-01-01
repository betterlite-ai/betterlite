use std::sync::Arc;

use betterlite_config::sections::detailed_timing::DetailedTiming;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_destination::model::ModelDefaults;
use betterlite_core::api::responses_poll_state::store::ResponsePollingStore;
use betterlite_core::api::responses_read_routes::polling::PollingRouteStore;

use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::responses_read_routes::policy::{IdSecurity, ResponsesIdPolicy};
use crate::api::responses_read_routes::processor::{ResponsesProcessor, ServerProcessor};
use crate::app::inference::failure_logging::FailureSlot;
use crate::app::inference::handler_hooks::HandlerHooks;
use crate::cache_settings_read::route::stored_cipher;
use crate::pre_call::step_port::PreCall;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::state::ServerState;

pub(crate) struct ResponsesReadState {
    pub(crate) version: String,
    pub(crate) pre_call: Arc<dyn PreCall<MessagesKey>>,
    pub(crate) polling: Arc<dyn PollingRouteStore>,
    pub(crate) processor: Arc<dyn ResponsesProcessor>,
    pub(crate) policy: Arc<dyn ResponsesIdPolicy>,
    pub(crate) request_body: RequestBodySettings,
    pub(crate) limits: ApiLimits,
    pub(crate) detailed_timing: DetailedTiming,
    // base_process_llm_request's ProxyLogging steps, and the server its success and failure exits read
    pub(crate) hooks: Arc<HandlerHooks>,
    pub(crate) server: Arc<ServerState>,
    pub(crate) failures: FailureSlot,
}

impl ResponsesReadState {
    pub(crate) fn from_server(state: &Arc<ServerState>) -> Self {
        let config = &state.config;
        let settings = PreCallSettings {
            fallback_errors: config.sections.fallback_errors.clone(),
            pre_call: config.sections.pre_call.clone(),
            overrides: state.shared.cli.cli_overrides.clone(),
            user_model: state.shared.cli.user_model.clone(),
            model_defaults: ModelDefaults::default(),
        };
        let polling: Arc<dyn PollingRouteStore> =
            Arc::<ResponsePollingStore>::clone(&state.responses_polling);
        let policy: Arc<dyn ResponsesIdPolicy> = Arc::new(IdSecurity {
            settings: config.sections.responses_id_security.clone(),
            cipher: stored_cipher(config.general_settings.cipher.clone()),
        });
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            pre_call: Arc::new(PreCallStep::<MessagesKey>::standalone(
                settings,
                Arc::clone(&state.redactor),
            )),
            polling,
            processor: Arc::new(ServerProcessor {
                state: Arc::clone(state),
            }),
            policy,
            request_body: config.sections.request_body,
            limits: ApiLimits::default(),
            detailed_timing: config.sections.detailed_timing,
            hooks: HandlerHooks::from_server(state),
            server: Arc::clone(state),
            failures: FailureSlot::default(),
        }
    }
}
