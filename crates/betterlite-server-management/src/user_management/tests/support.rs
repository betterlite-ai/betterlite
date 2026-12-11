#![cfg(test)]

use crate::member_request_contracts::members::OneOrMany;
use betterlite_db::team_rows::member::MemberRole;
use std::slice::from_ref;
use std::sync::Mutex;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::default_user_teams::{DefaultTeam, Teams};
use betterlite_config::sections::{
    budget_reset::BudgetResetSettings, default_user_teams, user_fields,
};
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use super::super::error::CreateError;
use super::super::fields::Fields;
use super::super::{CreateEffects, CreateRun, CreateSettings, new_user};
use crate::key_create_caller::CreateCaller;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::user_fields::duplicates::{
    DuplicateField, DuplicateLookupError, DuplicateQuery, DuplicateUserLookup,
};
use crate::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder, TeamAddCall, TeamAddError,
    TeamMemberAdder,
};
use crate::user_fields::projections::{TeamIdsError, UserTeamRow};

#[derive(Debug, thiserror::Error)]
#[error("injected generation failure")]
pub(super) struct GenerationFailure;

#[derive(Default)]
pub(super) struct Harness {
    pub calls: Mutex<Vec<String>>,
    pub sent: Mutex<Fields>,
    pub fail_generation: bool,
    pub null_token: bool,
    pub duplicate: Option<DuplicateField>,
}

impl Harness {
    pub(super) async fn run(
        &self,
        input: &str,
        role: Option<UserRole>,
        database: bool,
    ) -> Result<Fields, CreateError<GenerationFailure>> {
        let request = NewUserRequest::from_value(&serde_json::from_str(input).unwrap()).unwrap();
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(Fields::new())).unwrap();
        let caller = caller_with_role(role);
        let defaults = user_fields::Settings::default();
        let teams = default_user_teams::Settings {
            teams: Teams::Configured(vec![DefaultTeam::Id("default".to_owned())]),
        };
        let reset = BudgetResetSettings::default();
        let zones = TimeZoneDatabase::from_env();
        let now: DateTime<Utc> = "2026-01-01T00:00:00Z".parse().unwrap();
        let run = CreateRun {
            effects: self,
            duplicates: database.then_some(self),
            team_rows: self,
            team_adder: self,
            org_adder: self,
            auth: &auth,
            caller: &caller,
            settings: CreateSettings {
                fields: &defaults,
                defaults: None,
                teams: &teams,
                reset: &reset,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
                zones: &zones,
            },
        };
        new_user(&run, &request).await
    }
}

const fn caller_with_role(role: Option<UserRole>) -> CreateCaller {
    CreateCaller {
        user_id: None,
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
    }
}

#[async_trait]
impl CreateEffects for Harness {
    type Error = GenerationFailure;

    async fn object_permission(&self, fields: &mut Fields) -> Result<(), GenerationFailure> {
        self.calls.lock().unwrap().push("object".to_owned());
        fields.insert(
            "object_permission_id".to_owned(),
            JsonData::String("grants".to_owned()),
        );
        Ok(())
    }

    async fn generate_user(&self, fields: &Fields) -> Result<Fields, GenerationFailure> {
        self.calls.lock().unwrap().push("generation".to_owned());
        *self.sent.lock().unwrap() = fields.clone();
        if self.fail_generation {
            return Err(GenerationFailure);
        }
        Ok(Fields::from([
            (
                "user_id".to_owned(),
                JsonData::String("generated".to_owned()),
            ),
            (
                "token".to_owned(),
                if self.null_token {
                    JsonData::Null
                } else {
                    JsonData::String("raw-key".to_owned())
                },
            ),
        ]))
    }

    fn schedule_hook(&self, request: &NewUserRequest, response: &Fields, _auth: &UserAPIKeyAuth) {
        assert_eq!(request.user_email.as_deref(), Some("user@example.com"));
        assert_eq!(
            response.get("key"),
            Some(&JsonData::String("raw-key".to_owned()))
        );
        self.calls.lock().unwrap().push("hook".to_owned());
    }
}

#[async_trait]
impl DuplicateUserLookup for Harness {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        self.calls
            .lock()
            .unwrap()
            .push(query.field.label().to_owned());
        Ok((self.duplicate == Some(query.field)).then(|| query.value.to_owned()))
    }
}

#[async_trait]
impl UserTeamRow for Harness {
    async fn teams_of(&self, user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        assert_eq!(user_id, "generated");
        self.calls.lock().unwrap().push("fetch".to_owned());
        Ok(Some(vec!["actual".to_owned()]))
    }
}

#[async_trait]
impl TeamMemberAdder for Harness {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("team:{}", call.request.team_id));
        let members = match &call.request.member {
            OneOrMany::One(member) => from_ref(member),
            OneOrMany::Many(members) => members.as_slice(),
        };
        let member = members.first().unwrap();
        assert_eq!(member.base.user_id.as_deref(), Some("generated"));
        assert_eq!(member.base.user_email.as_deref(), Some("user@example.com"));
        assert_eq!(member.role, MemberRole::User);
        assert_eq!(call.request.max_budget_in_team, None);
        Ok(())
    }
}

#[async_trait]
impl OrganizationMemberAdder for Harness {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        assert_eq!(call.path, "/user/new");
        self.calls
            .lock()
            .unwrap()
            .push(format!("org:{}", call.request.organization_id));
        Err(OrganizationAddError {
            message: "injected organization failure".to_owned(),
        })
    }
}
