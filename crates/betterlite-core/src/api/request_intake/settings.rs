use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_config::sections::request_intake::Settings as SectionSettings;
use betterlite_models::decisions::Json;

use crate::api::api_boundaries::ApiLimits;
use crate::api::request_principal_metadata::Metadata;
use crate::api::request_setup_options::{
    CallbackVarsDecryption, RandomSessionIds, RequestSetupOptions,
};

use super::input::RequestIntakeResult;

// A bool in the intake settings; the newtype keeps struct_excessive_bools off a record with many switches
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IntakeFlag(pub bool);

// the resolved request-intake settings, read once and handed to every request
#[derive(Debug, Clone, Default)]
pub struct IntakeSettings {
    pub forward_llm_provider_auth_headers: IntakeFlag,
    pub overwrite_user_with_key_hash: IntakeFlag,
    pub turn_off_message_logging: IntakeFlag,
    pub use_x_forwarded_for: IntakeFlag,
    pub general_settings_supplied: IntakeFlag,
    pub drop_params_configured: IntakeFlag,
    pub otel_enabled: IntakeFlag,
    // open_telemetry_logger is configured and litellm.forward_traceparent_to_llm_provider is on
    pub forward_traceparent: IntakeFlag,
    pub litellm_key_header_name: Option<String>,
    pub global_max_parallel_requests: Option<i64>,
    pub limits: ApiLimits,
}

// the switches that come from outside the section: config presence flags and the logger wiring
#[derive(Debug, Clone, Default)]
pub struct IntakeSettingsContext {
    pub general_settings_supplied: IntakeFlag,
    pub drop_params_configured: IntakeFlag,
    pub otel_enabled: IntakeFlag,
    pub forward_traceparent: IntakeFlag,
}

impl IntakeSettings {
    #[must_use]
    pub fn from_section(
        section: &SectionSettings,
        context: &IntakeSettingsContext,
        limits: ApiLimits,
    ) -> Self {
        Self {
            // general_settings is tested for truthiness first and the module attribute is the fallback
            forward_llm_provider_auth_headers: IntakeFlag(
                section.forwarding.general || section.forwarding.module,
            ),
            overwrite_user_with_key_hash: IntakeFlag(section.logging.overwrite_user_with_key_hash),
            turn_off_message_logging: IntakeFlag(section.logging.turn_off_message_logging),
            use_x_forwarded_for: IntakeFlag(section.use_x_forwarded_for),
            general_settings_supplied: context.general_settings_supplied,
            drop_params_configured: context.drop_params_configured,
            otel_enabled: context.otel_enabled,
            forward_traceparent: context.forward_traceparent,
            litellm_key_header_name: section.litellm_key_header_name.clone(),
            global_max_parallel_requests: section.global_max_parallel_requests,
            limits,
        }
    }
}

// stored callback credentials arrive decrypted from the caller; this slice adds no secret manager
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaintextDecryption;

impl CallbackVarsDecryption for PlaintextDecryption {
    fn decrypt(&self, metadata: &Metadata) -> Metadata {
        metadata.clone()
    }
}

pub type IntakeSetup =
    RequestSetupOptions<RandomSessionIds, PlaintextDecryption, BTreeMap<String, String>>;

pub trait IntakeClock: Send + Sync {
    fn now_seconds(&self) -> f64;
}

#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl IntakeClock for SystemClock {
    fn now_seconds(&self) -> f64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64())
    }
}

// the PROXY_PRE_CALL success event, returned instead of spawned so the caller owns the side effect
#[derive(Debug, Clone, PartialEq)]
pub struct IntakeEvent {
    pub service: &'static str,
    pub call_type: &'static str,
    pub duration_seconds: f64,
    pub start_time: f64,
    pub end_time: f64,
    pub parent_otel_span: Option<Json>,
}

pub trait IntakeObserver: Send + Sync {
    fn record(&self, result: &RequestIntakeResult);
}

#[derive(Debug, Clone, Copy, Default)]
pub struct NoopObserver;

impl IntakeObserver for NoopObserver {
    fn record(&self, _result: &RequestIntakeResult) {
        // the default observer keeps no record of the provider-facing request
    }
}
