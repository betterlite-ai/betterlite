#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::to_bytes;
use axum::http::StatusCode;
use axum::response::IntoResponse as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::team_state::{AvailableTeams, AvailableTeamsDefect};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::member::MemberRole;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use serde::Serialize;

use crate::team_fields::validation::TeamMetadataSchemaRegistry;
use crate::team_request_contracts::metadata::TeamMetadataFieldSchema;
use crate::team_state::available::{AvailableTeamsRequest, list_available_teams};
use crate::team_state::block::set_block;
use crate::team_state::caller::Caller;
use crate::team_state::error::{
    ACCESS_DENIED, DB_NOT_CONNECTED_AVAILABLE, DB_NOT_CONNECTED_MEMBERS_ME, DetailError,
    NO_USER_ID, TeamStateBody, TeamStateError, USER_NOT_FOUND,
};
use crate::team_state::member_me::{MemberMeRequest, member_me};
use crate::team_state::metadata::metadata_schema;
use crate::team_state::ports::{AvailableReads, BlockStore, MemberMeReads, ReadError};
use crate::team_state::response::TeamBlockResponse;

// Which read the fake fails, if any; one field keeps clippy's struct_excessive_bools off the fake
#[derive(Clone, Copy, Debug, Default)]
enum Fault {
    #[default]
    None,
    Team,
    Membership,
    User,
    Record,
    Update,
}

#[derive(Default)]
struct Fake {
    connected: bool,
    team: Option<LiteLLMTeamTableCachedObj>,
    membership: Option<LiteLLMTeamMembership>,
    user_row: Option<LiteLLMUserTable>,
    record: Option<LiteLLMTeamTable>,
    updated: Option<LiteLLMTeamTable>,
    teams: Vec<LiteLLMTeamTable>,
    calls: Mutex<Vec<String>>,
    fault: Fault,
}

