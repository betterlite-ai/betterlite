use std::collections::BTreeMap;
use std::future::{Future, ready};

use betterlite_auth::auth_resource_grants::search::{
    SearchToolObject, can_key_call_search_tool, can_object_call_search_tool, search_tool_names,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_context::agentic_loop_plan::JsonMap;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_websearch::search_tool_access::authorization::SearchToolGrants;
use betterlite_websearch::search_tool_access::hook_kwargs::{ParentOtelSpan, SearchCaller};
use betterlite_websearch::search_tool_access::search_metadata::{
    SearchMetadataSource, SearchRequestMetadata,
};
use serde::Deserialize;
use serde_json::value::RawValue;

use super::error::CallbackError;
use crate::app::inference::search_routes::access::{KeySearchMetadata, SearchGrantError};

#[derive(Default, Deserialize)]
struct KeyBucket {
    #[serde(default)]
    user_api_key_auth: Option<Box<RawValue>>,
}

#[derive(Default, Deserialize)]
struct ParamBuckets {
    #[serde(default)]
    metadata: Option<KeyBucket>,
    #[serde(default)]
    litellm_metadata: Option<KeyBucket>,
}

#[derive(Default, Deserialize)]
struct HookBuckets {
    #[serde(default)]
    metadata: Option<KeyBucket>,
    #[serde(default)]
    litellm_metadata: Option<KeyBucket>,
    #[serde(default)]
    litellm_params: Option<ParamBuckets>,
}

// key validation copies the team row's object_permission onto the key, the row get_team_object reads
#[derive(Deserialize)]
struct TeamPermission {
    #[serde(default)]
    team_object_permission: Option<LiteLLMObjectPermissionTable>,
}

// a request without a key gets an empty one: no object_permission, so check_key lets every tool through
pub struct CallerGrants {
    key: UserAPIKeyAuth,
    team_permission: Option<LiteLLMObjectPermissionTable>,
}

pub struct CallerMetadata {
    source: Option<KeySearchMetadata>,
}

pub struct Caller {
    pub grants: CallerGrants,
    pub metadata: CallerMetadata,
}

// _get_user_api_key_auth_from_kwargs: metadata, litellm_metadata, then the same two under litellm_params
pub fn caller(kwargs: &JsonMap) -> Result<Caller, CallbackError> {
    let encoded = serde_json::to_string(kwargs)?;
    let buckets: HookBuckets = serde_json::from_str(&encoded)?;
    let nested = buckets.litellm_params.unwrap_or_default();
    let found = [
        buckets.metadata,
        buckets.litellm_metadata,
        nested.metadata,
        nested.litellm_metadata,
    ]
    .into_iter()
    .flatten()
    .find_map(|bucket| bucket.user_api_key_auth);
    let Some(raw) = found else {
        return Ok(Caller {
            grants: CallerGrants {
                key: UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new()))?,
                team_permission: None,
            },
            metadata: CallerMetadata { source: None },
        });
    };
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(raw.get())?;
    let team: TeamPermission = serde_json::from_str(raw.get())?;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
    let source = KeySearchMetadata::new(&key)?;
    Ok(Caller {
        grants: CallerGrants {
            key,
            team_permission: team.team_object_permission,
        },
        metadata: CallerMetadata {
            source: Some(source),
        },
    })
}

impl SearchToolGrants for CallerGrants {
    type Team = Option<LiteLLMObjectPermissionTable>;
    type Error = SearchGrantError;

    fn check_key(
        &self,
        name: &str,
        _caller: &SearchCaller,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        ready(can_key_call_search_tool(name, &self.key).map_err(SearchGrantError::Denied))
    }

    fn load_team(
        &self,
        _team_id: &str,
        _parent_otel_span: Option<&ParentOtelSpan>,
    ) -> impl Future<Output = Result<Self::Team, Self::Error>> + Send {
        ready(Ok(self.team_permission.clone()))
    }

    fn check_team(
        &self,
        name: &str,
        team: &Self::Team,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let allowed = search_tool_names(team.as_ref());
        let checked = can_object_call_search_tool(name, &allowed, SearchToolObject::Team);
        ready(checked.map_err(SearchGrantError::Denied))
    }
}

impl SearchMetadataSource for CallerMetadata {
    fn sanitized_key_metadata(&self, caller: &SearchCaller) -> SearchRequestMetadata {
        self.source
            .as_ref()
            .map(|source| source.sanitized_key_metadata(caller))
            .unwrap_or_default()
    }

    fn logged_api_key(&self, caller: &SearchCaller) -> Option<String> {
        self.source
            .as_ref()
            .and_then(|source| source.logged_api_key(caller))
    }
}
