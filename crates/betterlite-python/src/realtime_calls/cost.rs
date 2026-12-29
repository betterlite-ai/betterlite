use async_trait::async_trait;
use betterlite_bedrock::mantle_inputs::cost_region::MantleRegions;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::cost::completion::lookup::LoadedLookup;
use betterlite_core::cost::recording::hidden::record_hidden;
use betterlite_core::cost::recording::success::{record_success, success_response};
use betterlite_core::cost::recording::{CostRecorder, VertexRegionNormalizer};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::ports::SuccessCost;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use betterlite_vertex::gemini_response::cost_conversion::ChatUsageConversion;
use rust_decimal::Decimal;

use super::wiring::SessionSections;
use crate::cost::engine::Engine;
use crate::cost::settings::{Settings, SettingsError, SettingsWire};

mod tests;

// The package's SuccessCost: the session's engine over its cost settings, and the provider settings the recorder reads.
pub(crate) struct RealtimeSuccessCost {
    pub(crate) engine: Engine,
    pub(crate) vertex: VertexSettings,
    pub(crate) mantle: MantleGlobals,
    pub(crate) ptu_cost_attribution: bool,
}

// The region ports borrow the engine's catalog and the session's Mantle settings for one call.
struct RegionPorts<'call> {
    view: LoadedLookup<'call>,
    mantle: MantleRegions<'call>,
}

impl VertexRegionNormalizer for RegionPorts<'_> {
    fn region(&self, model: &str, configured: Option<&str>) -> String {
        CatalogRegions {
            catalog: &self.view.snapshot.catalog,
        }
        .region(model, configured)
    }
}

#[async_trait]
impl SuccessCost for RealtimeSuccessCost {
    async fn response_cost(
        &self,
        state: &mut LoggingState,
        result: &SuccessResult,
    ) -> Option<Decimal> {
        let ports = self.ports();
        record_success(&self.recorder(&ports), state, result).await
    }

    fn hidden_cost(&self, state: &mut LoggingState, result: &SuccessResult, cost: Decimal) {
        let ports = self.ports();
        let call_type = state.call_type.clone();
        let response = success_response(&call_type, result);
        record_hidden(&self.recorder(&ports), state, response, cost);
    }
}

impl RealtimeSuccessCost {
    // One engine per session over the cost settings Python sent, beside the provider settings the session loaded.
    pub(crate) fn build(
        sections: &SessionSections,
        wire: SettingsWire,
    ) -> Result<Self, SettingsError> {
        Ok(Self {
            engine: Engine {
                settings: Settings::build(wire)?,
            },
            vertex: sections.vertex.clone(),
            mantle: sections.cost.mantle.clone(),
            ptu_cost_attribution: sections.cost.ptu_cost_attribution,
        })
    }

    fn ports(&self) -> RegionPorts<'_> {
        RegionPorts {
            view: self.engine.settings.lookup.load(),
            mantle: MantleRegions {
                globals: &self.mantle,
            },
        }
    }

    // The engine's lookup prices and names the provider, and the engine itself is the calculator.
    fn recorder<'call>(
        &'call self,
        ports: &'call RegionPorts<'call>,
    ) -> CostRecorder<'call, LoadedLookup<'call>> {
        CostRecorder {
            calculator: &self.engine,
            lookup: &ports.view,
            inference: &ports.view,
            conversion: &ChatUsageConversion,
            regions: ports,
            mantle: &ports.mantle,
            vertex: &self.vertex,
            ptu_cost_attribution: self.ptu_cost_attribution,
        }
    }
}