impl Fake {
    fn database() -> Self {
        Self {
            connected: true,
            team: None,
            membership: None,
            user_row: None,
            record: None,
            updated: None,
            teams: Vec::new(),
            calls: Mutex::new(Vec::new()),
            fault: Fault::None,
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record_call(&self, call: String) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

#[async_trait]
impl MemberMeReads for Fake {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, ReadError> {
        self.record_call(format!("team:{team_id}"));
        if matches!(self.fault, Fault::Team) {
            return Err(ReadError::Unavailable);
        }
        Ok(self.team.clone())
    }

    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, ReadError> {
        if matches!(self.fault, Fault::Membership) {
            return Err(ReadError::Unavailable);
        }
        let key = format!("membership:{user_id}:{team_id}");
        self.record_call(key);
        Ok(self.membership.clone())
    }

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, ReadError> {
        self.record_call(format!("user:{user_id}"));
        if matches!(self.fault, Fault::User) {
            return Err(ReadError::Unavailable);
        }
        Ok(self.user_row.clone())
    }
}

#[async_trait]
impl BlockStore for Fake {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn record(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, ReadError> {
        self.record_call(format!("record:{team_id}"));
        if matches!(self.fault, Fault::Record) {
            return Err(ReadError::Unavailable);
        }
        Ok(self.record.clone())
    }

    async fn set_blocked(
        &self,
        team_id: &str,
        blocked: bool,
    ) -> Result<Option<LiteLLMTeamTable>, ReadError> {
        self.record_call(format!("set_blocked:{team_id}:{blocked}"));
        if matches!(self.fault, Fault::Update) {
            return Err(ReadError::Unavailable);
        }
        Ok(self.updated.clone())
    }

    // B800's TeamAccess over a roster: a proxy admin, or an admin listed on this team
    async fn allowed(
        &self,
        caller: &UserAPIKeyAuth,
        team: &TeamBase<String>,
    ) -> Result<bool, ReadError> {
        let projected = Caller::from_auth(caller).map_err(|_error| ReadError::Unavailable)?;
        let user_id = projected.user_id.clone().unwrap_or_default();
        self.record_call(format!("allowed:{user_id}"));
        if projected.user_role == Some(UserRole::ProxyAdmin) {
            return Ok(true);
        }
        Ok(team.members_with_roles.iter().any(|member| {
            member.role == MemberRole::Admin && member.base.user_id == projected.user_id
        }))
    }
}

#[async_trait]
impl AvailableReads for Fake {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn user(&self, user_id: Option<&str>) -> Result<Option<LiteLLMUserTable>, ReadError> {
        self.record_call(format!("user:{}", user_id.unwrap_or_default()));
        if matches!(self.fault, Fault::User) {
            return Err(ReadError::Unavailable);
        }
        Ok(self.user_row.clone())
    }

    async fn teams_by_ids(&self, team_ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, ReadError> {
        self.record_call(format!("teams_by_ids:{}", team_ids.join(",")));
        Ok(self
            .teams
            .iter()
            .filter(|team| team_ids.contains(&team.fields.base.team_id))
            .cloned()
            .collect())
    }
}

fn data<T>(value: &T) -> JsonData
where
    T: Serialize + ?Sized,
{
    serde_json::from_value(serde_json::to_value(value).unwrap()).unwrap()
}

fn parse(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn cached(text: &str) -> LiteLLMTeamTableCachedObj {
    LiteLLMTeamTableCachedObj::try_from(parse(text)).unwrap()
}

fn row(text: &str) -> LiteLLMTeamTable {
    LiteLLMTeamTable::try_from(parse(text)).unwrap()
}

fn user_row(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).unwrap()
}

fn team_json(team_id: &str, team_alias: Option<&str>, members: &str) -> String {
    let alias = team_alias.map_or_else(|| "null".to_owned(), |text| format!("\"{text}\""));
    format!(r#"{{"team_id":"{team_id}","team_alias":{alias},"members_with_roles":{members}}}"#)
}

fn auth(text: &str) -> UserAPIKeyAuth {
    let fields: BTreeMap<String, JsonData> = serde_json::from_str(text).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn member_request<'request>(
    team_id: &'request str,
    caller_user_id: Option<&'request str>,
    caller_user_email: Option<&'request str>,
) -> MemberMeRequest<'request> {
    MemberMeRequest {
        team_id,
        caller_user_id,
        caller_user_email,
    }
}

fn assert_detail_error(error: &TeamStateError, status: StatusCode, message: &str) {
    assert_eq!(error.status, status);
    assert_eq!(
        error.body,
        TeamStateBody::DetailError {
            detail: DetailError {
                error: message.to_owned()
            }
        }
    );
}

#[tokio::test]
async fn me_no_db_500() {
    let fake = Fake::default();
    let error = member_me(
        &fake,
        member_request("team-a", Some("alice"), Some("alice@example.com")),
    )
    .await
    .unwrap_err();
    assert_detail_error(
        &error,
        StatusCode::INTERNAL_SERVER_ERROR,
        DB_NOT_CONNECTED_MEMBERS_ME,
    );
    assert_eq!(
        data(&error.body),
        parse(&format!(
            r#"{{"detail":{{"error":"{DB_NOT_CONNECTED_MEMBERS_ME}"}}}}"#
        ))
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn me_no_user_id_400() {
    let fake = Fake::database();
    let error = member_me(&fake, member_request("team-a", None, None))
        .await
        .unwrap_err();
    assert_detail_error(&error, StatusCode::BAD_REQUEST, NO_USER_ID);
    assert_eq!(
        data(&error.body),
        parse(
            r#"{"detail":{"error":"API key has no associated user_id; cannot resolve 'me' for team membership."}}"#
        )
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn me_team_failure_404() {
    let mut fake = Fake::database();
    fake.fault = Fault::Team;
    let error = member_me(&fake, member_request("team-a", Some("alice"), None))
        .await
        .unwrap_err();
    assert_detail_error(
        &error,
        StatusCode::NOT_FOUND,
        "Team doesn't exist in db. Team=team-a. Create team via `/team/new` call.",
    );
    assert_eq!(fake.calls(), ["team:team-a".to_owned()]);
}

#[tokio::test]
async fn me_by_id() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        Some("Alpha"),
        r#"[{"user_id":"alice","role":"user"}]"#,
    )));
    fake.membership = Some(
        serde_json::from_str(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":"budget-1","spend":1.5,"total_spend":2}"#,
        )
        .unwrap(),
    );
    fake.user_row = Some(user_row(
        r#"{"user_id":"alice","user_email":"alice@example.com"}"#,
    ));
    let response = member_me(
        &fake,
        member_request("team-a", Some("alice"), Some("alice@example.com")),
    )
    .await
    .unwrap();
    assert_eq!(
        data(&response),
        parse(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":"budget-1","spend":1.5,"total_spend":2,"litellm_budget_table":null,"role":"user","user_email":"alice@example.com","team_alias":"Alpha"}"#
        )
    );
    assert_eq!(
        fake.calls(),
        [
            "team:team-a".to_owned(),
            "membership:alice:team-a".to_owned(),
            "user:alice".to_owned()
        ]
    );
}

#[tokio::test]
async fn me_by_email() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"bob","user_email":"alice@example.com","role":"admin"}]"#,
    )));
    fake.user_row = Some(user_row(
        r#"{"user_id":"alice","user_email":"alice@example.com"}"#,
    ));
    let response = member_me(
        &fake,
        member_request("team-a", Some("alice"), Some("alice@example.com")),
    )
    .await
    .unwrap();
    assert_eq!(response.membership.user_id, "alice");
    assert_eq!(response.role.as_deref(), Some("admin"));
    assert_eq!(response.user_email.as_deref(), Some("alice@example.com"));
    assert_eq!(
        data(&response),
        parse(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":null,"spend":0.0,"total_spend":0.0,"litellm_budget_table":null,"role":"admin","user_email":"alice@example.com","team_alias":null}"#
        )
    );
}

