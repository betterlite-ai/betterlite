use super::{Resolved, named_deployment, narrowed_pool};
use crate::deployment_catalog::types::Candidates;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::error::RoutingError;
use crate::router_core::route::{RouteContext, no_deployment_error};

// Router.async_get_healthy_deployments: the one deployment a request names, or the pool every filter leaves before a strategy picks
pub async fn pool(
    context: &RouteContext<'_>,
    resolved: Resolved,
) -> Result<Vec<DeploymentSpec>, RoutingError> {
    let Resolved { route, candidates } = resolved;
    let deployments = match candidates {
        Candidates::Single(named) => vec![named_deployment(context, &route, *named).await?],
        Candidates::Pool(rows) => {
            narrowed_pool(context, &route.group, rows)
                .await?
                .deployments
        }
    };
    if deployments.is_empty() {
        return Err(no_deployment_error(context, &route));
    }
    Ok(deployments)
}
