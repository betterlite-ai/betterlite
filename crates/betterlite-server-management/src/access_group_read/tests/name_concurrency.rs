#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_db::postgres_store::errors::DbError;
use tokio::sync::Barrier;
use tokio::time::timeout;

use super::support::{database, group};
use crate::access_group_read::names::GroupDisplayNames;
use crate::access_group_read::responses::responses_for;
use crate::management_display_names::DisplayNameError;

struct BarrierNames {
    barrier: Arc<Barrier>,
}

// Every batch waits for the other two, so a caller that runs them one after another times out
macro_rules! barrier_batch {
    ($method:ident) => {
        async fn $method(
            &self,
            _ids: &[String],
        ) -> Result<BTreeMap<String, String>, DisplayNameError> {
            match timeout(Duration::from_secs(10), self.barrier.wait()).await {
                Ok(_) => Ok(BTreeMap::new()),
                Err(_) => Err(DisplayNameError::Database(DbError::NoDbConnected)),
            }
        }
    };
}

impl GroupDisplayNames for BarrierNames {
    barrier_batch!(mcp_server_names);
    barrier_batch!(agent_names);
    barrier_batch!(key_names);
}

#[tokio::test]
async fn name_batches_run_together() {
    let db = database(vec![group("g1")], Vec::new());
    let names = BarrierNames {
        barrier: Arc::new(Barrier::new(3)),
    };
    let responses = responses_for(&db, &names, &db.groups)
        .await
        .expect("the three batches meet");
    assert_eq!(responses.len(), 1);
}
