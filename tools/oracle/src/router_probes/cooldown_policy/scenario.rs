use betterlite_router::cooldown_policy::service::{
    CooldownAttempt, CooldownPolicyService, CooldownSource,
};
use betterlite_router::routing_read_batch::{RequestReads, RoutingReadBatch};
use betterlite_router::routing_state_store::RoutingStateStore;

use super::fixtures::{DeploymentDescription, ProbeFixture, RouterSpec, clock_at};
use super::{ActiveOutput, Output, Payload};

pub(super) async fn scenario(payload: &Payload) -> Result<Output, String> {
    let now_millis = i64::try_from(payload.now_millis).map_err(|error| error.to_string())?;
    let clock = clock_at(now_millis)?;
    let router = router_spec(payload);
    let deployments = deployment_descriptions(payload);
    let fixture = ProbeFixture::build(&router, &deployments, &clock)?;
    for _ in 0..payload.minute.successes {
        fixture
            .counters
            .increment_successes_for_minute(&payload.target)
            .map_err(|error| error.to_string())?;
    }
    let cooled = run_failures(payload, &fixture).await?;
    Ok(Output {
        cooled,
        events: fixture.recorder.events(),
        active: active_cooldowns(payload, &fixture.service).await?,
        failures_for_minute: fixture.counters.failures_for_minute(&payload.target),
    })
}

const fn router_spec(payload: &Payload) -> RouterSpec {
    RouterSpec {
        allowed_fails: payload.router.allowed_fails,
        default_allowed_fails: payload.router.default_allowed_fails,
        cooldown_time: payload.router.cooldown_time,
        disable_cooldowns: payload.router.disable_cooldowns,
        allowed_fails_policy: None,
    }
}

fn deployment_descriptions(payload: &Payload) -> Vec<DeploymentDescription> {
    payload
        .deployments
        .iter()
        .map(|deployment| DeploymentDescription {
            id: deployment.id.clone(),
            model_name: deployment.model_name.clone(),
            model: deployment.model.clone(),
            api_base: deployment.api_base.clone(),
            provider_default: false,
            allowed_fails: None,
            params_cooldown_time: None,
            info_cooldown_time: None,
            team_id: None,
            team_public_model_name: None,
        })
        .collect()
}

async fn run_failures(payload: &Payload, fixture: &ProbeFixture) -> Result<Vec<bool>, String> {
    let mut cooled = Vec::new();
    for _ in 0..payload.failures {
        let attempt = CooldownAttempt {
            deployment_id: &payload.target,
            failure: &payload.failure,
            exception: "probe failure",
            header_retry_after: None,
            requested_model_group: None,
        };
        let result = fixture
            .cooling(CooldownSource::Callback(&attempt))
            .await
            .map_err(|error| error.to_string())?;
        cooled.push(result);
    }
    Ok(cooled)
}

async fn active_cooldowns(
    payload: &Payload,
    service: &CooldownPolicyService<RoutingStateStore>,
) -> Result<Vec<ActiveOutput>, String> {
    let mut model_ids = Vec::with_capacity(payload.deployments.len());
    for deployment in &payload.deployments {
        model_ids.push(deployment.id.clone());
    }
    let mut batch = RoutingReadBatch::default();
    let mut request = RequestReads::default();
    let entries = service
        .cooldown_debug_info(&mut batch, &mut request, &model_ids)
        .await
        .map_err(|error| error.to_string())?;
    let mut active = Vec::with_capacity(entries.len());
    for cooldown in &entries {
        let cooldown_time = cooldown.record.cooldown_time;
        active.push(ActiveOutput {
            model_id: cooldown.model_id.clone(),
            status_code: cooldown.record.status_code.clone(),
            cooldown_time: format!("{cooldown_time:.6}"),
        });
    }
    Ok(active)
}
