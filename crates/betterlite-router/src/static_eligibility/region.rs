use betterlite_models::decisions::Json;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::static_eligibility::filter::Cause;
use crate::static_eligibility::request::RequestFacts;

// is_region_allowed: a deployment passes only when its own litellm_params.region_name equals the allowed region.
pub fn filter_region(
    deployments: Vec<DeploymentSpec>,
    facts: &RequestFacts,
    causes: &mut Vec<Cause>,
) -> Vec<DeploymentSpec> {
    let Some(allowed) = facts.allowed_model_region.as_deref() else {
        return deployments;
    };
    let mut kept = Vec::new();
    for deployment in deployments {
        let region = match deployment.litellm_params.get("region_name") {
            Some(Json::Text(region)) => Some(region.as_str()),
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_),
            )
            | None => None,
        };
        if region == Some(allowed) {
            kept.push(deployment);
        } else {
            causes.push(Cause::Region {
                model_name: deployment.model_name.clone(),
            });
        }
    }
    kept
}
