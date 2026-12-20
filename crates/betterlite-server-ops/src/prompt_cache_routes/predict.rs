mod counter;
pub mod host;
pub(super) mod prepare;
mod reason;
mod serialization;
mod tests;
pub mod wire;

use self::{
    counter::CapacityCounter,
    host::PredictionHost,
    prepare::{CallerFacts, Prepared, capacity_data},
    wire::{CachePredictionRequest, CachePredictionResponse, compose},
};
use super::error::RouteError;
use axum::{
    Json,
    body::Bytes,
    extract::{Extension, FromRequest as _, Request, State},
};
use betterlite_anthropic::{
    cache_aware_routing::{
        AnthropicCacheRouting, deployment::ArmRequest, types::CachePredictionArm,
    },
    cache_plan::parse_prompt,
};
use betterlite_auth::{
    auth_request_models::{
        RequestedModels, catalog::DeploymentRecord, managed::prediction_deployments,
    },
    entity_model_access::resolved::can_key_call_resolved_model,
    resolved_key::auth::UserAPIKeyAuth,
};
use betterlite_models::decisions::Json as ModelJson;
use betterlite_server_base::{auth_context::AuthContext, json_body::decode_body};
use secrecy::ExposeSecret;
use std::sync::Arc;
use tokio::sync::Mutex;

pub(super) async fn handle<H>(
    State(host): State<Arc<H>>,
    authentication: Option<Extension<AuthContext>>,
    request: Request,
) -> Result<Json<CachePredictionResponse>, RouteError>
where
    H: PredictionHost,
{
    let Some(Extension(context)) = authentication else {
        return Err(RouteError::Unauthenticated);
    };
    let caller = context
        .principal
        .source_key
        .0
        .as_ref()
        .ok_or(RouteError::Unauthenticated)?;
    let (parts, body) = request.into_parts();
    let cached = parts.extensions.get().cloned();
    let headers = parts.headers.clone();
    let bytes = Bytes::from_request(Request::from_parts(parts, body), &()).await?;
    let input: CachePredictionRequest = decode_body(&bytes)?;
    input.validate()?;
    let prepared = Prepared {
        input,
        headers,
        cached,
        bytes,
    };
    Ok(Json(compare(host.as_ref(), caller, &prepared).await?))
}

async fn deployments<H>(
    host: &H,
    caller: &UserAPIKeyAuth,
    input: &CachePredictionRequest,
    team: Option<&str>,
) -> Result<(DeploymentRecord, DeploymentRecord), RouteError>
where
    H: PredictionHost,
{
    let catalog = host.catalog().ok_or(RouteError::NoRouter)?;
    let pair = prediction_deployments(
        &input.current_deployment_id,
        &input.candidate_deployment_id,
        Some(catalog),
        team,
    )?
    .ok_or(RouteError::NoDeployment)?;
    for record in [&pair.0, &pair.1] {
        can_key_call_resolved_model(
            &RequestedModels::One(record.model_name.clone()),
            caller,
            &host.access_context(),
            &host.access_dependencies(),
        )
        .await?;
    }
    Ok(pair)
}

pub(super) async fn compare<H>(
    host: &H,
    caller: &UserAPIKeyAuth,
    prepared: &Prepared,
) -> Result<CachePredictionResponse, RouteError>
where
    H: PredictionHost,
{
    let facts: CallerFacts = serde_json::from_slice(&serde_json::to_vec(caller)?)?;
    let pair = deployments(host, caller, &prepared.input, facts.team_id.as_deref()).await?;
    let prefix = parse_prompt(&serde_json::to_string(&prepared.input.request)?);
    let identity = facts
        .api_key
        .as_ref()
        .map(ExposeSecret::expose_secret)
        .unwrap_or_default();
    if let Some(reason) = reason::unsupported(host, &facts, prepared, prefix.is_none()) {
        return Ok(reason::response(&prepared.input, reason));
    }
    let routing = AnthropicCacheRouting {
        body: ModelJson::Object(prepared.input.request.clone()),
        prefix: prefix.ok_or(RouteError::NoDeployment)?,
        requested_output_limit: 0,
    };
    let data = capacity_data(prepared, &facts)?;
    let context = prepare::Comparison {
        host,
        caller,
        identity,
        routing: &routing,
        data: &data,
    };
    let current = host.deployment(&pair.0).ok_or(RouteError::NoDeployment)?;
    let candidate = host.deployment(&pair.1).ok_or(RouteError::NoDeployment)?;
    let stay = predict(&context, &pair.0).await?;
    let switch = if current.deployment_id == candidate.deployment_id {
        stay.clone()
    } else {
        predict(&context, &pair.1).await?
    };
    Ok(compose(stay, switch))
}

async fn predict<H>(
    context: &prepare::Comparison<'_, H>,
    record: &DeploymentRecord,
) -> Result<CachePredictionArm, RouteError>
where
    H: PredictionHost,
{
    let host = context.host;
    let counter = CapacityCounter {
        host,
        limiter: host.limiter().ok_or(RouteError::NoRouter)?,
        caller: context.caller,
        model: &record.model_name,
        data: context.data,
        failure: Mutex::new(None),
    };
    let input = ArmRequest {
        deployment: host.deployment(record).ok_or(RouteError::NoDeployment)?,
        caller_key_hash: context.identity,
        checked_at: host.access_dependencies().now,
    };
    let resolution = host.resolution();
    let arm = context
        .routing
        .predict(&input, &counter, &host.services(&resolution))
        .await;
    if let Some(error) = counter.failure.into_inner() {
        return Err(RouteError::Capacity(error));
    }
    Ok(arm)
}
