use std::sync::{Arc, PoisonError, RwLock};

use betterlite_config::sections::request_headers::Settings as HeadersSettings;
use betterlite_config::sections::request_intake::parse_turn_off_message_logging;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_intake::error::RequestIntakeError;
use betterlite_core::api::request_intake::input::{RequestIntakeInput, RequestIntakeResult};
use betterlite_core::api::request_intake::pipeline::RequestIntake;
use betterlite_core::api::request_intake::settings::{
    IntakeClock, IntakeFlag, IntakeObserver, IntakeSettings, IntakeSettingsContext, IntakeSetup,
    NoopObserver, PlaintextDecryption, SystemClock,
};
use betterlite_core::api::request_model_overrides::RequestModelOverridesService;
use betterlite_core::api::request_setup_options::{
    RandomSessionIds, RequestSetupOptions, RequestSetupSettings,
};
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::registry::PolicyRegistry;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::app::callbacks::telemetry::otel_v2_enabled;
use crate::state::shared::Shared;

pub mod tenant;
mod tests;

pub struct Slot {
    settings: IntakeSettings,
    request_headers: HeadersSettings,
    setup: Arc<IntakeSetup>,
    overrides: RequestModelOverridesService,
    policies: PolicyRegistry,
    attachments: AttachmentRegistry,
    clock: RwLock<Arc<dyn IntakeClock>>,
    observer: RwLock<Arc<dyn IntakeObserver>>,
    runtime_overrides: Arc<RuntimeOverrides>,
}

fn setup_settings(config: &Config, shared: &Shared) -> RequestSetupSettings {
    RequestSetupSettings {
        callback_disabling: config.sections.request_setup_options.callback_disabling,
        missing_session_id: config
            .sections
            .request_metadata_safety
            .missing_session_id
            .clone(),
        otel_v2_enabled: otel_v2_enabled(&shared.environment),
        default_team_settings: Vec::new(),
        allowed_hosts: config
            .sections
            .provider_url_destination
            .allowed_hosts
            .clone(),
    }
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let settings = intake_settings(config);
        let setup = RequestSetupOptions {
            settings: setup_settings(config, shared),
            session_ids: RandomSessionIds,
            decryption: PlaintextDecryption,
            environment: shared.environment.clone(),
        };
        Self {
            settings,
            request_headers: config.sections.request_headers.clone(),
            setup: Arc::new(setup),
            overrides: RequestModelOverridesService::default(),
            policies: PolicyRegistry::default(),
            attachments: AttachmentRegistry::default(),
            clock: RwLock::new(Arc::new(SystemClock)),
            observer: RwLock::new(Arc::new(NoopObserver)),
            runtime_overrides: Arc::clone(&shared.config_sync.runtime_overrides),
        }
    }

    fn request_setup(&self) -> Arc<IntakeSetup> {
        let Some(allowed_hosts) = self.runtime_overrides.provider_url_allowed_hosts() else {
            return Arc::clone(&self.setup);
        };
        let startup = &self.setup.settings;
        Arc::new(RequestSetupOptions {
            settings: RequestSetupSettings {
                allowed_hosts,
                callback_disabling: startup.callback_disabling,
                missing_session_id: startup.missing_session_id.clone(),
                otel_v2_enabled: startup.otel_v2_enabled,
                default_team_settings: startup.default_team_settings.clone(),
            },
            session_ids: RandomSessionIds,
            decryption: PlaintextDecryption,
            environment: self.setup.environment.clone(),
        })
    }

    pub fn run(
        &self,
        input: RequestIntakeInput,
    ) -> Result<RequestIntakeResult, RequestIntakeError> {
        let clock = self.clock.read().unwrap_or_else(PoisonError::into_inner);
        let observer = self.observer.read().unwrap_or_else(PoisonError::into_inner);
        let mut settings = self.settings.clone();
        // add_litellm_data_to_request reads litellm.turn_off_message_logging per request, and a stored litellm_settings row sets it
        settings.turn_off_message_logging = IntakeFlag(self.runtime_overrides.current(
            "turn_off_message_logging",
            &self.settings.turn_off_message_logging.0,
            |value| parse_turn_off_message_logging(value, &self.setup.environment),
        ));
        RequestIntake {
            settings: &settings,
            request_headers: &self.request_headers,
            setup: &self.request_setup(),
            overrides: &self.overrides,
            policies: &self.policies,
            attachments: &self.attachments,
            clock: clock.as_ref(),
            observer: observer.as_ref(),
        }
        .run(input)
    }

    pub fn set_observer(&self, observer: Arc<dyn IntakeObserver>) {
        *self
            .observer
            .write()
            .unwrap_or_else(PoisonError::into_inner) = observer;
    }

    pub fn set_clock(&self, clock: Arc<dyn IntakeClock>) {
        match self.clock.write() {
            Ok(mut guard) => *guard = clock,
            Err(poisoned) => *poisoned.into_inner() = clock,
        }
    }
}

fn intake_settings(config: &Config) -> IntakeSettings {
    IntakeSettings::from_section(
        &config.sections.request_intake,
        &IntakeSettingsContext {
            // the proxy hands the callable its general_settings dict on every request
            general_settings_supplied: IntakeFlag(true),
            drop_params_configured: IntakeFlag(config.litellm_settings.drop_params.is_some()),
            // no OpenTelemetry logging object is wired into this state yet
            otel_enabled: IntakeFlag(false),
            forward_traceparent: IntakeFlag(config.sections.request_headers.forward_traceparent),
        },
        ApiLimits::default(),
    )
}
