use crate::coordination_redis_routes::reply::SettingsResponse;
use crate::coordination_redis_routes::settings::SettingsFailure;
use crate::coordination_redis_routes::state::CoordinationRedisRoutesState;

// LiteLLM's get handler: the current block, its source, then values and a fresh field catalog.
pub async fn settings_response(
    state: &CoordinationRedisRoutesState,
) -> Result<SettingsResponse, SettingsFailure> {
    let current = state.settings.current().await?;
    #[cfg(not(feature = "testing"))]
    let source = state
        .settings
        .live_source(current.as_ref(), state.cache_is_redis, &state.secrets)
        .await?;
    #[cfg(feature = "testing")]
    let source = match state.probe.fixture_secrets() {
        Some(secrets) => {
            state
                .settings
                .live_source(current.as_ref(), state.cache_is_redis, secrets)
                .await?
        }
        None => state
            .settings
            .source(current.as_ref(), state.cache_is_redis, &state.environment),
    };
    Ok(SettingsResponse {
        values: state.settings.values(current.as_ref()),
        fields: state.settings.fields(current.as_ref()),
        source,
    })
}
