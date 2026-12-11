#[cfg(test)]
pub(crate) mod database;

mod effects;
#[cfg(test)]
pub(crate) mod support;

use super::{budgets::TeamBudgets, error::SignupError, references::References};
use crate::config_overlay_port::{ConfigOverlayPort, ConfigOverlayPortError};
use crate::settings_services::{
    keys::SettingKey,
    ports::{ConfigAudit, ConfigAuditEntry, LitellmSettingPublisher},
};
use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::postgres_store::{errors::DbError, session::PostgresStore};
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::{
    proxy_request_contracts::user::NewUserRequestTeam, team_update::error::TeamUpdateError,
};
use betterlite_server_mcp::proxy_config_state::{
    database::{ConfigStateDatabase, SectionWrite},
    error::ConfigStateError,
    snapshot::ConfigWithBaseline,
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

#[derive(Default)]
pub struct Fixture {
    pub config: BTreeMap<String, JsonValue>,
    pub teams: BTreeSet<String>,
    pub organizations: BTreeSet<String>,
    pub failed_team: Option<String>,
    pub failure: Option<ConfigOverlayPortError>,
    pub fail_save: bool,
    pub postgres: Option<PostgresStore>,
    pub observed: Observations,
}

#[derive(Default)]
pub struct Observations {
    pub events: Mutex<Vec<String>>,
    pub budgets: Mutex<BTreeMap<String, Option<String>>>,
    pub runtime: Mutex<Option<JsonValue>>,
    pub saved: Mutex<Option<BTreeMap<String, JsonValue>>>,
    pub audits: Mutex<Vec<ConfigAuditEntry>>,
}

#[derive(Serialize)]
pub struct ObservationResponse {
    status: u16,
    body: JsonValue,
    runtime: Option<JsonValue>,
    budgets: BTreeMap<String, Option<String>>,
    reloads: usize,
    team_reads: usize,
}

#[async_trait]
#[mutants::skip]
impl ConfigOverlayPort for Fixture {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, ConfigOverlayPortError> {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("reload".to_owned());
        self.failure.map_or_else(
            || {
                Ok(ConfigWithBaseline::with_baseline(
                    self.config.clone(),
                    self.config.clone(),
                ))
            },
            Err,
        )
    }
    async fn serve_pass_through_endpoints(
        &self,
        _endpoints: &[JsonValue],
    ) -> Result<(), ConfigOverlayPortError> {
        Ok(())
    }
}

#[async_trait]
#[mutants::skip]
impl References for Fixture {
    async fn team_ids(&self, ids: &[String]) -> Result<BTreeSet<String>, SignupError> {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("teams:{}", ids.join(",")));
        reference_failure(self.failure).map_err(SignupError::Database)?;
        Ok(self.teams.clone())
    }
    async fn organization_exists(&self, id: &str) -> Result<bool, SignupError> {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("org:{id}"));
        reference_failure(self.failure).map_err(SignupError::Organization)?;
        Ok(self.organizations.contains(id))
    }
}

#[async_trait]
#[mutants::skip]
impl TeamBudgets for Fixture {
    async fn update(
        &self,
        team: &NewUserRequestTeam,
        caller: &Principal,
    ) -> Result<(), TeamUpdateError> {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("budget:{}:{}", team.team_id, caller.subject));
        self.persist_budget(&team.team_id, team.max_budget_in_team)
            .await
    }
}

#[mutants::skip]
impl LitellmSettingPublisher for Fixture {
    fn publish(&self, _setting: SettingKey, value: &JsonValue) {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("publish".to_owned());
        *self
            .observed
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(value.clone());
    }
}
#[async_trait]
#[mutants::skip]
impl ConfigAudit for Fixture {
    async fn record_config_update(&self, entry: ConfigAuditEntry) {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("audit".to_owned());
        self.observed
            .audits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry);
    }
}
#[async_trait]
#[mutants::skip]
impl ConfigStateDatabase for Fixture {
    fn seal_environment(
        &self,
        values: &BTreeMap<String, JsonValue>,
    ) -> Result<BTreeMap<String, JsonValue>, ConfigStateError> {
        Ok(values.clone())
    }
    async fn merge_section(
        &self,
        write: &SectionWrite,
    ) -> Result<Option<BTreeMap<String, JsonValue>>, ConfigStateError> {
        self.observed
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push("save".to_owned());
        if self.fail_save {
            return Err(ConfigStateError::Database {
                source: DbError::CreateNull,
            });
        }
        *self
            .observed
            .saved
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(write.changed.clone());
        Ok(Some(write.changed.clone()))
    }
    async fn insert_config(&self, _rows: &[(String, JsonValue)]) -> Result<(), ConfigStateError> {
        Ok(())
    }
    async fn merge_environment_variables(
        &self,
        _sealed: &BTreeMap<String, JsonValue>,
        _deleted: &BTreeSet<String>,
    ) -> Result<(), ConfigStateError> {
        Ok(())
    }
}

#[mutants::skip]
impl Fixture {
    async fn persist_budget(
        &self,
        team_id: &str,
        budget: Option<Amount>,
    ) -> Result<(), TeamUpdateError> {
        if self.failed_team.as_deref() == Some(team_id) {
            return Err(TeamUpdateError::http(400, "injected team failure"));
        }
        let amount = budget.map(|value| value.0.to_string());
        if let Some(store) = &self.postgres {
            let client = store
                .session()
                .await
                .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
            client
                .execute(
                    "UPDATE \"LiteLLM_TeamTable\" SET budget = $2 WHERE team_id = $1",
                    &[&team_id, &amount],
                )
                .await
                .map_err(|error| TeamUpdateError::plain(&error.to_string()))?;
        }
        self.observed
            .budgets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(team_id.to_owned(), amount);
        Ok(())
    }
}

#[mutants::skip]
const fn reference_failure<E>(failure: Option<ConfigOverlayPortError>) -> Result<(), DbError<E>> {
    match failure {
        None => Ok(()),
        Some(ConfigOverlayPortError::DatabaseUnavailable) => Err(DbError::NoDbConnected),
        Some(ConfigOverlayPortError::Reload | ConfigOverlayPortError::PassThrough) => {
            Err(DbError::CreateNull)
        }
    }
}

#[mutants::skip]
impl Observations {
    #[must_use]
    pub fn response(&self, status: u16, body: JsonValue) -> ObservationResponse {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let budgets = self
            .budgets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let events = self.events.lock().unwrap_or_else(PoisonError::into_inner);
        let reloads = events.iter().filter(|event| *event == "reload").count();
        let team_reads = events
            .iter()
            .filter(|event| event.starts_with("teams:"))
            .count();
        drop(events);
        ObservationResponse {
            status,
            body,
            runtime,
            budgets,
            reloads,
            team_reads,
        }
    }
}
