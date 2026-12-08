use std::sync::Arc;

use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::{PrismaClient, TableError};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_management::team_create::audit::SinkTeamCreateAudit;
use betterlite_server_management::team_create::error::TeamCreateError;
use betterlite_server_management::team_create::postgres::PostgresTeamCreate;
use betterlite_server_management::team_create::service::TeamCreateSettings;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use chrono::{DateTime, Utc};

use super::budget::{TeamBudgetSelection, TeamBudgetWrites};
use super::engine;
use super::{Engine, Run, actor_name};

pub(super) struct Parts<'route> {
    pub(super) store: &'route Arc<PostgresStore>,
    pub(super) users: &'route Arc<UserLookup>,
    pub(super) audit: &'route Arc<SinkTeamCreateAudit>,
}

// the source checks the database before it reads any other input
pub(super) fn parts(engine: &Engine) -> Result<Parts<'_>, TeamCreateError> {
    let Some(store) = engine.store.as_ref() else {
        return Err(TeamCreateError::NoDatabase);
    };
    let Some(users) = engine.users.as_ref() else {
        return Err(TeamCreateError::Failure(String::from(
            "the team create route has no user lookup",
        )));
    };
    let Some(audit) = engine.audit.as_ref() else {
        return Err(TeamCreateError::Failure(String::from(
            "the team create route has no audit stack",
        )));
    };
    Ok(Parts {
        store,
        users,
        audit,
    })
}

pub(super) fn reset_clock(engine: &Engine, now: DateTime<Utc>) -> BudgetResetClock<'_> {
    BudgetResetClock {
        now,
        settings: &engine.budget_reset,
        database: &engine.database,
    }
}

pub(super) fn prisma_client<'connect>(
    engine: &'connect Engine,
    store: &'connect PostgresStore,
) -> PrismaClient<'connect> {
    PrismaClient {
        writer: store,
        reader: store,
        availability: &engine.availability,
    }
}

pub(super) fn build_selection<'connect>(
    engine: &'connect Engine,
    client: PrismaClient<'connect>,
    now: DateTime<Utc>,
) -> TeamBudgetSelection<'connect> {
    TeamBudgetSelection {
        client,
        clock: reset_clock(engine, now),
    }
}

pub(super) fn budget_writes<'connect>(
    run: &'connect Run<'_>,
    store: &'connect PostgresBudgetStore,
    now: DateTime<Utc>,
) -> TeamBudgetWrites<'connect> {
    TeamBudgetWrites {
        store,
        actor: actor_name(run.caller, run.engine.proxy_admin_name),
        clock: reset_clock(run.engine, now),
    }
}

pub(super) fn model_repository<'connect>(
    client: PrismaClient<'connect>,
    engine: &Engine,
) -> ModelRepository<'connect> {
    ModelRepository::new(
        Some(client),
        redis_config_change_publisher::<TableError>(None),
        None,
        engine::fresh_cipher(&engine.cipher_settings),
    )
}

pub(super) fn build_backend<'connect>(
    engine: &'connect Engine,
    store: &'connect PostgresStore,
    selection: &'connect TeamBudgetSelection<'_>,
) -> PostgresTeamCreate<'connect> {
    PostgresTeamCreate {
        store,
        cache: engine.invalidation.as_ref(),
        member_settings: &engine.member_settings,
        member_params: engine.member_params.as_ref(),
        member_budget: selection,
        availability: &engine.availability,
        timeout: engine.timeout,
    }
}

pub(super) fn build_settings<'connect>(
    engine: &'connect Engine,
    models: &'connect ModelRepository<'connect>,
    now: DateTime<Utc>,
) -> TeamCreateSettings<'connect> {
    TeamCreateSettings {
        team_limits: &engine.team_limits,
        legacy_defaults: &engine.legacy,
        budget_reset: &engine.budget_reset,
        clocks: ResetClocks {
            reset_now: now,
            calendar_now: now,
            calendar_timezone: None,
        },
        timezone_database: &engine.database,
        models: Some(models),
        configured: engine.catalog.as_ref(),
        metadata_validators: &engine.validators,
        metadata_settings: &engine.metadata_settings,
        proxy_admin_name: engine.proxy_admin_name,
        now,
    }
}
