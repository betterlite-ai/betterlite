use super::super::super::{
    BulkRuntime as _, error::BulkError, request::Item, runtime::NativeRuntime, selection::Query,
};
use crate::{
    access_group_sync::key::KeyAccessGroupUpdate,
    key_create_caller::CreateCaller,
    key_events::types::{KeyEventCaller, UpdatedEvent},
    key_limit_policy::{request::KeyLimitRequest, upperbound::TimeContext},
    key_patch_fields::Row,
    key_patch_policy::deps::PatchDeps,
    key_policy_fields::hooks::KeyHooks,
    key_update_write::{
        UpdateContext,
        effects::UpdateEffects,
        error::UpdateError,
        fixtures::policy::Grants,
        teams::{TeamChange, TeamChecks},
    },
    team_fields::rows::GeneralSettingsMap,
};
use async_trait::async_trait;
use betterlite_auth::{
    auth_identity::records::Principal,
    resolved_key::auth::{AuthInput, UserAPIKeyAuth},
};
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::{
    budget_permission_rows::JsonData, identity_rows::key::LiteLLMVerificationToken,
    key_user_writes::KeyUpdateResult, team_rows::archived::LiteLLMTeamTableCachedObj,
};
use betterlite_mcp::server_record::MCPServer;
use betterlite_server_base::key_fields::decode::decode_key_request;
use betterlite_server_base::{
    key_fields::update::UpdateKeyRequest,
    team_access::{caller::TeamCaller, error::TeamAccessError},
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use std::collections::BTreeMap;

struct Denied;
#[async_trait]
impl TeamChecks for Denied {
    async fn lookup(&self, _id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, UpdateError> {
        panic!("no team read")
    }
    async fn permission(
        &self,
        _caller: &TeamCaller,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<(), UpdateError> {
        Err(UpdateError::TeamAccess(TeamAccessError::Denied))
    }
    async fn limits(
        &self,
        _team: &LiteLLMTeamTableCachedObj,
        _request: &KeyLimitRequest,
    ) -> Result<(), UpdateError> {
        panic!("no limit check")
    }
    async fn change(&self, _request: TeamChange<'_>) -> Result<(), UpdateError> {
        panic!("no team change")
    }
}
#[async_trait]
impl UpdateEffects for Denied {
    async fn prepare(
        &self,
        _request: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
    ) -> Result<Row, UpdateError> {
        panic!("invalid request must not prepare")
    }
    fn registry(&self) -> &[&MCPServer] {
        panic!("invalid request must not read registry")
    }
    async fn write(
        &self,
        _key: &SecretString,
        _patch: &Row,
    ) -> Result<Option<KeyUpdateResult>, UpdateError> {
        panic!("invalid request must not write")
    }
    async fn evict_permissions(&self, _ids: [Option<&str>; 2]) {
        panic!("invalid request must not evict")
    }
    async fn evict_key(&self, _hash: &str) {
        panic!("invalid request must not evict")
    }
    async fn sync(
        &self,
        _hash: &str,
        _update: KeyAccessGroupUpdate<'_>,
        _existing: Option<&[String]>,
    ) -> Result<(), UpdateError> {
        panic!("invalid request must not sync")
    }
    fn schedule(&self, _event: UpdatedEvent, _caller: KeyEventCaller, _changed_by: Option<&str>) {
        panic!("invalid request must not publish")
    }
}

pub(crate) async fn exercise(principal: &Principal) {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        String::from("user_role"),
        JsonData::String(String::from("proxy_admin")),
    )])))
    .unwrap();
    let caller = CreateCaller::from_auth(&auth).unwrap();
    let zones = TimeZoneDatabase::from_env();
    let reset = BudgetResetSettings::default();
    let now = Utc::now();
    let deps = PatchDeps {
        caller: &caller,
        auth: &auth,
        principal,
        client: None,
        checks: &Grants,
        grants: &Grants,
        settings: &GeneralSettingsMap {
            entries: BTreeMap::new(),
        },
        reset: &reset,
        clocks: ResetClocks {
            reset_now: now,
            calendar_now: now,
            calendar_timezone: None,
        },
        timezones: &zones,
        llm_router_present: false,
    };
    exercise_runtime(&deps).await;
}

async fn exercise_runtime(deps: &PatchDeps<'_>) {
    let hooks = KeyHooks::default();
    let runtime = NativeRuntime {
        context: UpdateContext {
            deps,
            teams: &Denied,
            hooks: &hooks,
            upperbound: None,
            time: TimeContext {
                now: deps.clocks.reset_now,
                timezone: None,
                database: deps.timezones,
            },
            existing: None,
            effects: &Denied,
            changed_by: None,
        },
    };
    assertions(&runtime).await;
}

async fn assertions(runtime: &NativeRuntime<'_>) {
    let item = Item {
        key: SecretString::from("x"),
        fields: decode_key_request(br#"{"key":"x","tags":12}"#).unwrap(),
    };
    assert!(matches!(
        runtime.update(&item, None).await.unwrap_err(),
        BulkError::Decode(_)
    ));
    assert!(matches!(
        runtime.refetch(&item.key).await.unwrap_err(),
        BulkError::Http { status: 500, .. }
    ));
    let missing = runtime
        .select(Query::Explicit {
            team_id: "t",
            hashes: &[],
        })
        .await
        .err()
        .unwrap();
    assert!(matches!(missing, BulkError::Http { status: 500, .. }));
    let anchor = serde_json::from_str(r#"{"token":"x","team_id":"t"}"#).unwrap();
    assert!(
        matches!(runtime.authorize(&anchor).await.unwrap_err(),BulkError::Update(source) if matches!(*source,UpdateError::TeamAccess(TeamAccessError::Denied)))
    );
}