#[tokio::test]
async fn admin_not_member_404() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"bob","role":"admin"}]"#,
    )));
    let error = member_me(
        &fake,
        member_request("team-a", Some("admin-user"), Some("admin@example.com")),
    )
    .await
    .unwrap_err();
    assert_detail_error(
        &error,
        StatusCode::NOT_FOUND,
        "User user_id=admin-user is not a member of team_id=team-a.",
    );
    assert_eq!(fake.calls(), ["team:team-a".to_owned()]);
}

#[tokio::test]
async fn me_no_membership_defaults() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        Some("Alpha"),
        r#"[{"user_id":"alice","role":"user"}]"#,
    )));
    fake.user_row = Some(user_row(r#"{"user_id":"alice"}"#));
    let response = member_me(&fake, member_request("team-a", Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.membership.budget_id, None);
    assert_eq!(response.membership.litellm_budget_table, None);
    assert_eq!(
        data(&response),
        parse(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":null,"spend":0.0,"total_spend":0.0,"litellm_budget_table":null,"role":"user","user_email":null,"team_alias":"Alpha"}"#
        )
    );
}

#[tokio::test]
async fn me_membership_budget() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"alice","role":"user"}]"#,
    )));
    fake.membership = Some(
        serde_json::from_str(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":"member-budget","spend":3.25,"total_spend":9.5,"litellm_budget_table":{"budget_id":"member-budget","max_budget":10,"rpm_limit":7}}"#,
        )
        .unwrap(),
    );
    fake.user_row = Some(user_row(r#"{"user_id":"alice"}"#));
    let response = member_me(&fake, member_request("team-a", Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(
        response.membership.budget_id.as_deref(),
        Some("member-budget")
    );
    assert_eq!(
        data(&response),
        parse(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":"member-budget","spend":3.25,"total_spend":9.5,"litellm_budget_table":{"budget_id":"member-budget","soft_budget":null,"max_budget":10,"max_parallel_requests":null,"tpm_limit":null,"rpm_limit":7,"tpd_limit":null,"model_max_budget":null,"budget_duration":null,"allowed_models":null,"temp_budget_increase":null,"temp_budget_expiry":null},"role":"user","user_email":null,"team_alias":null}"#
        )
    );
}

#[tokio::test]
async fn me_membership_failure_500() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"alice","role":"user"}]"#,
    )));
    fake.fault = Fault::Membership;
    let error = member_me(&fake, member_request("team-a", Some("alice"), None))
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fake.calls(), ["team:team-a".to_owned()]);
}

