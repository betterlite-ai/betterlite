use crate::coordination_redis_routes::reply::SettingsResponse;
use crate::coordination_redis_routes::settings::SettingsFailure;
use crate::coordination_redis_routes::state::CoordinationRedisRoutesState;

// LiteLLM's get handler: the current block, its source, then values and a fresh field catalog.
pub async fn settings_response(
    state: &CoordinationRedisRoutesState,
) -> Result<SettingsResponse, SettingsFailure> {
    let current = state.settings.current().await?;
    let environment = state.environment.lock().await;
    let source = state
        .settings
        .source(current.as_ref(), state.cache_is_redis, &environment);
    drop(environment);
    Ok(SettingsResponse {
        values: state.settings.values(current.as_ref()),
        fields: state.settings.fields(current.as_ref()),
        source,
    })
}
