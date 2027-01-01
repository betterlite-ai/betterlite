use std::collections::BTreeMap;
use std::sync::Arc;

use axum::http::{HeaderMap, request::Parts};
use betterlite_auth::auth_context_sources::claude::{AliasMap, ClaudeNameSources, RouterNames};
use betterlite_auth::auth_context_sources::claude_view::is_claude_code_client;
use betterlite_auth::auth_context_sources::router_settings::{
    hierarchical_router_settings, parse_router_settings_value,
};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, user_api_key_has_admin_view};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::management_admins::adapters::{LookupUserReads, PostgresTeamReads};
use betterlite_server_base::management_admins::privileges::user_has_admin_privileges;
use betterlite_server_base::management_admins::scope::AdminCaller;
use betterlite_server_management::model_listing::ModelListingError;
use betterlite_server_management::model_listing::caller_aliases::{
    CallerAliases, caller_alias_maps,
};
use betterlite_server_management::model_listing::listing_view::ViewError;
use betterlite_server_management::model_listing::listing_view::rows::Client;
use serde::Deserialize;

use crate::auth::auth_identity::AuthContext;
use crate::management_effects::wrapper::default_management_auth;
use crate::state::ServerState;
use crate::state::auth_model_lists::deployments::RouterListing;
use crate::state::end_user_identity::wall_clock;
use crate::state::shared::routed_stores;

use super::{Options, Scope};

#[derive(Deserialize)]
struct Fields {
    user_id: Option<String>,
    team_id: Option<String>,
    aliases: Option<Json>,
    team_model_aliases: Option<Json>,
    router_settings: Option<Json>,
}

pub(super) struct Caller {
    pub(super) auth: UserAPIKeyAuth,
    pub(super) aliases: CallerAliases,
    pub(super) team_id: Option<String>,
    pub(super) expanded: bool,
    fields: Fields,
    headers: Option<BTreeMap<String, String>>,
    settings: Option<JsonObject>,
}

fn caller_auth(parts: &Parts) -> Result<UserAPIKeyAuth, ViewError> {
    let source = parts.extensions.get::<UserAPIKeyAuth>().or_else(|| {
        parts
            .extensions
            .get::<AuthContext>()?
            .principal
            .source_key
            .0
            .as_ref()
    });
    Ok(default_management_auth(source)?)
}

impl Caller {
    pub(super) async fn read(
        state: &Arc<ServerState>,
        parts: &Parts,
        query: &Options,
    ) -> Result<Self, ViewError> {
        let auth = caller_auth(parts)?;
        let fields: Fields = serde_json::to_value(&auth)
            .and_then(serde_json::from_value)
            .map_err(ModelListingError::KeyFields)?;
        let headers = client_headers(&parts.headers, query.model_id.as_deref());
        let settings = if headers.as_ref().is_some_and(is_claude_code_client) {
            saved_settings(state, &fields).await
        } else {
            None
        };
        let expanded = matches!(query.list.scope, Scope::Expand)
            && (user_api_key_has_admin_view(&auth)
                || admin_privileges(state, fields.user_id.as_deref()).await);
        let global = &state.config.sections.pre_call.model_alias_map;
        let aliases = caller_alias_maps(
            fields.aliases.as_ref().unwrap_or(&Json::Null),
            fields.team_model_aliases.as_ref().unwrap_or(&Json::Null),
            fields.team_id.as_deref(),
            query.team_id.as_deref(),
            global,
        );
        let team_id = query.team_id.clone().or_else(|| fields.team_id.clone());
        Ok(Self {
            auth,
            aliases,
            team_id,
            expanded,
            fields,
            headers,
            settings,
        })
    }

    pub(super) fn client<'view>(
        &'view self,
        live: Option<&'view RouterListing>,
        global_aliases: &'view BTreeMap<String, String>,
    ) -> Option<Client<'view>> {
        let headers = self.headers.as_ref()?;
        let hierarchical = self
            .settings
            .as_ref()
            .and_then(|map| map.get("model_group_alias"));
        let team_aliases = self
            .fields
            .team_model_aliases
            .as_ref()
            .filter(|_| self.team_id == self.fields.team_id);
        let names = ClaudeNameSources {
            global_aliases,
            key_aliases: self.fields.aliases.as_ref().map(AliasMap::Json),
            team_model_aliases: team_aliases.map(AliasMap::Json),
            hierarchical_model_group_alias: hierarchical.map(AliasMap::Json),
            router: live.map(|view| -> &dyn RouterNames { view }),
            team_id: self.team_id.as_deref(),
        };
        Some(Client { headers, names })
    }
}

fn client_headers(headers: &HeaderMap, model_id: Option<&str>) -> Option<BTreeMap<String, String>> {
    if model_id.is_some() {
        return None;
    }
    headers.get("anthropic-version")?;
    Some(
        ["user-agent", "x-gateway-client"]
            .into_iter()
            .filter_map(|name| {
                let value = headers.get(name)?.to_str().ok()?;
                Some((name.to_owned(), value.to_owned()))
            })
            .collect(),
    )
}

async fn saved_settings(state: &Arc<ServerState>, fields: &Fields) -> Option<JsonObject> {
    let settings = fields.router_settings.as_ref();
    if let Some(team) = fields.team_id.as_deref()
        && let Some(ports) = state.virtual_key_auth.central_ports.install(
            state,
            || routed_stores(state),
            &state.auth_key_lookup.tasks,
        )
    {
        return hierarchical_router_settings(settings, Some(team), ports.team_lookup.as_ref())
            .await;
    }
    parse_router_settings_value(settings)
}

async fn admin_privileges(state: &Arc<ServerState>, user_id: Option<&str>) -> bool {
    let Some(stores) = routed_stores(state) else {
        return false;
    };
    let Some(lookup) = state.auth_key_validation.user_lookup(state, None) else {
        return false;
    };
    let cache = Arc::clone(&lookup.cache);
    let users = LookupUserReads {
        lookup,
        clock: wall_clock(),
        management_ttl: state
            .end_user_identity
            .validation
            .settings
            .cache
            .management_object_ttl,
    };
    let teams = PostgresTeamReads {
        store: stores.writer.as_ref().clone(),
    };
    let caller = AdminCaller {
        user_id,
        proxy_admin: false,
    };
    user_has_admin_privileges(&caller, &users, Some(&teams), Some(cache)).await
}
