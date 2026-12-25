use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_server_management::ui_sessions::error::UiSessionError;
use betterlite_server_management::ui_sessions::ports::PasswordHashing;
use betterlite_server_management::user_fields::duplicates::{
    DuplicateField, DuplicateLookupError, DuplicateQuery, DuplicateUserLookup,
};
use betterlite_server_management::user_fields::membership::{
    TeamAddCall, TeamAddError, TeamMemberAdder,
};
use betterlite_server_management::user_fields::projections::{TeamIdsError, UserTeamRow};
use secrecy::SecretString;
use serde_json::Value;

use super::types::FailureKind;

// the hash text is not the contract; both peers report the marker
pub(crate) struct FixedHasher;

#[async_trait]
impl PasswordHashing for FixedHasher {
    async fn hash_password(&self, _password: &SecretString) -> Result<String, UiSessionError> {
        Ok("<hashed>".to_owned())
    }

    async fn verify_password(&self, _password: &SecretString, _stored: &str) -> bool {
        false
    }
}

pub(crate) struct RecordedDuplicates {
    pub stored: Option<String>,
    pub queries: Mutex<Vec<(String, String, bool)>>,
}

#[async_trait]
impl DuplicateUserLookup for RecordedDuplicates {
    async fn existing_value(
        &self,
        query: &DuplicateQuery<'_>,
    ) -> Result<Option<String>, DuplicateLookupError> {
        let (name, insensitive) = match query.field {
            DuplicateField::Email => ("user_email", true),
            DuplicateField::Id => ("user_id", false),
        };
        self.queries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.to_owned(), query.value.to_owned(), insensitive));
        Ok(self.stored.clone())
    }
}

pub(crate) struct ScriptedTeamAdder {
    pub failure: FailureKind,
    pub request: Mutex<Option<Value>>,
}

#[async_trait]
impl TeamMemberAdder for ScriptedTeamAdder {
    async fn add_member(&self, call: &TeamAddCall<'_>) -> Result<(), TeamAddError> {
        let encoded = serde_json::to_value(call.request).ok();
        *self.request.lock().unwrap_or_else(PoisonError::into_inner) = encoded;
        match self.failure {
            FailureKind::Success => Ok(()),
            FailureKind::HttpKnown => Err(TeamAddError::Http {
                status: 400,
                message: "Member already exists in team".to_owned(),
            }),
            FailureKind::HttpOther => Err(TeamAddError::Http {
                status: 400,
                message: "the budget is invalid".to_owned(),
            }),
            FailureKind::ProxyDuplicate => Err(TeamAddError::Proxy {
                error_type: "team_member_already_in_team".to_owned(),
                message: "duplicate member".to_owned(),
            }),
            FailureKind::OtherSubstring => Err(TeamAddError::Other {
                message: "the member doesn't exist".to_owned(),
            }),
            FailureKind::Unexpected => Err(TeamAddError::Other {
                message: "unexpected failure".to_owned(),
            }),
        }
    }
}

pub(crate) struct ScriptedTeams {
    pub teams: Option<Vec<String>>,
}

#[async_trait]
impl UserTeamRow for ScriptedTeams {
    async fn teams_of(&self, _user_id: &str) -> Result<Option<Vec<String>>, TeamIdsError> {
        Ok(self.teams.clone())
    }
}

pub(crate) fn recorded_query(queries: &Mutex<Vec<(String, String, bool)>>) -> Value {
    let recorded = queries.lock().unwrap_or_else(PoisonError::into_inner);
    match recorded.first() {
        Some((field, value, insensitive)) => serde_json::json!({
            "field": field,
            "value": value,
            "insensitive": insensitive,
        }),
        None => Value::Null,
    }
}
