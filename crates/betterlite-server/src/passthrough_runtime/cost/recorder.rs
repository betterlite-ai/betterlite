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

use super::B068Costs;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::cost_service::CostService;
use crate::cost_service::calculation::{RecordedCost, ServiceCost};
use crate::cost_service::view::ChargeView;
use crate::state::ServerState;
use crate::stream_usage_cost::{StreamCostCalculator, StreamCostRecorder};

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
        let ports = ServiceCost {
            service: self.service.as_ref(),
            counter: self.counter.as_ref(),
        };
        let calculator = RecordedCost {
            ports: &ports,
            view: Arc::new(ChargeView::load(ports.service)),
        };
        let lookup = &calculator.view.lookup;
        let regions = CatalogRegions {
            catalog: &lookup.snapshot.catalog,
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

// The recorder and the model-name fallback every stream cost injector prices with
pub struct StreamCostPorts {
    pub recorder: Arc<dyn StreamCostRecorder>,
    pub calculator: Arc<dyn StreamCostCalculator>,
}

// Both over the server's one cost service; None while the cost slot holds its build error, since nothing can price a frame then
#[must_use]
pub fn server_stream_costs(
    state: &ServerState,
    counter: Arc<dyn BillingTokenCounter>,
    ptu_cost_attribution: bool,
) -> Option<StreamCostPorts> {
    let service = state.cost_service.service.as_ref().ok()?;
    let recorder = ServiceRecorder {
        service: Arc::clone(service),
        counter: Arc::clone(&counter),
        vertex: state.config.sections.vertex_credential_sources.clone(),
        mantle: attempt_mantle(state),
        ptu_cost_attribution,
    };
    let calculator = B068Costs {
        service: Arc::clone(service),
        counter,
    };
    Some(StreamCostPorts {
        recorder: Arc::new(recorder),
        calculator: Arc::new(calculator),
    })
}