#[tokio::test]
async fn me_user_failure_500() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"alice","role":"user"}]"#,
    )));
    fake.fault = Fault::User;
    let error = member_me(&fake, member_request("team-a", Some("alice"), None))
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        fake.calls(),
        [
            "team:team-a".to_owned(),
            "membership:alice:team-a".to_owned(),
            "user:alice".to_owned()
        ]
    );
}

#[tokio::test]
async fn me_missing_user_email() {
    let mut fake = Fake::database();
    fake.team = Some(cached(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"alice","role":"user"}]"#,
    )));
    fake.user_row = Some(user_row(r#"{"user_id":"alice","user_email":null}"#));
    let response = member_me(&fake, member_request("team-a", Some("alice"), None))
        .await
        .unwrap();
    assert_eq!(response.user_email, None);
    assert_eq!(
        data(&response),
        parse(
            r#"{"user_id":"alice","team_id":"team-a","budget_id":null,"spend":0.0,"total_spend":0.0,"litellm_budget_table":null,"role":"user","user_email":null,"team_alias":null}"#
        )
    );
}

#[tokio::test]
async fn block_no_db_500() {
    let fake = Fake::default();
    let caller = auth(r#"{"user_id":"admin","user_role":"proxy_admin"}"#);
    let error = set_block(&fake, &caller, "team-a", true).await.unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        data(&error.body),
        parse(r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#)
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn block_missing_team_404() {
    let fake = Fake::database();
    let caller = auth(r#"{"user_id":"admin","user_role":"proxy_admin"}"#);
    let error = set_block(&fake, &caller, "team-a", true).await.unwrap_err();
    assert_detail_error(
        &error,
        StatusCode::NOT_FOUND,
        "Team not found, passed team_id=team-a",
    );
    assert_eq!(fake.calls(), ["record:team-a".to_owned()]);
}

#[tokio::test]
async fn block_record_failure_500() {
    let mut fake = Fake::database();
    fake.fault = Fault::Record;
    let caller = auth(r#"{"user_id":"admin","user_role":"proxy_admin"}"#);
    let error = set_block(&fake, &caller, "team-a", true).await.unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(fake.calls(), ["record:team-a".to_owned()]);
}

#[tokio::test]
async fn block_scoped_admin() {
    let team = row(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"team-admin","role":"admin"}]"#,
    ));
    let mut fake = Fake::database();
    fake.record = Some(team.clone());
    fake.updated = Some(row(
        r#"{"team_id":"team-a","blocked":true,"members_with_roles":[{"user_id":"team-admin","role":"admin"}]}"#,
    ));
    let caller = auth(r#"{"user_id":"team-admin","user_role":"internal_user"}"#);
    let response = set_block(&fake, &caller, "team-a", true).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "record:team-a".to_owned(),
            "allowed:team-admin".to_owned(),
            "set_blocked:team-a:true".to_owned()
        ]
    );
    assert!(response.team.fields.base.blocked);
    assert_prisma_record(&response);
}

#[tokio::test]
async fn block_denied() {
    let mut fake = Fake::database();
    fake.record = Some(row(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"member","role":"user"}]"#,
    )));
    let caller = auth(r#"{"user_id":"member","user_role":"internal_user"}"#);
    let error = set_block(&fake, &caller, "team-a", true).await.unwrap_err();
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        error.body,
        TeamStateBody::DetailText {
            detail: ACCESS_DENIED.to_owned()
        }
    );
    assert_eq!(
        data(&error.body),
        parse(r#"{"detail":"You do not have access to this team"}"#)
    );
    assert_eq!(
        fake.calls(),
        ["record:team-a".to_owned(), "allowed:member".to_owned()]
    );
}

