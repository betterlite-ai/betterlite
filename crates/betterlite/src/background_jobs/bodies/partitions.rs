use async_trait::async_trait;
use betterlite_db::spend_partitions::calendar::UtcPartitionClock;
use betterlite_db::spend_partitions::catalog::RemainingBudget;
use betterlite_db::spend_partitions::manager::{PartitionMaintenanceError, SpendPartitionManager};
use betterlite_db::spend_retention::runner::partitions::PartitionMaintenance;
use chrono::{DateTime, Utc};
use tokio_postgres::Client;

use super::ports::PartitionPort;

// SpendLogCleanup's partition maintenance over the spend storage policy's interval and look-ahead
pub struct SpendPartitions {
    pub manager: SpendPartitionManager<UtcPartitionClock>,
}

#[async_trait]
impl PartitionPort for SpendPartitions {
    async fn is_partitioned(&self, client: &mut Client, remaining: RemainingBudget<'_>) -> bool {
        PartitionMaintenance::is_partitioned(&self.manager, client, remaining).await
    }

    async fn ensure_upcoming(&self, client: &mut Client, remaining: RemainingBudget<'_>) {
        PartitionMaintenance::ensure_upcoming(&self.manager, client, remaining).await;
    }

    async fn drop_expired(
        &self,
        client: &mut Client,
        cutoff: DateTime<Utc>,
        remaining: RemainingBudget<'_>,
    ) -> Result<Vec<String>, PartitionMaintenanceError> {
        PartitionMaintenance::drop_expired(&self.manager, client, cutoff, remaining).await
    }
}
