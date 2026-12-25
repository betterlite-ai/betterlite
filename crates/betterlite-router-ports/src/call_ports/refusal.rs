use super::chains::{ProviderTables, RefusalCall, refusal_available};
use crate::router_source::RouterSource;
use betterlite_config::sections::fallback_plans;
use betterlite_core::api::messages_options::refusal::safeguard_refusal_stop_details;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_categories::contracts::RefusalResponse;
use betterlite_sdk::{call_setup::RequestMap, router_generic::ports::RefusalChecks};
use std::sync::Arc;
#[derive(Default)]
pub struct RefusalConfig {
    pub settings: fallback_plans::Settings,
}
pub struct RefusalChecksAdapter {
    pub source: Arc<dyn RouterSource>,
    pub config: Arc<RefusalConfig>,
}
impl RefusalChecks for RefusalChecksAdapter {
    fn raises(
        &self,
        function_name: &str,
        model: &str,
        response: &Json,
        request: &RequestMap,
    ) -> bool {
        let Ok(router) = self.source.current() else {
            return false;
        };
        let kind = match safeguard_refusal_stop_details(response) {
            Some(_) => RefusalResponse::RefusalWithStopDetails,
            None => RefusalResponse::NotRefusal,
        };
        let loaded = router.lookup.model_cost.load();
        let tables = ProviderTables::new(router.as_ref(), &loaded);
        let names = tables.provider_names();
        let call = RefusalCall(function_name, kind);
        refusal_available(request, model, &self.config.settings, &names, &call)
    }
}
