use std::sync::{Arc, Mutex};

use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_server_base::team_access::access::TeamAccess;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::actors::FakeTables;
use super::audit::FakeAudit;
use super::cache::FakeCache;
use super::gauge::JournalGauge;
use super::jwt::FakeJwt;
use super::models::FakeModels;
use super::normalize::normalize_archive;
use super::org_roles::FakeOrgRoles;
use super::world::{Spec, World, lock};
use crate::key_archive::clock::ArchiveClock;
use crate::team_delete::error::{FailureStatus, TeamDeleteError};
use crate::team_delete::ports::TeamDeleteTables;
use crate::team_delete::service::TeamDelete;

const TEAM_MEMBERS_METRIC: &str = "litellm_team_members_metric";
const SUPPORTED_LABELS: [&str; 2] = ["team", "team_alias"];

pub struct FixedClock;

impl ArchiveClock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        DateTime::UNIX_EPOCH
    }
}

// the observable outcome of one delete_team call, in the same shape the Python helper records
#[derive(Debug, Serialize)]
pub struct Outcome {
    pub status: u16,
    pub error: String,
    pub deleted_teams: Vec<String>,
    pub events: Vec<String>,
    pub archives: Vec<JsonValue>,
    pub audits: Vec<JsonValue>,
    pub key_archives: Vec<String>,
    pub key_audits: Vec<String>,
    pub users: Vec<UserState>,
    pub memberships: Vec<MembershipState>,
    pub teams: Vec<String>,
    pub deleted: Vec<String>,
    pub metrics: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct UserState {
    pub user_id: String,
    pub teams: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct MembershipState {
    pub user_id: String,
    pub team_id: String,
}

pub async fn run(spec: &Spec) -> Result<Outcome, String> {
    let world = Arc::new(Mutex::new(World::from_spec(spec)?));
    let tables = FakeTables {
        state: Arc::clone(&world),
    };
    run_with_world(spec, world, &tables).await
}

pub async fn run_with_tables(
    spec: &Spec,
    tables: &dyn TeamDeleteTables,
) -> Result<Outcome, String> {
    let world = Arc::new(Mutex::new(World::from_spec(spec)?));
    run_with_world(spec, world, tables).await
}

struct Fakes {
    metrics: Arc<Mutex<Vec<String>>>,
    gauge: GaugeField<JournalGauge>,
    settings: PrometheusLabelSettings,
    models: FakeModels,
    audit: FakeAudit,
    cache: FakeCache,
    jwt: FakeJwt,
    access: TeamAccess,
    clock: FixedClock,
}

fn journal_gauge(metrics: &Arc<Mutex<Vec<String>>>) -> GaugeField<JournalGauge> {
    GaugeField {
        metric_name: TEAM_MEMBERS_METRIC,
        supported_labels: SUPPORTED_LABELS
            .iter()
            .map(|label| (*label).to_owned())
            .collect(),
        collector: JournalGauge {
            journal: Arc::clone(metrics),
            labels: Vec::new(),
        },
    }
}

fn build_fakes(spec: &Spec, world: &Arc<Mutex<World>>) -> Fakes {
    let metrics: Arc<Mutex<Vec<String>>> = Arc::default();
    let gauge = journal_gauge(&metrics);
    let models = FakeModels {
        state: Arc::clone(world),
    };
    let audit = FakeAudit {
        state: Arc::clone(world),
    };
    let cache = FakeCache {
        state: Arc::clone(world),
    };
    let jwt = FakeJwt {
        state: Arc::clone(world),
    };
    Fakes {
        metrics,
        gauge,
        settings: PrometheusLabelSettings::with_defaults(),
        models,
        audit,
        cache,
        jwt,
        access: TeamAccess {
            org_roles: Arc::new(FakeOrgRoles {
                org_admin: spec.caller.org_admin,
            }),
        },
        clock: FixedClock,
    }
}

fn service_for<'deps>(
    fakes: &'deps Fakes,
    tables: &'deps dyn TeamDeleteTables,
) -> TeamDelete<'deps, JournalGauge> {
    TeamDelete {
        tables,
        models: &fakes.models,
        access: &fakes.access,
        jwt: &fakes.jwt,
        audit: &fakes.audit,
        cache: &fakes.cache,
        gauge: Some(&fakes.gauge),
        labels: LabelSource::Values {
            settings: &fakes.settings,
            end_user_settings: EndUserCostTrackingSettings::default(),
        },
        clock: &fakes.clock,
    }
}

async fn run_with_world(
    spec: &Spec,
    world: Arc<Mutex<World>>,
    tables: &dyn TeamDeleteTables,
) -> Result<Outcome, String> {
    let (auth, header) = {
        let state = lock(&world);
        (state.auth.clone(), state.litellm_changed_by.clone())
    };
    let fakes = build_fakes(spec, &world);
    let service = service_for(&fakes, tables);
    let outcome = service
        .delete_teams(&spec.team_ids, &auth, header.as_deref())
        .await;
    // a rejection is the response's detail; every other failure becomes the wrapper's generic 500 message
    let (status, error, deleted_teams) = match outcome {
        Ok(result) => (200_u16, String::new(), result.deleted_teams),
        Err(TeamDeleteError::Rejection(rejection)) => (
            status_code(rejection.status()),
            rejection.to_string(),
            Vec::new(),
        ),
        Err(_) => (500_u16, String::from("Internal Server Error"), Vec::new()),
    };
    render(&world, status, error, deleted_teams, &fakes.metrics)
}

fn render(
    world: &Arc<Mutex<World>>,
    status: u16,
    error: String,
    deleted_teams: Vec<String>,
    metrics: &Arc<Mutex<Vec<String>>>,
) -> Result<Outcome, String> {
    let state = lock(world);
    let mut archives = state.archives.clone();
    for record in &mut archives {
        normalize_archive(record);
    }
    let audits = audit_records(&state)?;
    let users = state
        .users
        .iter()
        .map(|user| UserState {
            user_id: user.user_id.clone(),
            teams: user.teams.clone(),
        })
        .collect();
    let memberships = state
        .memberships
        .iter()
        .map(|(user_id, team_id)| MembershipState {
            user_id: user_id.clone(),
            team_id: team_id.clone(),
        })
        .collect();
    Ok(Outcome {
        status,
        error,
        deleted_teams,
        events: state.events.clone(),
        archives,
        audits,
        key_archives: state.archived_keys.clone(),
        key_audits: state.key_audits.clone(),
        users,
        memberships,
        teams: state.teams.keys().cloned().collect(),
        deleted: state.deleted.iter().cloned().collect(),
        metrics: lock(metrics).clone(),
    })
}

fn audit_records(state: &World) -> Result<Vec<JsonValue>, String> {
    let mut audits = Vec::with_capacity(state.audits.len());
    for record in &state.audits {
        let mut value = serde_json::to_value(record).map_err(|error| error.to_string())?;
        normalize_archive(&mut value);
        audits.push(value);
    }
    audits.sort_by_key(|value| {
        value
            .get("object_id")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned()
    });
    Ok(audits)
}

const fn status_code(status: FailureStatus) -> u16 {
    match status {
        FailureStatus::Internal => 500,
        FailureStatus::BadRequest => 400,
        FailureStatus::Forbidden => 403,
        FailureStatus::NotFound => 404,
    }
}