#[tokio::test]
async fn block_update_failure_500() {
    let mut fake = Fake::database();
    fake.record = Some(row(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"team-admin","role":"admin"}]"#,
    )));
    fake.fault = Fault::Update;
    let caller = auth(r#"{"user_id":"team-admin","user_role":"internal_user"}"#);
    let error = set_block(&fake, &caller, "team-a", true).await.unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        fake.calls(),
        [
            "record:team-a".to_owned(),
            "allowed:team-admin".to_owned(),
            "set_blocked:team-a:true".to_owned()
        ]
    );
}

#[tokio::test]
async fn unblock_scoped_admin() {
    let mut fake = Fake::database();
    fake.record = Some(row(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"team-admin","role":"admin"}]"#,
    )));
    fake.updated = Some(row(
        r#"{"team_id":"team-a","blocked":false,"members_with_roles":[{"user_id":"team-admin","role":"admin"}]}"#,
    ));
    let caller = auth(r#"{"user_id":"team-admin","user_role":"internal_user"}"#);
    let response = set_block(&fake, &caller, "team-a", false).await.unwrap();
    assert_eq!(
        fake.calls(),
        [
            "record:team-a".to_owned(),
            "allowed:team-admin".to_owned(),
            "set_blocked:team-a:false".to_owned()
        ]
    );
    assert!(!response.team.fields.base.blocked);
    assert_prisma_record(&response);
}

