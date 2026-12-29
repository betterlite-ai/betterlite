use std::sync::Arc;
use std::time::SystemTime;

use betterlite_core::cost::prepare::BillingTokenCounter;
use betterlite_core::cost::recording::answer_parts::AnswerParts;
use betterlite_core::cost::recording::breakdown::{CalculatedCost, Capture};
use betterlite_core::cost::recording::identity::resolve_vertex_location;
use betterlite_core::cost::recording::{CostCalculation, CostRequest, PortFailure};
use betterlite_core::cost::special::policy::ModelResolver as _;
use betterlite_models::model_registration::JsonObject;
use betterlite_provider::pricing::grounding::ProviderFormulas;
use betterlite_vertex::endpoint_target::cost_region::CatalogRegions;

use super::response;
use super::view::ChargeView;
use super::{Call, CostService};

mod tests;

pub struct ServiceCost<'call> {
    pub service: &'call CostService<ProviderFormulas>,
    pub counter: &'call dyn BillingTokenCounter,
}

#[async_trait::async_trait]
impl CostCalculation for ServiceCost<'_> {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        let bound = RecordedCost {
            ports: self,
            view: Arc::new(ChargeView::load(self.service)),
        };
        let Some(params) = request.logging.params else {
            return bound.calculate(request).await;
        };
        let location = bound.router_location(request, params);
        bound.calculate_at(request, location.as_deref()).await
    }
}

pub(crate) struct RecordedCost<'call> {
    pub(crate) ports: &'call ServiceCost<'call>,
    pub(crate) view: Arc<ChargeView<'call>>,
}

#[async_trait::async_trait]
impl CostCalculation for RecordedCost<'_> {
    async fn calculate(&self, request: &CostRequest<'_>) -> Result<CalculatedCost, PortFailure> {
        self.calculate_at(request, request.vertex_location).await
    }
}

impl RecordedCost<'_> {
    // Router metadata carries the original parameters. Select the endpoint on the pinned catalog.
    fn router_location(&self, request: &CostRequest<'_>, params: &JsonObject) -> Option<String> {
        let lookup = &self.view.lookup;
        let inferred = request
            .custom_llm_provider
            .is_none()
            .then(|| lookup.resolve_model(request.model).ok())
            .flatten();
        let provider = request
            .custom_llm_provider
            .or_else(|| inferred.as_ref().map(|model| model.provider.slug()));
        resolve_vertex_location(
            provider,
            [request.optional_params, params],
            request.model,
            &self.ports.service.vertex,
            &CatalogRegions {
                catalog: &lookup.snapshot.catalog,
            },
        )
    }

    async fn calculate_at(
        &self,
        request: &CostRequest<'_>,
        location: Option<&str>,
    ) -> Result<CalculatedCost, PortFailure> {
        let parts = AnswerParts::read(request)?;
        let mut args = parts.completion_args(request);
        args.charge.vertex_location = location;
        let call = Call {
            args: &args,
            counter: self.ports.counter,
        };
        let mut clock = SystemTime::now;
        let mut captured = Capture::default();
        let amount = response::response_cost_with_view(
            (self.ports.service, Arc::clone(&self.view)),
            &call,
            request.cache_hit,
            &mut clock,
            Some(&mut captured),
        )
        .await?;
        Ok(CalculatedCost {
            amount,
            breakdown: captured.breakdown,
        })
    }
}
