use super::super::member::{Catalog, MemberPolicy, MemberWrite};
use super::super::{Mutation, SlotBackend, SlotError, SlotTransaction, coordinate};
use super::scenario::Scenario;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::store::deployment_from_row;
use crate::model_team_assignment::types::{ModelTable, PreparedUpdate, StoredDeployment};
use async_trait::async_trait;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use std::sync::{Mutex, PoisonError};
use tokio::sync::Semaphore;
use tokio::task::yield_now;

pub struct Memory {
    pub scenario: Scenario,
    pub events: Mutex<Vec<String>>,
    pub rows: Mutex<Vec<ProxyModelTable>>,
    pub semaphore: Semaphore,
}

impl Memory {
    pub fn seeded(scenario: Scenario) -> Result<Self, SlotError> {
        let memory = Self {
            scenario,
            events: Mutex::new(Vec::new()),
            rows: Mutex::new(Vec::new()),
            semaphore: Semaphore::new(1),
        };
        memory.seed()?;
        Ok(memory)
    }

    pub fn event(&self, name: &str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
    }
    #[must_use]
    pub fn member<'memory>(
        &'memory self,
        catalog: &'memory Catalog,
    ) -> Option<MemberWrite<'memory>> {
        if self.scenario == Scenario::Plain {
            return None;
        }
        let updating = matches!(
            self.scenario,
            Scenario::Update
                | Scenario::Stale
                | Scenario::ForeignOwner
                | Scenario::ForeignTeam
                | Scenario::MissingRow
        );
        Some(MemberWrite {
            backend: self,
            policy: self,
            catalog: (self.scenario != Scenario::MissingCatalog).then_some(catalog),
            team_id: "team",
            actor_id: Some("actor"),
            model_id: updating.then_some("router-1"),
            updated_at: None,
            public_name: "router",
        })
    }
    pub fn seed(&self) -> Result<(), SlotError> {
        if matches!(
            self.scenario,
            Scenario::CreateConflict
                | Scenario::Update
                | Scenario::Stale
                | Scenario::ForeignOwner
                | Scenario::ForeignTeam
        ) {
            let mut prepared = PreparedModel {
                model_id: "router-1".to_owned(),
                model_name: "router".to_owned(),
                litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
                model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
                created_by: "actor".to_owned(),
                updated_by: "actor".to_owned(),
            };
            if self.scenario == Scenario::ForeignOwner {
                prepared.created_by = "someone-else".to_owned();
            }
            if self.scenario == Scenario::ForeignTeam {
                prepared.model_info = "{\"team_id\":\"other\"}".to_owned();
            }
            let mut row = row_of(&prepared)?;
            if self.scenario == Scenario::Stale {
                row.fields.updated_at = serde_json::from_str("\"2026-01-01T00:00:00\"")?;
            }
            self.rows
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(row);
        }
        Ok(())
    }
}

pub fn row_of(prepared: &PreparedModel) -> Result<ProxyModelTable, serde_json::Error> {
    #[derive(serde::Serialize)]
    struct Record<'row> {
        model_id: &'row str,
        model_name: &'row str,
        litellm_params: &'row str,
        model_info: &'row str,
        created_by: &'row str,
        updated_by: &'row str,
    }
    let text = serde_json::to_string(&Record {
        model_id: &prepared.model_id,
        model_name: &prepared.model_name,
        litellm_params: &prepared.litellm_params,
        model_info: &prepared.model_info,
        created_by: &prepared.created_by,
        updated_by: &prepared.updated_by,
    })?;
    serde_json::from_str(&text)
}

#[async_trait]
impl SlotBackend for Memory {
    async fn transact(
        &self,
        member: &MemberWrite<'_>,
        mutation: &Mutation<'_>,
    ) -> Result<ProxyModelTable, SlotError> {
        let permit = self
            .semaphore
            .acquire()
            .await
            .map_err(|_| SlotError::Unavailable)?;
        self.event("begin");
        let before = self
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let result = coordinate(self, member, mutation).await;
        if result.is_ok() {
            self.event("commit");
        } else {
            *self.rows.lock().unwrap_or_else(PoisonError::into_inner) = before;
            self.event("rollback");
        }
        drop(permit);
        if result.is_ok() {
            self.event("publish");
        }
        result
    }
}

#[async_trait]
impl SlotTransaction for Memory {
    async fn advisory_lock(&self) -> Result<(), SlotError> {
        self.event("advisory");
        yield_now().await;
        Ok(())
    }
    async fn row_lock(&self, _model_id: &str) -> Result<(), SlotError> {
        self.event("row_lock");
        Ok(())
    }
    async fn team(&self, _team_id: &str) -> Result<Option<LiteLLMTeamTable>, SlotError> {
        self.event("team");
        if self.scenario == Scenario::MissingTeam {
            return Ok(None);
        }
        Ok(Some(serde_json::from_str("{\"team_id\":\"team\"}")?))
    }
    async fn models(&self, model_id: Option<&str>) -> Result<Vec<ProxyModelTable>, SlotError> {
        self.event(if model_id.is_some() { "model" } else { "names" });
        Ok(self
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
    async fn write(&self, mutation: &Mutation<'_>) -> Result<ProxyModelTable, SlotError> {
        self.event("write");
        let prepared = match mutation {
            Mutation::Create(model) => *model,
            Mutation::Update { .. } => return Err(SlotError::Unavailable),
        };
        let row = row_of(prepared)?;
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(row.clone());
        if self.scenario == Scenario::WriteFailure {
            return Err(SlotError::Refused {
                status: 500,
                message: "Internal Server Error".to_owned(),
            });
        }
        Ok(row)
    }
}

#[async_trait]
impl MemberPolicy for Memory {
    async fn authorize_team(&self, _team: &LiteLLMTeamTable) -> Result<(), SlotError> {
        self.event("authorize");
        if self.scenario == Scenario::TeamDenied {
            return Err(SlotError::Refused {
                status: 403,
                message: "Forbidden".to_owned(),
            });
        }
        Ok(())
    }
    async fn authorize_dependencies(
        &self,
        _transaction: &dyn SlotTransaction,
        _team: &LiteLLMTeamTable,
    ) -> Result<(), SlotError> {
        self.event("dependencies");
        if self.scenario == Scenario::DependencyDenied {
            return Err(SlotError::Refused {
                status: 403,
                message: "Forbidden".to_owned(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl ModelTable for Memory {
    async fn create(
        &self,
        prepared: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        self.event("write");
        let row = row_of(prepared).map_err(|source| ModelTeamAssignmentError::Row { source })?;
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(row.clone());
        deployment_from_row(&row)
    }
    async fn update(
        &self,
        _model_id: &str,
        _update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        Err(ModelTeamAssignmentError::NoDatabase)
    }
}
