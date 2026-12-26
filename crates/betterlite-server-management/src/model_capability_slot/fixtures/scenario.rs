#![cfg(any(test, feature = "testing"))]

use super::super::member::Catalog;
use super::super::{AutoRouterCapabilitySlot, SlotError};
use super::memory::Memory;
use crate::model_team_assignment::types::ModelTable as _;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};
use std::sync::{Mutex, PoisonError};

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Scenario {
    #[default]
    Success,
    Plain,
    MissingTeam,
    MissingCatalog,
    TeamDenied,
    DependencyDenied,
    CreateConflict,
    Update,
    Stale,
    ForeignOwner,
    ForeignTeam,
    MissingRow,
    WriteFailure,
    Concurrent,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub scenario: Scenario,
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub events: Vec<String>,
    pub rows: usize,
    pub status: Option<u16>,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub code: Option<String>,
}

pub async fn run(input: &Input) -> Result<Report, SlotError> {
    let memory = Memory::seeded(input.scenario)?;
    let catalog = Catalog {
        models: Vec::new(),
        router_aliases: Vec::new(),
        global_aliases: Vec::new(),
    };
    let params = JsonObject::new();
    let slot = AutoRouterCapabilitySlot {
        plain: &memory,
        member: memory.member(&catalog),
        failure: Mutex::new(None),
        effective_params: &params,
        model_id: None,
    };
    let prepared = PreparedModel {
        model_id: "router-1".to_owned(),
        model_name: "router".to_owned(),
        litellm_params: "{\"model\":\"auto_router\"}".to_owned(),
        model_info: "{\"id\":\"router-1\",\"team_id\":\"team\"}".to_owned(),
        created_by: "actor".to_owned(),
        updated_by: "actor".to_owned(),
    };
    let outcome = if input.scenario == Scenario::Concurrent {
        let (first, second) = tokio::join!(slot.create(&prepared), slot.create(&prepared));
        first.and(second)
    } else {
        slot.create(&prepared).await
    };
    let error = slot
        .failure
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner);
    if error.is_none() {
        outcome?;
    }
    Ok(report(memory, error.as_ref()))
}

fn report(memory: Memory, error: Option<&SlotError>) -> Report {
    let rows = memory
        .rows
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .len();
    Report {
        events: memory
            .events
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner),
        rows,
        status: error.map(SlotError::status),
        error_type: None,
        param: None,
        code: None,
    }
}
