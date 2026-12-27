use std::sync::{Arc, Mutex, PoisonError};

use axum::{
    Router,
    extract::{Request, State},
    http::{Method, StatusCode},
    response::Response,
};
use betterlite_auth::auth_model_patterns::view::{Deployment, DeploymentView};
use betterlite_router::{
    catalog_updates::catalog::DeploymentCatalog, deployment_identity::spec::DeploymentSpec,
};
use betterlite_server_ops::prompt_cache_routes::{self, requests::RequestsState};
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{Catalog, Host, Prices, Resources};
use crate::proxy_logging::state::callbacks::callbacks;
use crate::router_views::RouterViews;

pub(super) struct Predictions {
    pub(super) routers: Arc<RouterViews>,
    pub(super) resources: Arc<Resources>,
    pub(super) aliases: DeploymentView,
    pub(super) listing: Arc<RequestsState<Prices>>,
    pub(super) mounted: Mutex<Option<Mounted>>,
}

// PredictionHost lends its deployments to both arms, so keep their router until the last comparison finishes.
#[derive(Clone)]
pub(super) struct Mounted {
    catalog: Option<Arc<DeploymentCatalog>>,
    app: Router,
}

pub(super) async fn dispatch(
    State(predictions): State<Arc<Predictions>>,
    request: Request,
) -> Result<Response, StatusCode> {
    if request.method() == Method::POST {
        // The synchronous transform check reads the list published by this enumeration.
        let _listed = callbacks(&predictions.resources.logging).await;
    }
    let app = predictions.current().map_err(|error| {
        tracing::error!(%error, "could not read prompt-cache deployment metadata");
        StatusCode::SERVICE_UNAVAILABLE
    })?;
    let Ok(reply) = app.oneshot(request).await;
    Ok(reply)
}

impl Predictions {
    fn current(&self) -> Result<Router, serde_json::Error> {
        let catalog = self
            .routers
            .current()
            .map(|view| view.router.catalog_snapshot());
        let installed = self
            .mounted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(previous) = installed {
            let same = match (&catalog, &previous.catalog) {
                (Some(new), Some(old)) => Arc::ptr_eq(new, old),
                (None, None) => true,
                (None, Some(_)) | (Some(_), None) => false,
            };
            if same {
                return Ok(previous.app);
            }
        }
        let mut access = self.aliases.clone();
        if let Some(current) = &catalog {
            access.deployments = current
                .models
                .iter()
                .map(deployment)
                .collect::<Result<_, _>>()?;
        }
        let host = Host {
            resources: Arc::clone(&self.resources),
            catalog: catalog.as_ref().map(Arc::clone).map(Catalog),
            access,
        };
        let app = prompt_cache_routes::router(Arc::new(host), Arc::clone(&self.listing));
        let next = Mounted {
            catalog,
            app: app.clone(),
        };
        *self.mounted.lock().unwrap_or_else(PoisonError::into_inner) = Some(next);
        Ok(app)
    }
}

#[derive(Deserialize)]
struct Access {
    access_groups: Option<Vec<String>>,
    team_id: Option<String>,
    team_public_model_name: Option<String>,
}

fn deployment(spec: &DeploymentSpec) -> Result<Deployment, serde_json::Error> {
    let metadata: Access = serde_json::from_value(serde_json::to_value(&spec.model_info)?)?;
    Ok(Deployment {
        model_name: spec.model_name.clone(),
        access_groups: metadata.access_groups.unwrap_or_default(),
        team_id: metadata.team_id,
        team_public_model_name: metadata.team_public_model_name,
    })
}
