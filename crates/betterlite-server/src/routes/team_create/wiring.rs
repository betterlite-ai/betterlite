use std::sync::Arc;

use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::team_create::audit::SinkTeamCreateAudit;
use betterlite_server_management::team_create::error::TeamCreateError;
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use chrono::{DateTime, Utc};

use super::Engine;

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

pub(super) const fn reset_clock(engine: &Engine, now: DateTime<Utc>) -> BudgetResetClock<'_> {
    BudgetResetClock {
        now,
        settings: &engine.budget_reset,
        database: &engine.database,
    }
}
