use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use tokio::time::timeout;

use crate::coordination_redis_routes::errors::RouteError;
use crate::coordination_redis_routes::probe::DisposableRedis;
use crate::coordination_redis_routes::reply::TestResponse;
use crate::coordination_redis_routes::state::CoordinationRedisRoutesState;

const PING_TIMEOUT: Duration = Duration::from_secs(5);

// litellm formats its 5.0 second wait_for timeout as "5.0s".
const TIMEOUT_MESSAGE: &str = "Connection timed out after 5.0s";

const HEALTHY: &str = "healthy";
const UNHEALTHY: &str = "unhealthy";

// LiteLLM's check_coordination_redis_connection: no database or storage guard, a throwaway client.
pub async fn checked_connection(
    state: &CoordinationRedisRoutesState,
    incoming: &JsonValue,
) -> Result<TestResponse, RouteError> {
    let saved = state.settings.current().await.map_err(RouteError::Read)?;
    let settings = state.settings.merge_over_saved(incoming, saved.as_ref());
    let params = state
        .settings
        .validated_params(&settings)
        .await
        .map_err(RouteError::from_validation)?;
    let redis = match state.probe.build(&params).await {
        Ok(redis) => redis,
        // A constructor failure is a health verdict, not a 500.
        Err(failure) => return Ok(unhealthy(state, &settings, &failure.message)),
    };
    let answer = probe_answer(state, &settings, redis.as_ref()).await;
    // LiteLLM always disconnects in its finally block and suppresses a disconnect error.
    let _disconnected = redis.disconnect().await;
    Ok(answer)
}

async fn probe_answer(
    state: &CoordinationRedisRoutesState,
    settings: &JsonValue,
    redis: &dyn DisposableRedis,
) -> TestResponse {
    match timeout(PING_TIMEOUT, redis.ping()).await {
        Err(_elapsed) => TestResponse {
            status: UNHEALTHY,
            error: Some(TIMEOUT_MESSAGE.to_owned()),
        },
        Ok(Ok(())) => TestResponse {
            status: HEALTHY,
            error: None,
        },
        Ok(Err(failure)) => unhealthy(state, settings, &failure.message),
    }
}

fn unhealthy(
    state: &CoordinationRedisRoutesState,
    settings: &JsonValue,
    message: &str,
) -> TestResponse {
    TestResponse {
        status: UNHEALTHY,
        error: Some(state.settings.scrub(message, settings)),
    }
}
