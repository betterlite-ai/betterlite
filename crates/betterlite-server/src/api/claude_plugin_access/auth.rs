use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_model_budgets::end_user::EndUserParams;
use betterlite_auth::master_database_auth::MasterDatabaseRequest;
use betterlite_auth::master_database_auth::ports::PresentedCredential;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::claude_plugin_policy::{PluginCaller, PluginObjectPermission};
use betterlite_models::model_registration::JsonObject;
use secrecy::SecretString;
use serde::Deserialize;

use super::MARKETPLACE_PATH;
use super::error::ClaudePluginAccessError;
use crate::auth::auth_cached_sessions;
use crate::auth::master_database_auth;
use crate::state::ServerState;

// get_marketplace authenticates the ?key= value the way the proxy authenticates a request
#[async_trait]
pub(crate) trait MarketplaceKeyAuth: Send + Sync {
    async fn caller(&self, key: &str) -> Result<Option<PluginCaller>, ClaudePluginAccessError>;
}

pub(super) fn production_key_auth(state: &Arc<ServerState>) -> Arc<dyn MarketplaceKeyAuth> {
    Arc::new(ConfiguredKeyAuth {
        state: Arc::clone(state),
    })
}

struct ConfiguredKeyAuth {
    state: Arc<ServerState>,
}

#[async_trait]
impl MarketplaceKeyAuth for ConfiguredKeyAuth {
    async fn caller(&self, key: &str) -> Result<Option<PluginCaller>, ClaudePluginAccessError> {
        // the dev-mode identity authenticates nothing, so the catalog stays public
        let Some(master) = self.state.config.general_settings.master_key.as_ref() else {
            return Ok(None);
        };
        let presented = SecretString::from(key.to_owned());
        let is_master = auth_cached_sessions::session(Some(&presented), Some(master));
        let request = MasterDatabaseRequest {
            presented: PresentedCredential::Text(presented.clone()),
            is_master_key_valid: is_master,
            resolved_token: None,
            request_data: JsonObject::new(),
            route: MARKETPLACE_PATH.to_owned(),
            start_time: self.state.virtual_key_auth.clock.now().fixed_offset(),
            parent_otel_span: None,
            end_user_params: EndUserParams::default(),
            end_user_object: None,
        };
        let resolver = master_database_auth::resolver_for(&self.state);
        let outcome = master_database_auth::resolve(&self.state, resolver, request, master)
            .await
            .map_err(|failure| ClaudePluginAccessError::KeyRejected(Box::new(failure)))?;
        let context = master_database_auth::project(&outcome.token, Some(&presented), is_master);
        caller_from(context.principal).map(Some)
    }
}

// the key record keeps its fields crate-private, so its grants are read from the serde form
#[derive(Debug, Default, Deserialize)]
struct KeyGrants {
    #[serde(default)]
    object_permission: Option<GrantView>,
    #[serde(default)]
    team_object_permission: Option<GrantView>,
}

#[derive(Debug, Deserialize)]
struct GrantView {
    #[serde(default)]
    skills: Option<Vec<String>>,
}

pub(super) fn caller_from(principal: Principal) -> Result<PluginCaller, ClaudePluginAccessError> {
    let grants = match principal.source_key.0.as_ref() {
        Some(key) => grants_view(key)?,
        None => KeyGrants::default(),
    };
    Ok(PluginCaller {
        principal,
        object_permission: permission(grants.object_permission),
        team_object_permission: permission(grants.team_object_permission),
    })
}

fn grants_view(key: &UserAPIKeyAuth) -> Result<KeyGrants, ClaudePluginAccessError> {
    let value =
        serde_json::to_value(key).map_err(|source| ClaudePluginAccessError::KeyView { source })?;
    serde_json::from_value(value).map_err(|source| ClaudePluginAccessError::KeyView { source })
}

fn permission(view: Option<GrantView>) -> Option<PluginObjectPermission> {
    view.map(|granted| PluginObjectPermission {
        skills: granted.skills,
    })
}
