use std::sync::Arc;

use betterlite_bedrock::mantle_inputs::cost_region::MantleRegions;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::{CostRecorder, RecordInput};
use betterlite_logging::logging_state::LoggingState;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use betterlite_vertex::gemini_response::cost_conversion::ChatUsageConversion;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;

use crate::cost_service::CostService;
use crate::cost_service::calculation::ServiceCost;
use crate::stream_usage_cost::StreamCostRecorder;

// B1717's _response_cost_calculator over the server's one cost service, for the stream cost injection and the Vertex Live turns
pub struct ServiceRecorder {
    pub service: Arc<CostService<ProviderFormulas>>,
    pub counter: Arc<dyn BillingTokenCounter>,
    pub vertex: VertexSettings,
    pub mantle: MantleGlobals,
    pub ptu_cost_attribution: bool,
}

impl StreamCostRecorder for ServiceRecorder {
    fn response_cost(&self, log: &mut LoggingState, input: RecordInput<'_>) -> Option<Decimal> {
        let lookup = &self.service.lookup;
        let calculator = ServiceCost {
            service: self.service.as_ref(),
            counter: self.counter.as_ref(),
        };
        let loaded = lookup.model_cost.load();
        let regions = CatalogRegions {
            catalog: &loaded.catalog,
        };
        let mantle = MantleRegions {
            globals: &self.mantle,
        };
        let recorder = CostRecorder {
            calculator: &calculator,
            lookup,
            inference: lookup,
            conversion: &ChatUsageConversion,
            regions: &regions,
            mantle: &mantle,
            vertex: &self.vertex,
            ptu_cost_attribution: self.ptu_cost_attribution,
        };
        // the port is sync and the cost pipeline settles within one poll, as B068Costs reads it, so a pending answer prices nothing
        recorder.record(log, input).now_or_never().flatten()
    }
}
