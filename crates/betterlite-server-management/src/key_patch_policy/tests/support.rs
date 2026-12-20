use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::AuthMethod;
use betterlite_auth::identity_store::principal::{Projection, principal_from_key};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamFields};
use betterlite_server_base::key_fields::base::KeyRequestBase;
use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::caller::TeamCaller;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

use super::super::deps::{Grant, PatchDeps, PatchPolicyChecks, PermissionGrants};
use super::super::validation::validate_update_key_data;
use crate::key_create_caller::CreateCaller;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_management::error::CaughtFailure;
use crate::key_regenerate::error::http_error;
use crate::resource_delegation::ObjectPermissionGrants;
use crate::team_fields::rows::GeneralSettingsMap;

pub(super) fn body(text: &str) -> UpdateKeyRequest {
    let json: JsonData = serde_json::from_str(text).expect("the request fixture is JSON data");
    UpdateKeyRequest::read(&TypedValue { json }).expect("the request fixture decodes")
}

pub(super) fn token(text: &str) -> LiteLLMVerificationToken {
    serde_json::from_str(text).expect("the key fixture is a row")
}

pub(super) fn team(team_id: &str, admin: Option<&str>) -> LiteLLMTeamTableCachedObj {
    let text = admin.map_or_else(
        || format!(r#"{{"team_id":"{team_id}"}}"#),
        |user| {
            format!(
                r#"{{"team_id":"{team_id}","members_with_roles":[{{"user_id":"{user}","role":"admin"}}]}}"#
            )
        },
    );
    serde_json::from_str(&text).expect("the team fixture is a row")
}

pub(super) fn org(organization_id: &str) -> OrganizationTable {
    let budget_id = format!("budget-{organization_id}");
    let text = format!(
        r#"{{"organization_id":"{organization_id}","budget_id":"{budget_id}","created_by":"admin","updated_by":"admin"}}"#
    );
    serde_json::from_str(&text).expect("the org fixture is a row")
}

fn auth(role: Option<UserRole>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(assigned_role) = role {
        fields.insert(
            String::from("user_role"),
            JsonData::String(assigned_role.to_string()),
        );
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the auth fixture constructs")
}

fn principal(auth: &UserAPIKeyAuth) -> Principal {
    principal_from_key(
        auth,
        Projection {
            auth_method: AuthMethod::ApiKey,
            issuer: None,
            subject_fallback: None,
            scopes: &[],
            credential_ref: None,
            network: None,
        },
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum McpBehavior {
    Allow,
    Normalize,
    Deny,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum EndUserBehavior {
    Allow,
    Deny,
}

pub(super) struct Script {
    pub teams: BTreeMap<String, LiteLLMTeamTableCachedObj>,
    pub orgs: BTreeMap<String, OrganizationTable>,
    pub events: Mutex<Vec<String>>,
    pub mcp: McpBehavior,
    pub end_user: EndUserBehavior,
}

impl Script {
    fn new() -> Self {
        Self {
            teams: BTreeMap::new(),
            orgs: BTreeMap::new(),
            events: Mutex::new(Vec::new()),
            mcp: McpBehavior::Allow,
            end_user: EndUserBehavior::Allow,
        }
    }

    fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }

    fn note(&self, kind: &str, detail: &str) {
        self.record(format!("{kind}:{detail}"));
    }

    pub(super) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn access_groups_event(team: Option<&LiteLLMTeamTableCachedObj>, ids: Option<&[String]>) -> String {
    let team_id = team.map_or("", |found| found.team.fields.base.team_id.as_str());
    format!("access_groups:{team_id}:{}", ids.map_or(0, <[String]>::len))
}

#[async_trait]
impl PatchPolicyChecks for Script {
    async fn fresh_team(
        &self,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, CaughtFailure> {
        self.note("team", team_id);
        Ok(self.teams.get(team_id).cloned())
    }

    async fn fresh_org(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, CaughtFailure> {
        self.note("org", organization_id);
        Ok(self.orgs.get(organization_id).cloned())
    }

    async fn common_access(
        &self,
        _caller: &TeamCaller,
        _data: &KeyRequestBase,
        user_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        self.note("common_access", user_id.unwrap_or(""));
        Ok(())
    }

    async fn team_route(
        &self,
        _caller: &TeamCaller,
        key_team_id: Option<&str>,
    ) -> Result<(), CaughtFailure> {
        if let Some(team_id) = key_team_id {
            self.note("team_route", team_id);
        } else {
            self.note("team_route", "");
        }
        Ok(())
    }

    async fn key_admin_access(
        &self,
        _caller: &CreateCaller,
        _team_caller: &TeamCaller,
        hashed_token: Option<&str>,
        route: &str,
    ) -> Result<(), CaughtFailure> {
        self.record(format!(
            "key_admin_access:{route}:{}",
            hashed_token.unwrap_or("")
        ));
        Ok(())
    }

    async fn team_key_limits(
        &self,
        team: &LiteLLMTeamTableCachedObj,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        self.note("team_key_limits", &team.team.fields.base.team_id);
        Ok(())
    }

    async fn project_key_limits(
        &self,
        project_id: &str,
        request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        let budget_supplied = request.max_budget.is_some();
        self.record(format!("project_key_limits:{project_id}:{budget_supplied}"));
        Ok(())
    }

    async fn org_key_limits(
        &self,
        organization: &OrganizationTable,
        _request: &KeyLimitRequest,
    ) -> Result<(), CaughtFailure> {
        let organization_id = organization.organization_id.as_deref().unwrap_or("");
        if organization_id.is_empty() {
            return Err(http_error(400, String::from("the org fixture has no id")));
        }
        self.note("org_key_limits", organization_id);
        Ok(())
    }

    async fn org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), CaughtFailure> {
        let owner = caller_user_id.unwrap_or("");
        self.record(format!("org_assignment:{owner}:{organization_id}"));
        Ok(())
    }

    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        self.record(format!(
            "end_user_budget:{}:{}",
            requested.unwrap_or(""),
            existing.unwrap_or("")
        ));
        if self.end_user == EndUserBehavior::Deny {
            return Err(http_error(
                403,
                String::from("end-user budget change denied"),
            ));
        }
        Ok(())
    }

    async fn team_change(
        &self,
        _key: &LiteLLMVerificationToken,
        team: &LiteLLMTeamTable,
        _caller: &TeamCaller,
    ) -> Result<(), CaughtFailure> {
        self.note("team_change", &team.fields.base.team_id);
        Ok(())
    }

    fn access_groups(
        &self,
        _caller: &TeamCaller,
        team: Option<&LiteLLMTeamTableCachedObj>,
        access_group_ids: Option<&[String]>,
    ) -> Result<(), CaughtFailure> {
        self.record(access_groups_event(team, access_group_ids));
        Ok(())
    }
}

#[async_trait]
impl PermissionGrants for Script {
    async fn mcp_servers(
        &self,
        permission: &mut JsonData,
        _team: Option<&TeamFields>,
        _is_proxy_admin: bool,
        existing_key_permission: Option<&ObjectPermissionGrants>,
    ) -> Result<(), CaughtFailure> {
        self.record(format!(
            "mcp_servers:{}",
            existing_key_permission.map_or(0, |grants| grants.mcp_servers.len())
        ));
        if self.mcp == McpBehavior::Deny {
            return Err(http_error(403, String::from("MCP access denied")));
        }
        if self.mcp == McpBehavior::Normalize {
            let JsonData::Object(fields) = permission else {
                return Err(http_error(500, String::from("permission is not an object")));
            };
            fields.insert(
                String::from("mcp_servers"),
                JsonData::Array(vec![JsonData::String(String::from("normalized-server"))]),
            );
        }
        Ok(())
    }

    async fn validate_grant(
        &self,
        grant: Grant,
        permission: Option<&JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), CaughtFailure> {
        let event = match grant {
            Grant::SearchTools => {
                let permission_present = permission.is_some();
                let team_present = team.is_some();
                format!("search_tools:{permission_present}:{team_present}:{is_proxy_admin}")
            }
            Grant::VectorStores => {
                let mut names: Vec<&str> = Vec::new();
                if let Some(JsonData::Object(fields)) = permission {
                    for name in fields.keys() {
                        names.push(name.as_str());
                    }
                }
                format!("vector_stores:{}", names.len())
            }
        };
        self.record(event);
        Ok(())
    }
}

pub(super) struct Harness {
    pub caller: CreateCaller,
    pub auth: UserAPIKeyAuth,
    pub principal: Principal,
    pub script: Script,
    pub settings: GeneralSettingsMap,
    pub reset: BudgetResetSettings,
    pub timezones: TimeZoneDatabase,
    pub writer: PostgresStore,
    pub reader: PostgresStore,
    pub availability: Availability,
    pub router: bool,
}

impl Harness {
    pub(super) fn new(user_id: Option<&str>, role: Option<UserRole>) -> Self {
        let auth = auth(role);
        let principal = principal(&auth);
        Self {
            caller: CreateCaller {
                user_id: user_id.map(str::to_owned),
                user_role: role,
                team_id: None,
                is_session_token: false,
                max_budget: None,
                user_max_budget: None,
                token: None,
                api_key: None,
                metadata: None,
                team_metadata: None,
                team_service_account: false,
            },
            auth,
            principal,
            script: Script::new(),
            settings: GeneralSettingsMap {
                entries: BTreeMap::new(),
            },
            reset: BudgetResetSettings::default(),
            timezones: TimeZoneDatabase::from_env(),
            writer: PostgresStore { pool: None },
            reader: PostgresStore { pool: None },
            availability: Availability {
                reader_unavailable: AtomicBool::new(false),
                writer_unavailable: AtomicBool::new(false),
            },
            router: true,
        }
    }

    pub(super) fn deps(&self) -> PatchDeps<'_> {
        let now = Utc::now();
        PatchDeps {
            caller: &self.caller,
            auth: &self.auth,
            principal: &self.principal,
            client: Some(PrismaClient {
                writer: &self.writer,
                reader: &self.reader,
                availability: &self.availability,
            }),
            checks: &self.script,
            grants: &self.script,
            settings: &self.settings,
            reset: &self.reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            timezones: &self.timezones,
            llm_router_present: self.router,
        }
    }

    pub(super) async fn validate(
        &self,
        data: &mut UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
    ) -> Result<(), CaughtFailure> {
        let deps = self.deps();
        validate_update_key_data(data, existing, &deps).await
    }
}

pub(super) fn http_status(failure: &CaughtFailure) -> Option<u16> {
    match failure {
        CaughtFailure::Http { status, .. } => Some(*status),
        CaughtFailure::Proxy(_) | CaughtFailure::Failure { .. } => None,
    }
}
