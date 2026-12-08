use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::DbSession;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_server_base::key_fields::values::Amount;

use crate::member_row_write::error::MemberRowWriteError;

// LiteLLM's _user_table, _team_membership_table and _append_team_id_if_absent over one connection at a time.
#[async_trait]
pub trait MemberTableWrites: Send + Sync {
    fn session<'session>(&'session self) -> Option<&'session DbSession<'session>>;

    async fn upsert_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError>;

    async fn create_user(
        &self,
        create: &BTreeMap<String, JsonData>,
    ) -> Result<Option<LiteLLMUserTable>, MemberRowWriteError>;

    async fn find_users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberRowWriteError>;

    async fn append_team_if_absent(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), MemberRowWriteError>;

    async fn upsert_membership(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> Result<LiteLLMTeamMembership, MemberRowWriteError>;
}

// _resolve_member_budget_id's arguments once the user rows are written; the actor is already chosen.
pub struct MemberBudgetRequest<'request> {
    pub max_budget_in_team: Option<Amount>,
    pub allowed_models: Option<&'request [String]>,
    pub budget_duration: Option<&'request str>,
    pub default_team_budget_id: Option<&'request str>,
    pub actor: &'request str,
}

// B862's member budget selection, kept behind a port because betterlite-server-spend depends on this crate.
#[async_trait]
pub trait MemberBudgetSelection: Send + Sync {
    async fn resolve<'call>(
        &self,
        request: &'call MemberBudgetRequest<'call>,
        session: Option<&'call DbSession<'call>>,
    ) -> Result<Option<String>, MemberRowWriteError>;
}
