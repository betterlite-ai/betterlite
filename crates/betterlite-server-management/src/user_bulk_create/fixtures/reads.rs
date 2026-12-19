use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::PoisonError;

use crate::user_bulk_create::ports::AuditRow;
use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::backend;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::decode::to_object;
use secrecy::SecretString;
use tokio::task::yield_now;
use uuid::Uuid;

use crate::member_request_contracts::members::OneOrMany;
use crate::user_bulk_create::key::KeyInput;
use crate::user_bulk_create::ports::{Collaborators, Identity, KeyResponse, OrganizationCall};

use super::database::{AUDIT_ROWS, identities, permission, query_rows};
use super::types::{FixtureError, Step, StoredUser};
use super::world::World;

#[async_trait]
impl Collaborators for World {
    type Error = FixtureError;

    fn new_id(&self) -> Uuid {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.next_id = state.next_id.saturating_add(1);
        Uuid::from_u128(state.next_id)
    }

    fn error_kind(error: &Self::Error) -> &str {
        match error {
            FixtureError::Http(_) => "HTTPException",
            FixtureError::Json(_)
            | FixtureError::Decode(_)
            | FixtureError::Request(_)
            | FixtureError::Auth(_) => "ValidationError",
            FixtureError::Injected { .. }
            | FixtureError::Write(_)
            | FixtureError::Permission(_)
            | FixtureError::Database(_) => "RuntimeError",
        }
    }

    fn http_detail(error: &Self::Error) -> Option<&JsonData> {
        if let FixtureError::Http(detail) = error {
            Some(detail)
        } else {
            None
        }
    }

    async fn users_by_ids(&self, ids: &[String]) -> Result<Vec<Identity>, Self::Error> {
        find_users(self, ids, Lookup::Id).await
    }

    async fn users_by_emails(
        &self,
        original_emails: &[String],
    ) -> Result<Vec<Identity>, Self::Error> {
        find_users(self, original_emails, Lookup::Email).await
    }

    async fn teams(&self, ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, Self::Error> {
        self.record(format!("teams:{}", ids.join(",")), Step::Teams, "")?;
        Ok(self
            .input
            .teams
            .iter()
            .filter(|team| ids.contains(&team.fields.base.team_id))
            .cloned()
            .collect())
    }

    async fn billable_count(&self) -> Result<u64, Self::Error> {
        self.record("count".to_owned(), Step::Count, "")?;
        Ok(self.input.billable)
    }

    async fn set_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), Self::Error> {
        let id = if let Some(JsonData::String(value)) = fields.get("user_id") {
            value.clone()
        } else {
            String::new()
        };
        self.record(format!("prepare:{id}"), Step::Prepare, &id)?;
        if let Some(database) = &self.database {
            permission(database, fields).await?;
        } else if matches!(fields.get("object_permission"), Some(JsonData::Object(_))) {
            let permission = format!("permission-{id}");
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .permissions
                .push(permission.clone());
            fields.insert(
                "object_permission_id".to_owned(),
                JsonData::String(permission),
            );
            fields.remove("object_permission");
        } else {
            // No permission object was requested.
        }
        fields.extend(self.input.prepare_extra.clone());
        Ok(())
    }

    async fn generate_key(&self, input: KeyInput<'_>) -> Result<KeyResponse, Self::Error> {
        let fields = to_object(&input)?;
        let outcome = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.keys.push(fields);
            state.active = state.active.saturating_add(1);
            state.peak = state.peak.max(state.active);
            drop(state);
            self.record(format!("key:{}", input.user_id), Step::Key, input.user_id)
        };
        yield_now().await;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.active = state.active.saturating_sub(1);
        drop(state);
        outcome?;
        if let Some(response) = &self.input.key_response {
            return Ok(serde_json::from_value(serde_json::to_value(response)?)?);
        }
        Ok(KeyResponse {
            token: SecretString::from(format!("sk-{}", input.user_id)),
        })
    }

    async fn add_organization(&self, call: OrganizationCall<'_>) -> Result<(), Self::Error> {
        let user = match &call.request.member {
            OneOrMany::One(member) => member.base.user_id.as_deref().unwrap_or_default(),
            OneOrMany::Many(_) => "unexpected-many",
        };
        self.record(
            format!(
                "org:{user}:{}:{}:internal_user",
                call.request.organization_id, call.path
            ),
            Step::Organization,
            &call.request.organization_id,
        )?;
        Ok(())
    }

    async fn audit_rows(&self, ids: &[String]) -> Result<Vec<AuditRow>, Self::Error> {
        self.record(format!("audit-read:{}", ids.join(",")), Step::AuditRead, "")?;
        if let Some(database) = &self.database {
            return query_rows(database, AUDIT_ROWS, ids, |row| {
                let text: String = row.try_get(0).map_err(backend::<Infallible>)?;
                serde_json::from_str(&text).map_err(FixtureError::Json)
            })
            .await;
        }
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state
            .persisted
            .values()
            .filter(|user| ids.contains(&user.user_id))
            .map(|user| {
                let document = serde_json::to_value(user)?;
                serde_json::from_value(document).map_err(FixtureError::Json)
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
enum Lookup {
    Id,
    Email,
}

impl Lookup {
    fn matches(self, row: &StoredUser, wanted: &[String]) -> bool {
        match self {
            Self::Id => wanted.contains(&row.user_id),
            Self::Email => row.user_email.as_ref().is_some_and(|email| {
                wanted
                    .iter()
                    .any(|value| value.to_lowercase() == email.to_lowercase())
            }),
        }
    }
}

async fn find_users(
    world: &World,
    wanted: &[String],
    lookup: Lookup,
) -> Result<Vec<Identity>, FixtureError> {
    let (event, step) = match lookup {
        Lookup::Id => (format!("ids:{}", wanted.join(",")), Step::Ids),
        Lookup::Email => (
            format!("emails:{}:insensitive", wanted.join(",")),
            Step::Emails,
        ),
    };
    world.record(event, step, "")?;
    if let Some(database) = &world.database {
        return identities(database, wanted, matches!(lookup, Lookup::Email)).await;
    }
    let mut found = Vec::new();
    for row in &world.input.stored {
        if lookup.matches(row, wanted) {
            found.push(Identity {
                user_id: row.user_id.clone(),
                user_email: row.user_email.clone(),
            });
        }
    }
    Ok(found)
}
