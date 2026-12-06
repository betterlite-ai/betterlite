use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use chrono::{DateTime, Utc};

use crate::model_reload::live_ids::live_model_ids_snapshot;
// ast-grep-ignore: no-long-names
use crate::model_reload::verdict::raise_if_reload_degraded_serving as raise_if_degraded;
use crate::model_reload::verdict::{ReloadState, WrittenModel};

use super::caller::Caller;
use super::error::{
    ADMIN_REQUIRED, BlockFailure, CONFIG_MODEL, STORAGE_DISABLED, proxy_failure, unknown_model,
    update_failure,
};
use super::reload::WriteReload;
use super::request::BlockModelRequest;
use super::store::ModelBlockStore;

// The blocked value the routes ask for; action is also the audit action and the word in the degraded message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockedState {
    Blocked,
    Unblocked,
}

impl BlockedState {
    const fn action(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Unblocked => "unblocked",
        }
    }
}

// Everything _set_model_blocked_status reads besides the request and caller: the row store, the flag, the config deployments, the reload verdict's liveness inputs and the clock.
pub struct Dependencies<'deps> {
    pub store: &'deps dyn ModelBlockStore,
    pub store_model_in_db: bool,
    pub config_model_ids: &'deps [String],
    pub catalog: Option<&'deps CatalogHandle>,
    pub environment: Option<&'deps str>,
    pub now: DateTime<Utc>,
}

pub async fn set_model_blocked_status(
    request: &BlockModelRequest,
    caller: &Caller<'_>,
    state: BlockedState,
    dependencies: &Dependencies<'_>,
    reload: &mut dyn WriteReload,
) -> Result<JsonObject, BlockFailure> {
    let result = set_blocked(request, caller, state, dependencies, reload).await;
    if let Err(failure) = &result {
        tracing::error!("Error in model {}: {failure:?}", state.action());
    }
    result
}

async fn set_blocked(
    request: &BlockModelRequest,
    caller: &Caller<'_>,
    state: BlockedState,
    dependencies: &Dependencies<'_>,
    reload: &mut dyn WriteReload,
) -> Result<JsonObject, BlockFailure> {
    if !dependencies.store.connected() {
        return Err(BlockFailure::DatabaseNotConnected);
    }
    if !dependencies.store_model_in_db {
        return Err(proxy_failure(
            STORAGE_DISABLED.to_owned(),
            ProxyErrorTypes::ValidationError,
            400,
            None,
        ));
    }
    if !caller.is_proxy_admin {
        return Err(proxy_failure(
            ADMIN_REQUIRED.to_owned(),
            ProxyErrorTypes::AuthError,
            403,
            Some("blocked".to_owned()),
        ));
    }
    let found = dependencies
        .store
        .find_row(&request.model_id)
        .await
        .map_err(|error| update_failure(&error))?;
    if found.is_none() {
        if dependencies
            .config_model_ids
            .iter()
            .any(|model_id| model_id == &request.model_id)
        {
            return Err(proxy_failure(
                CONFIG_MODEL.to_owned(),
                ProxyErrorTypes::ValidationError,
                400,
                None,
            ));
        }
        return Err(unknown_model(&request.model_id));
    }
    let updated_by = caller
        .user_id
        .filter(|user_id| !user_id.is_empty())
        .unwrap_or(LITELLM_PROXY_ADMIN_NAME);
    let updated_at = dependencies
        .now
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    let row = dependencies
        .store
        .update_blocked(
            &request.model_id,
            matches!(state, BlockedState::Blocked),
            updated_by,
            &updated_at,
        )
        .await
        .map_err(|error| update_failure(&error))?;

    // LiteLLM snapshots the live ids, runs its reload, schedules the audit write, then judges the reload.
    let live_before_reload = live_model_ids_snapshot(dependencies.catalog);
    let reload_outcome = reload.reload_after_write().await;
    let written = [WrittenModel {
        id: request.model_id.clone(),
        model_info: row.get("model_info").cloned().unwrap_or(Json::Null),
    }];
    let verdict_state = ReloadState {
        before: &live_before_reload,
        written: &written,
        still_desired: reload_outcome.still_desired.as_ref(),
        live_after: reload_outcome.live_after.as_ref(),
        catalog: dependencies.catalog,
        environment: dependencies.environment,
    };
    raise_if_degraded(&verdict_state, state.action()).map_err(BlockFailure::Proxy)?;
    Ok(row)
}
