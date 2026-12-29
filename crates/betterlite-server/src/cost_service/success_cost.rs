use std::sync::Arc;

use async_trait::async_trait;
use betterlite_bedrock::mantle_inputs::cost_region::MantleRegions;
use betterlite_bedrock::mantle_inputs::records::MantleGlobals;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_config::sections::vertex_credential_sources::VertexSettings;
use betterlite_core::cost::completion::lookup::LoadedLookup;
use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::hidden::record_hidden;
use betterlite_core::cost::recording::success::{record_success, success_response};
use betterlite_core::cost::recording::{CostCalculation, CostRecorder};
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_success::ports::SuccessCost;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;
use betterlite_vertex::gemini_response::cost_conversion::ChatUsageConversion;
use rust_decimal::Decimal;

use super::CostService;
use super::calculation::{RecordedCost, ServiceCost};
use super::view::ChargeView;
use crate::app::inference::router_completion::assemble::attempt_mantle;
use crate::spend::estimates::counter::TokenizerCounter;
use crate::state::ServerState;

mod tests;

pub(crate) struct ProxySuccessCost {
    service: Arc<CostService<ProviderFormulas>>,
    counter: Arc<dyn BillingTokenCounter>,
    vertex: VertexSettings,
    mantle: MantleGlobals,
    ptu_cost_attribution: bool,
}

struct Ports<'call> {
    service: ServiceCost<'call>,
    lookup: &'call LoadedLookup<'call>,
    regions: CatalogRegions<'call>,
    mantle: MantleRegions<'call>,
}

impl ProxySuccessCost {
    pub(crate) fn from_state(state: &ServerState) -> Option<Arc<dyn SuccessCost>> {
        let service = state.cost_service.service.as_ref().ok()?;
        let calls = state.chat_calls().ok()?;
        let sections = &state.config.sections;
        Some(Arc::new(Self {
            service: Arc::clone(service),
            counter: Arc::new(TokenizerCounter {
                counter: Arc::clone(&calls.counter),
            }),
            vertex: sections.vertex_credential_sources.clone(),
            mantle: attempt_mantle(state),
            ptu_cost_attribution: load_ptu_cost_flag(
                &state.shared.secrets,
                &state.shared.environment,
            ),
        }))
    }

    fn ports<'call>(&'call self, lookup: &'call LoadedLookup<'call>) -> Ports<'call> {
        Ports {
            service: ServiceCost {
                service: &self.service,
                counter: self.counter.as_ref(),
            },
            lookup,
            regions: CatalogRegions {
                catalog: &lookup.snapshot.catalog,
            },
            mantle: MantleRegions {
                globals: &self.mantle,
            },
        }
    }

    const fn recorder<'call>(
        &'call self,
        ports: &'call Ports<'call>,
        calculator: &'call dyn CostCalculation,
    ) -> CostRecorder<'call, LoadedLookup<'call>> {
        CostRecorder {
            calculator,
            lookup: ports.lookup,
            inference: ports.lookup,
            conversion: &ChatUsageConversion,
            regions: &ports.regions,
            mantle: &ports.mantle,
            vertex: &self.vertex,
            ptu_cost_attribution: self.ptu_cost_attribution,
        }
    }
}

#[async_trait]
impl SuccessCost for ProxySuccessCost {
    async fn response_cost(
        &self,
        state: &mut LoggingState,
        result: &SuccessResult,
    ) -> Option<Decimal> {
        // Keep the region, price lookup and calculation on one snapshot through any reload.
        let view = Arc::new(ChargeView::load(&self.service));
        let ports = self.ports(&view.lookup);
        let calculator = RecordedCost {
            ports: &ports.service,
            view: Arc::clone(&view),
        };
        record_success(&self.recorder(&ports, &calculator), state, result).await
    }

    fn hidden_cost(&self, state: &mut LoggingState, result: &SuccessResult, cost: Decimal) {
        // Diagnostics only read prices, so they need no charge view or provider model sets.
        let lookup = self.service.lookup.load();
        let ports = self.ports(&lookup);
        let response = success_response(&state.call_type, result);
        record_hidden(
            &self.recorder(&ports, &ports.service),
            state,
            response,
            cost,
        );
    }
}
