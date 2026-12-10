use std::time::Duration;

use crate::lifespan::ports::StartupSteps;

const GRANT_MIGRATION_ATTEMPTS: u32 = 3;
const GRANT_MIGRATION_DELAY: Duration = Duration::from_secs(5);

pub async fn run(steps: &dyn StartupSteps) {
    match steps.password_migration().await {
        Ok(result) => tracing::info!("Password migration: {result}"),
        Err(error) => tracing::warn!("Password migration skipped: {error}"),
    }
    grant_ids(steps).await;
}

async fn grant_ids(steps: &dyn StartupSteps) {
    for attempt in 1..=GRANT_MIGRATION_ATTEMPTS {
        if !attempt_grant_id_migration(steps, attempt).await {
            break;
        }
        if attempt < GRANT_MIGRATION_ATTEMPTS {
            tokio::time::sleep(GRANT_MIGRATION_DELAY).await;
        }
    }
}

async fn attempt_grant_id_migration(steps: &dyn StartupSteps, attempt: u32) -> bool {
    match steps.agent_grant_migration().await {
        Ok(result) => {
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
        Err(error) => {
            tracing::warn!("Legacy agent grant id migration attempt {attempt}/3 failed: {error}");
            true
        }
    }
}
