use std::pin::pin;
use std::time::Duration;

use betterlite_auth::auth_read::table::ReadContext;
use betterlite_db::database_failures::deadline::DbLookupDeadlineExceeded;
use futures_util::future::{Either, select};
use tokio::time::sleep;

pub(crate) async fn tracked_lookup<Read: Future + Send>(
    context: &ReadContext,
    name: &str,
    read: Read,
) -> Result<Read::Output, DbLookupDeadlineExceeded> {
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
