use betterlite_config::sections::cooldown_decisions as section;
use betterlite_router::cooldown_decisions::failure::Seconds;
use betterlite_router::cooldown_decisions::policy::{
    AllowedFailsPolicy, CooldownPolicy, FailureThresholds,
};
use rust_decimal::Decimal;

mod tests;

#[derive(Debug, thiserror::Error)]
pub enum CooldownDecisionError {
    #[error("the failure ratio threshold {value} is not a decimal")]
    FailureRatio {
        value: f64,
        #[source]
        source: rust_decimal::Error,
    },
}

// Router.__init__: the router settings and thresholds become the cooldown decision policy the service applies
pub fn cooldown_policy(
    section: &section::Settings,
) -> Result<CooldownPolicy, CooldownDecisionError> {
    let ratio = Decimal::try_from(section.failure_ratio_threshold).map_err(|source| {
        CooldownDecisionError::FailureRatio {
            value: section.failure_ratio_threshold,
            source,
        }
    })?;
    Ok(CooldownPolicy {
        allowed_fails: section.allowed_fails,
        default_allowed_fails: section.default_allowed_fails,
        cooldown_time: Seconds(section.cooldown_time),
        disable_cooldowns: section.disable_cooldowns,
        allowed_fails_policy: section
            .allowed_fails_policy
            .as_ref()
            .map(allowed_fails_policy),
        thresholds: FailureThresholds {
            ratio,
            minimum_requests: section.minimum_requests,
            single_deployment_traffic: section.single_deployment_traffic,
        },
    })
}

const fn allowed_fails_policy(policy: &section::AllowedFailsPolicy) -> AllowedFailsPolicy {
    AllowedFailsPolicy {
        content_policy_violation_error: policy.content_policy_violation,
        bad_request_error: policy.bad_request,
        authentication_error: policy.authentication,
        timeout_error: policy.timeout,
        rate_limit_error: policy.rate_limit,
        internal_server_error: policy.internal_server,
        service_unavailable_error: policy.service_unavailable,
        bad_gateway_error: policy.bad_gateway,
        not_found_error: policy.not_found,
    }
}