#[tokio::test]
async fn unblock_denied() {
    let mut fake = Fake::database();
    fake.record = Some(row(&team_json(
        "team-a",
        None,
        r#"[{"user_id":"member","role":"user"}]"#,
    )));
    let caller = auth(r#"{"user_id":"member","user_role":"internal_user"}"#);
    let error = set_block(&fake, &caller, "team-a", false)
        .await
        .unwrap_err();
    assert_eq!(error.status, StatusCode::FORBIDDEN);
    assert_eq!(
        error.body,
        TeamStateBody::DetailText {
            detail: ACCESS_DENIED.to_owned()
        }
    );
    assert_eq!(
        fake.calls(),
        ["record:team-a".to_owned(), "allowed:member".to_owned()]
    );
}

#[test]
fn metadata_empty() {
    let registry = TeamMetadataSchemaRegistry::default();
    assert_eq!(data(&metadata_schema(&registry)), parse(r#"{"fields":[]}"#));
}

#[test]
fn metadata_declared_fields() {
    let registry = TeamMetadataSchemaRegistry::default();
    registry.set(vec![
        TeamMetadataFieldSchema {
            key: "cost_center".to_owned(),
            label: Some("Cost center".to_owned()),
        },
        TeamMetadataFieldSchema {
            key: "owner".to_owned(),
            label: None,
        },
    ]);
    assert_eq!(
        data(&metadata_schema(&registry)),
        parse(
            r#"{"fields":[{"key":"cost_center","label":"Cost center"},{"key":"owner","label":null}]}"#
        )
    );
}

#[tokio::test]
async fn available_no_db_400() {
    let fake = Fake::default();
    let available_teams = AvailableTeams::Configured(vec!["team-a".to_owned()]);
    let error = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap_err();
    assert_detail_error(&error, StatusCode::BAD_REQUEST, DB_NOT_CONNECTED_AVAILABLE);
    assert!(fake.calls().is_empty());
}

// the database check comes before the setting read, so an invalid setting still answers the 400 without a database
#[tokio::test]
async fn available_invalid_setting_still_checks_the_database() {
    let fake = Fake::default();
    let available_teams = AvailableTeams::Invalid(AvailableTeamsDefect::NotAListOfStrings);
    let error = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap_err();
    assert_detail_error(&error, StatusCode::BAD_REQUEST, DB_NOT_CONNECTED_AVAILABLE);
    assert!(fake.calls().is_empty());
}

// a setting that is not a list of strings is a plain Exception, so the caller sees LiteLLM's generic 500
#[tokio::test]
async fn available_invalid_setting_answers_internal_error() {
    let fake = Fake::database();
    let available_teams = AvailableTeams::Invalid(AvailableTeamsDefect::NotAListOfStrings);
    let error = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        data(&error.body),
        parse(r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#)
    );
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn available_unset_no_user_query() {
    let fake = Fake::database();
    let available_teams = AvailableTeams::Absent;
    let teams = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap();
    assert!(teams.is_empty());
    assert!(fake.calls().is_empty());
}

#[tokio::test]
async fn available_empty_missing_user_404() {
    let fake = Fake::database();
    let available_teams = AvailableTeams::Configured(Vec::new());
    let error = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap_err();
    assert_detail_error(&error, StatusCode::NOT_FOUND, USER_NOT_FOUND);
    assert_eq!(fake.calls(), ["user:alice".to_owned()]);
}

#[tokio::test]
async fn available_excludes_memberships() {
    let mut fake = Fake::database();
    fake.user_row = Some(user_row(r#"{"user_id":"alice","teams":["team-b"]}"#));
    fake.teams = vec![
        row(&team_json("team-a", None, "[]")),
        row(&team_json("team-c", None, "[]")),
    ];
    let available_teams = AvailableTeams::Configured(vec![
        "team-a".to_owned(),
        "team-b".to_owned(),
        "team-c".to_owned(),
    ]);
    let teams = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        fake.calls(),
        [
            "user:alice".to_owned(),
            "teams_by_ids:team-a,team-c".to_owned()
        ]
    );
    assert_eq!(
        teams
            .iter()
            .map(|team| team.fields.base.team_id.as_str())
            .collect::<Vec<_>>(),
        ["team-a", "team-c"]
    );
}

#[tokio::test]
async fn available_missing_rows() {
    let mut fake = Fake::database();
    fake.user_row = Some(user_row(r#"{"user_id":"alice","teams":[]}"#));
    fake.teams = vec![row(&team_json("team-a", None, "[]"))];
    let available_teams =
        AvailableTeams::Configured(vec!["team-a".to_owned(), "team-gone".to_owned()]);
    let teams = list_available_teams(
        &fake,
        AvailableTeamsRequest {
            available_teams: &available_teams,
            caller_user_id: Some("alice"),
        },
    )
    .await
    .unwrap();
    assert_eq!(
        teams
            .iter()
            .map(|team| team.fields.base.team_id.as_str())
            .collect::<Vec<_>>(),
        ["team-a"]
    );
}

#[tokio::test]
async fn error_response_keeps_the_status_and_detail_body() {
    let response =
        TeamStateError::detail_error(StatusCode::BAD_REQUEST, "boom".to_owned()).into_response();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body");
    assert_eq!(&*body, br#"{"detail":{"error":"boom"}}"#);
}

// The Prisma record carries every scalar plus the two relation fields the MIT server leaves null.
fn assert_prisma_record(response: &TeamBlockResponse) {
    let JsonData::Object(fields) = data(response) else {
        panic!("the block response is a JSON object");
    };
    assert_eq!(fields.len(), 35);
    assert_eq!(
        fields.get("litellm_organization_table"),
        Some(&JsonData::Null)
    );
    assert_eq!(fields.get("projects"), Some(&JsonData::Null));
    // the typed row model names both member identities, so the stored null email is explicit here
    assert_eq!(
        fields.get("members_with_roles"),
        Some(&parse(
            r#"[{"user_id":"team-admin","user_email":null,"role":"admin"}]"#
        ))
    );
}
