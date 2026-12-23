use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_model_info::discovery::{
    CatalogSnapshot, get_discovered_model_info,
};
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::model_info_search::enrich::{ModelInfoCatalog, RouterSource};
use crate::proxy_router::handle::RouterHandle;

// B10260's adapter carries an out-of-scope expect(dead_code) that a production use would leave unfulfilled.
pub(super) struct RouterPorts {
    pub(super) router: Arc<ProxyRouter>,
    pub(super) live_router: Arc<RouterHandle>,
}

#[async_trait]
impl ModelInfoCatalog for RouterPorts {
    async fn model_info(&self, model: &str, provider: Option<&str>) -> Option<JsonObject> {
        let Some(live) = self.live_router.get() else {
            return self.router.model_info(model, provider);
        };
        live.model_info(model, provider)
    }
}

impl RouterSource for RouterPorts {
    // LiteLLM writes str() of a cached Python client here, an object repr docs/compatibility.md leaves out
    fn async_client_name(&self, _model_id: Option<&str>) -> Option<String> {
        None
    }

    fn discovered_model_info(&self, model_id: Option<&str>) -> JsonObject {
        let catalog = self.router.catalog_snapshot();
        let snapshot = CatalogSnapshot { catalog: &catalog };
        get_discovered_model_info(&snapshot, &self.router.discovery, model_id)
    }
}
