use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::CatalogHandle;
use chrono::Utc;

use crate::model_reload::live_ids::live_model_ids_snapshot;
use crate::model_reload::verdict::{ReloadState, WrittenModel, raise_if_reload_degraded_serving};

use super::caller::Caller;
use super::error::{
    ADMIN_REQUIRED, BlockFailure, CONFIG_MODEL, STORAGE_DISABLED, proxy_failure, row_model_info,
    unknown_model, update_failure,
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
    const fn flag(self) -> bool {
        matches!(self, Self::Blocked)
    }

    const fn action(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Unblocked => "unblocked",
        }
    }
}

// Everything _set_model_blocked_status reads besides the request and caller: the row store, the flag gate,
// the config deployments for the config-based-model refusal, and the liveness inputs of the reload verdict.
pub struct Dependencies<'deps> {
    pub store: &'deps dyn ModelBlockStore,
    pub store_model_in_db: bool,
    pub config_model_ids: &'deps [String],
    pub catalog: Option<&'deps CatalogHandle>,
    pub environment: Option<&'deps str>,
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
    let updated_at = Utc::now()
        .naive_utc()
        .format("%Y-%m-%dT%H:%M:%S%.3f")
        .to_string();
    let row = dependencies
        .store
        .update_blocked(&request.model_id, state.flag(), updated_by, &updated_at)
        .await
        .map_err(|error| update_failure(&error))?;

    // LiteLLM snapshots the live ids, runs its reload, schedules the audit write, then judges the reload.
    let live_before_reload = live_model_ids_snapshot(dependencies.catalog);
    let reload_outcome = reload.reload_after_write().await;
    let written = [WrittenModel {
        id: request.model_id.clone(),
        model_info: row_model_info(&row),
    }];
    let verdict_state = ReloadState {
        before: &live_before_reload,
        written: &written,
        still_desired: reload_outcome.still_desired.as_ref(),
        live_after: reload_outcome.live_after.as_ref(),
        catalog: dependencies.catalog,
        environment: dependencies.environment,
    };
    raise_if_reload_degraded_serving(&verdict_state, state.action())
        .map_err(|exception| BlockFailure::Proxy(exception))?;
    Ok(row)
}
