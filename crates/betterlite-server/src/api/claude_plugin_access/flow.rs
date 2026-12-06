use std::sync::Arc;

use axum::Json;
use axum::extract::{RawQuery, State};
use axum::response::{IntoResponse as _, Response};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_plugin_access::{
    ClaudePluginAccessInput, ClaudePluginAccessResult, MarketplacePluginRow,
};
use betterlite_core::api::claude_plugin_policy::{
    PluginCaller, PluginRecord, SkillVisibility, skill_visibility,
};
use secrecy::ExposeSecret as _;

use super::error::ClaudePluginAccessError;
use super::store::StoredMarketplacePlugin;
use super::wire::{self, MarketplaceQuery};
use super::{ClaudePluginAccessState, decode_claude_plugin_access};
use crate::api::claude_plugin_read::ClaudePluginReadDecodeError;

pub(super) async fn marketplace(
    State(state): State<Arc<ClaudePluginAccessState>>,
    RawQuery(raw_query): RawQuery,
) -> Response {
    let query = match wire::decode(raw_query.as_deref()) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    match market(state.as_ref(), &query).await {
        Ok(result) => {
            for skipped in &result.skipped {
                tracing::warn!(plugin = %skipped.name, "Plugin has no source field, skipping");
            }
            Json(result.catalog).into_response()
        }
        Err(error) => error.into_response(),
    }
}

async fn market(
    state: &ClaudePluginAccessState,
    query: &MarketplaceQuery,
) -> Result<ClaudePluginAccessResult, ClaudePluginAccessError> {
    let store = state.connected_store()?;
    let caller = marketplace_caller(state, query).await?;
    let visibility = skill_visibility(caller.as_ref());
    let rows = store.list(&visibility.where_clause()).await?;
    let plugins = visible_plugins(rows, &visibility, &state.limits);
    Ok(ClaudePluginAccessInput { caller, plugins }.run())
}

// get_marketplace authenticates the key only when the parameter holds one
async fn marketplace_caller(
    state: &ClaudePluginAccessState,
    query: &MarketplaceQuery,
) -> Result<Option<PluginCaller>, ClaudePluginAccessError> {
    match query.key.as_ref() {
        Some(key) if !key.expose_secret().is_empty() => state.key_auth.caller(key).await,
        Some(_) | None => Ok(None),
    }
}

fn visible_plugins(
    rows: Vec<StoredMarketplacePlugin>,
    visibility: &SkillVisibility,
    limits: &ApiLimits,
) -> Vec<MarketplacePluginRow> {
    let mut plugins = Vec::with_capacity(rows.len());
    for row in rows {
        let identity = plugin_record(&row);
        if !visibility.allows(&identity) {
            continue;
        }
        match plugin_row(row, limits) {
            Ok(entry) => plugins.push(entry),
            Err(error) => match error {
                ClaudePluginReadDecodeError::TooLarge { observed, limit } => tracing::warn!(
                    plugin = %identity.name,
                    observed = %observed,
                    limit = %limit,
                    "Plugin manifest is over the size limit, skipping"
                ),
                ClaudePluginReadDecodeError::Invalid { .. } => {
                    tracing::warn!(
                        plugin = %identity.name,
                        "Plugin has invalid manifest JSON, skipping"
                    );
                }
                ClaudePluginReadDecodeError::Shape(_) => {
                    tracing::warn!(
                        plugin = %identity.name,
                        "Plugin has no source field, skipping"
                    );
                }
            },
        }
    }
    plugins
}

fn plugin_record(row: &StoredMarketplacePlugin) -> PluginRecord {
    PluginRecord {
        name: row.name.clone(),
        enabled: row.enabled,
    }
}

fn plugin_row(
    row: StoredMarketplacePlugin,
    limits: &ApiLimits,
) -> Result<MarketplacePluginRow, ClaudePluginReadDecodeError> {
    let StoredMarketplacePlugin {
        name,
        version,
        description,
        manifest_json,
        enabled,
    } = row;
    let bytes = manifest_json.as_deref().unwrap_or_default().as_bytes();
    let manifest = decode_claude_plugin_access(bytes, limits)?;
    Ok(MarketplacePluginRow {
        name,
        version,
        description,
        enabled,
        manifest,
    })
}
