use std::future::{Future, ready};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_resource_grants::search::{
    GrantResult, can_key_call_search_tool, can_team_call_search_tool,
};
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{TeamLookup, TeamRequest, TeamSource};
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_principal_metadata::principal::{
    UserKeyLogMetadata, logged_api_key,
};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolList};
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_ops::search_call_routes::ports::{SearchTeamLookup, SearchToolChecks};
use betterlite_websearch::search_tool_access::authorization::SearchToolGrants;
use betterlite_websearch::search_tool_access::hook_kwargs::{ParentOtelSpan, SearchCaller};
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataSource, SearchMetadataValue, SearchRequestMetadata,
};
use indexmap::IndexMap;
use serde_json::Number;
use serde_json::value::RawValue;
use tracing::Instrument as _;

use crate::state::ServerState;
use crate::state::shared::routed_stores;

// a denial from B749's checks, or B737's team read failing
#[derive(Debug, thiserror::Error)]
pub enum SearchGrantError {
    #[error(transparent)]
    Denied(Box<ProxyException>),
    #[error(transparent)]
    Team(TeamLookupError),
}

// B4114's grants for one caller: SearchCaller carries only the team id and the span, so the key comes with the port
pub struct KeySearchGrants {
    pub key: Arc<UserAPIKeyAuth>,
    pub teams: Arc<TeamLookup>,
}

impl SearchToolGrants for KeySearchGrants {
    type Team = LiteLLMTeamTableCachedObj;
    type Error = SearchGrantError;

    fn check_key(
        &self,
        name: &str,
        _caller: &SearchCaller,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(can_key_call_search_tool(name, &self.key).map_err(SearchGrantError::Denied))
    }

    async fn load_team(
        &self,
        team_id: &str,
        parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<Self::Team, Self::Error> {
        let lookup = default_team_read(&self.teams, team_id);
        let team = match parent_otel_span.and_then(ParentOtelSpan::handle) {
            Some(span) => lookup.instrument(span.clone()).await,
            None => lookup.await,
        };
        team.map_err(SearchGrantError::Team)
    }

    fn check_team(
        &self,
        name: &str,
        team: &Self::Team,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(can_team_call_search_tool(name, Some(&team.team)).map_err(SearchGrantError::Denied))
    }
}

// B8275's key and team checks are B749's two functions, the same ones the interception's grants call
pub struct SearchGrantChecks;

impl SearchToolChecks for SearchGrantChecks {
    fn can_key_call_search_tool(&self, name: &str, key: &UserAPIKeyAuth) -> GrantResult {
        can_key_call_search_tool(name, key)
    }

    fn can_team_call_search_tool(
        &self,
        name: &str,
        team: Option<&LiteLLMTeamTable>,
    ) -> GrantResult {
        can_team_call_search_tool(name, team)
    }
}

// B8275's team read: B737's get_team_object over the auth cache and the database the lookup holds
pub struct CachedTeamLookup {
    pub teams: Arc<TeamLookup>,
}

#[async_trait]
impl SearchTeamLookup for CachedTeamLookup {
    async fn team_object(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        default_team_read(&self.teams, team_id).await
    }
}

// get_team_object's default read: the cache, then the throttled database read, never an upsert
async fn default_team_read(
    teams: &TeamLookup,
    team_id: &str,
) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
    let request = TeamRequest {
        team_id,
        source: TeamSource::CacheThenDatabase,
        team_id_upsert: false,
    };
    get_team_object(teams, request).await
}

// B1106's facts for one caller's key, read once since the metadata port's methods cannot fail
pub struct KeySearchMetadata {
    entries: SearchRequestMetadata,
    logged_key: Option<String>,
}

impl KeySearchMetadata {
    // get_sanitized_user_information_from_key and get_logged_api_key over the caller's key
    pub fn new(key: &UserAPIKeyAuth) -> Result<Self, serde_json::Error> {
        let principal: PrincipalFacts =
            serde_json::to_value(key).and_then(serde_json::from_value)?;
        let sanitized = serde_json::to_string(&UserKeyLogMetadata::from(&principal))?;
        let fields: IndexMap<String, Box<RawValue>> = serde_json::from_str(&sanitized)?;
        Ok(Self {
            entries: fields
                .into_iter()
                .map(|(name, value)| (name, SearchMetadataValue::Json(value)))
                .collect(),
            logged_key: logged_api_key(&principal).map(str::to_owned),
        })
    }
}

impl SearchMetadataSource for KeySearchMetadata {
    fn sanitized_key_metadata(&self, _caller: &SearchCaller) -> SearchRequestMetadata {
        self.entries.clone()
    }

    fn logged_api_key(&self, _caller: &SearchCaller) -> Option<String> {
        self.logged_key.clone()
    }
}

// Authentication may install the shared ports after routes are built.
pub(super) struct ServerTeams {
    pub(super) server: Arc<ServerState>,
}

#[async_trait]
impl SearchTeamLookup for ServerTeams {
    async fn team_object(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        let state = &self.server;
        match state.virtual_key_auth.central_ports.install(
            state,
            || routed_stores(state),
            &state.auth_key_lookup.tasks,
        ) {
            Some(ports) => default_team_read(&ports.team_lookup, team_id).await,
            None => Err(TeamLookupError::NoDatabase),
        }
    }
}

pub(super) struct SearchTargets(Arc<[SearchToolEntry]>);

impl SearchTargets {
    // SearchDispatch removes model before merging params, so only the picked tool can supply this index.
    pub(super) fn bind(tools: &SearchToolList) -> Self {
        let originals = tools.entries();
        let mut scoped = originals.to_vec();
        for (index, tool) in scoped.iter_mut().enumerate() {
            tool.litellm_params.extra.shift_remove("fallback_depth");
            tool.litellm_params
                .extra
                .insert("model".to_owned(), Json::Number(Number::from(index)));
        }
        tools.replace(scoped);
        Self(originals)
    }

    // Selection failures never reach the provider executor, so recover them from its original tool list.
    pub(super) fn selection_error(&self, name: &str) -> Option<SearchToolRoutingError> {
        let mut matches = self
            .0
            .iter()
            .filter(|tool| tool.search_tool_name.as_deref() == Some(name))
            .peekable();
        if matches.peek().is_none() {
            return Some(SearchToolRoutingError::NotFound {
                name: name.to_owned(),
            });
        }
        matches
            .any(|tool| {
                tool.litellm_params
                    .search_provider
                    .as_deref()
                    .is_none_or(str::is_empty)
            })
            .then(|| SearchToolRoutingError::ProviderMissing {
                name: name.to_owned(),
            })
    }

    pub(super) fn current_tool(&self, args: &mut RequestMap) -> Result<&str, GenericError> {
        let missing = || plain_error("missing search tool");
        let Some(Json::Number(index)) = args.shift_remove("model") else {
            return Err(GenericError::from(missing()));
        };
        let tool = index
            .as_u64()
            .and_then(|value| usize::try_from(value).ok())
            .and_then(|position| self.0.get(position))
            .ok_or_else(missing)?;
        // The adapter would pass through a non-null provider model, even for names with multiple tools.
        if let Some(model) = tool.litellm_params.extra.get("model")
            && !matches!(model, Json::Null)
        {
            args.insert("model".to_owned(), model.clone());
        }
        let name = tool.search_tool_name.as_deref().ok_or_else(missing)?;
        Ok(name)
    }
}
