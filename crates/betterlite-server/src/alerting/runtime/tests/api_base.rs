#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_logging::outage_alerts::ports::{OutageApiBase as _, OutageDeployments as _};
use betterlite_models::catalog::ModelCatalog;
use betterlite_server::app::callbacks::alerting::outage::router::RouterOutagePorts;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server::router_views::RouterViews;

#[path = "../../../../../betterlite-router-ports/src/completion_ports/api_base/tests/deployments.rs"]
mod completion_ports;

fn deployment_base(config: &Config, id: &str) -> Option<String> {
    let views = RouterViews {
        handle: Arc::new(RouterHandle::default()),
    };
    assert!(
        views
            .handle
            .install_from_config(config, false, RouterConstruction::default())
            .unwrap()
    );
    let outage = RouterOutagePorts {
        view: views.current(),
        catalog: Arc::new(ModelCatalog::default()),
    };
    let deployment = outage.deployment(id).unwrap()?;
    outage.api_base(&deployment.model, id).unwrap()
}
