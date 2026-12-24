use betterlite_models::decisions::Json;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::static_eligibility::filter::Cause;

// The two request counts _pre_call_checks reads for one deployment id: the router's own counter and the group's usage window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RpmCounts {
    pub local: i64,
    pub window: i64,
}

// What a router answers for one deployment id: its counts, or that the routing strategy skips the check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpmUsage {
    Skipped,
    Counted(RpmCounts),
}

// RouterRateLimitErrorBasic: every deployment that fit the context window sat at its rpm.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("No deployments available for selected model.")]
pub struct RateLimited {
    pub model: String,
}

// What the rpm check kept, and whether it dropped any deployment, which sets _rate_limit_error.
#[must_use]
#[derive(Debug)]
pub struct RpmFiltered {
    pub deployments: Vec<DeploymentSpec>,
    pub limited: bool,
}

// isinstance(rpm, int) holds for a bool too, so true is 1 and false is 0; a float or a string is no limit.
fn integer_rpm(deployment: &DeploymentSpec) -> Option<i64> {
    match deployment.litellm_params.get("rpm") {
        Some(Json::Number(number)) => number.as_i64(),
        Some(Json::Bool(flag)) => Some(i64::from(*flag)),
        Some(Json::Null | Json::Text(_) | Json::List(_) | Json::Object(_)) | None => None,
    }
}

// The RPM CHECK of _pre_call_checks: a deployment whose integer rpm is at or below its larger count leaves the pool.
// `usage` answers Skipped when the router's routing strategy skips the check.
pub fn filter_rpm<C>(
    deployments: Vec<DeploymentSpec>,
    usage: C,
    causes: &mut Vec<Cause>,
) -> RpmFiltered
where
    C: Fn(&str) -> RpmUsage,
{
    let mut kept = Vec::new();
    let mut limited = false;
    for deployment in deployments {
        let seen = usage(deployment.id().unwrap_or_default());
        let at_limit = match (integer_rpm(&deployment), seen) {
            (Some(rpm), RpmUsage::Counted(count)) => rpm <= count.local.max(count.window),
            (None, _) | (_, RpmUsage::Skipped) => false,
        };
        if at_limit {
            limited = true;
            causes.push(Cause::RateLimit {
                model_name: deployment.model_name.clone(),
            });
        } else {
            kept.push(deployment);
        }
    }
    RpmFiltered {
        deployments: kept,
        limited,
    }
}
