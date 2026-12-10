pub mod prompts;

use std::sync::Arc;

use crate::app::callbacks::telemetry::{self, ManagementTelemetry};
use crate::state::shared::Shared;
use betterlite_config::types::Config;

// the callback logger owner fills this slot; B110 replaces the telemetry build with the catalog runtime
pub struct Slot {
    pub(crate) management: Option<Arc<ManagementTelemetry>>,
    pub(crate) otel_v2_enabled: bool,
}

impl Slot {
    #[must_use]
    pub fn new(config: &Config, shared: &Shared) -> Self {
        let otel_v2_enabled = telemetry::otel_v2_enabled(&shared.environment);
        let management = telemetry::management_transport(
            config,
            &shared.environment,
            &shared.client.policy,
            otel_v2_enabled,
        )
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the management span transport is unavailable");
            None
        });
        Self {
            management,
            otel_v2_enabled,
        }
    }
}
