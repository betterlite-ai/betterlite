use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::agent_registry::AgentRegistry;
use tokio::time::sleep;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::lifespan::ports::StartupSteps;

const GRANT_MIGRATION_ATTEMPTS: u32 = 3;
const GRANT_MIGRATION_DELAY: Duration = Duration::from_secs(5);

pub async fn run(steps: &dyn StartupSteps, database: &DatabaseHandle, agents: Arc<AgentRegistry>) {
    match steps.password_migration(database).await {
        Ok(result) => tracing::info!("Password migration: {result}"),
        Err(error) => tracing::warn!("Password migration skipped: {error}"),
    }
    grant_ids(steps, database, agents).await;
}

async fn grant_ids(steps: &dyn StartupSteps, db: &DatabaseHandle, agents: Arc<AgentRegistry>) {
    for attempt in 1..=GRANT_MIGRATION_ATTEMPTS {
        let retry = attempt_grant_id_migration(steps, db, &agents, attempt).await;
        if !retry {
            return;
        }
        if attempt < GRANT_MIGRATION_ATTEMPTS {
            sleep(GRANT_MIGRATION_DELAY).await;
        }
    }
}

async fn attempt_grant_id_migration(
    steps: &dyn StartupSteps,
    database: &DatabaseHandle,
    agents: &Arc<AgentRegistry>,
    attempt: u32,
) -> bool {
    let migrated = Arc::clone(agents);
    let result = match steps.agent_grant_migration(database, migrated).await {
        Ok(result) => result,
        Err(error) => {
            tracing::warn!("Legacy agent grant id migration attempt {attempt}/3 failed: {error}");
            return true;
        }
    };
    if result.rewritten > 0 {
        tracing::info!(
            "Rewrote {} object_permission rows from legacy config agent ids",
            result.rewritten
        );
    }
    if result.missed == 0 {
        return false;
    }
    tracing::warn!(
        "Legacy agent grant id migration attempt {attempt}/3 left {} rows unmigrated",
        result.missed
    );
    true
}
