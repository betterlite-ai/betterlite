use crate::model_group_data::discovery::require_group_exists;
use crate::model_group_data::ports::GroupDatabase;

use super::failure::{WriteFailure, existence_error};

// The update and delete existence blocks: the exact-name 404 passes through, and every other failure gets the block's own 500 text.
pub(crate) async fn require_existing<Database>(
    access_group: &str,
    database: &Database,
) -> Result<(), WriteFailure>
where
    Database: GroupDatabase + ?Sized,
{
    match require_group_exists(access_group, database).await {
        Ok(()) => Ok(()),
        Err(error) => Err(existence_error(error)),
    }
}
