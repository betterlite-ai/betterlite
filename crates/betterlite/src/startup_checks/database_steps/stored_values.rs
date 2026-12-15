use betterlite_db::database_reencryption::outcome::MigrationFailure;

// The driver cause stays reachable through the field, while Debug and Display use the scrubbed failure.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message)]
pub struct StoredValuesFailure(pub MigrationFailure);
