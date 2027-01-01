use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::end_user_identity::existence::{
    EndUserExistence, ExistenceError, UserExistence, UserProbe,
};
use betterlite_auth::end_user_identity::resolve::exists_in_db;
use betterlite_db::database_failures::deadline::DbLookupDeadlineExceeded;
use futures_util::future::{Either, select};
use tokio::time::sleep;

pub(crate) struct TrackedValidation {
    pub(crate) end_users: Arc<dyn EndUserExistence>,
    pub(crate) users: Arc<dyn UserExistence>,
    pub(crate) reads: ReadContext,
}

#[async_trait]
impl EndUserExistence for TrackedValidation {
    async fn end_user_exists(&self, end_user_id: &str) -> Result<bool, ExistenceError> {
        let probe = exists_in_db(self.end_users.as_ref(), self.users.as_ref(), end_user_id);
        let valid = tracked_lookup(&self.reads, "end_user_validation", probe)
            .await
            .unwrap_or_else(|error| {
                tracing::debug!(%error, "end_user validation: existence probe exceeded its deadline");
                false
            });
        Ok(valid)
    }
}

// A combined probe owns both reads and their deadline, so a miss must not retry the user read.
pub(crate) struct NoFallback;

#[async_trait]
impl UserExistence for NoFallback {
    async fn user_exists(&self, _probe: &UserProbe<'_>) -> Result<bool, ExistenceError> {
        Ok(false)
    }
}

pub(crate) async fn tracked_lookup<Read>(
    context: &ReadContext,
    name: &str,
    read: Read,
) -> Result<Read::Output, DbLookupDeadlineExceeded>
where
    Read: Future + Send,
{
    let deadline_seconds = context.default_deadline_seconds;
    let budget = Duration::try_from_secs_f64(deadline_seconds).unwrap_or(Duration::MAX);
    // Poll the outer timer first so a nested read expiring on the same tick cannot mask it.
    match select(pin!(sleep(budget)), pin!(read)).await {
        Either::Right((answer, _timer)) => Ok(answer),
        Either::Left(((), _pending)) => {
            context.tracker.record_hit();
            Err(DbLookupDeadlineExceeded {
                lookup: name.to_owned(),
                deadline_seconds,
                cause: None,
            })
        }
    }
}
