use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_auth::auth_resource_grants::search::{
    can_key_call_search_tool, can_team_call_search_tool,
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
use betterlite_error::proxy_exception::ProxyException;
use betterlite_websearch::search_tool_access::authorization::SearchToolGrants;
use betterlite_websearch::search_tool_access::hook_kwargs::{ParentOtelSpan, SearchCaller};
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataSource, SearchMetadataValue, SearchRequestMetadata,
};
use indexmap::IndexMap;
use serde_json::value::RawValue;
use tracing::Instrument as _;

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

    // get_team_object's default read: the cache, then the throttled database read, never an upsert
    async fn load_team(
        &self,
        team_id: &str,
        parent_otel_span: Option<&ParentOtelSpan>,
    ) -> Result<Self::Team, Self::Error> {
        let request = TeamRequest {
            team_id,
            source: TeamSource::CacheThenDatabase,
            team_id_upsert: false,
        };
        let lookup = get_team_object(&self.teams, request);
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
