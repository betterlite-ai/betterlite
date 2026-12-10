use std::error::Error;
use std::num::TryFromIntError;

use betterlite_config::loader::ConfigError;
use betterlite_server_base::key_fields::error::DecodeError;
use betterlite_server_base::team_access::error::TeamAccessError;

use crate::bulk_user_write::error::BulkWriteError;

#[derive(Debug, thiserror::Error)]
pub enum CreateError<E: Error + 'static> {
    #[error("{0}")]
    Collaborator(#[source] E),
    #[error("{0}")]
    Defaults(#[from] ConfigError),
    #[error("{0}")]
    Write(#[from] BulkWriteError),
    #[error("{0}")]
    Decode(#[from] DecodeError),
    #[error("{0}")]
    Access(#[from] TeamAccessError),
    #[error("the batch count does not fit the response")]
    Count(#[from] TryFromIntError),
}
