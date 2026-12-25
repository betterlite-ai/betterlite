use betterlite_auth::identity_store::error::IdentityStoreError;
use betterlite_db::migration_ledger::lock::LockError;

// One reason the composition stays unbuilt; the slot logs it once and answers as a proxy without a database.
#[derive(Debug, thiserror::Error)]
pub(super) enum InstallError {
    #[error("no database URL resolved for the key reader")]
    NoDatabase,
    #[error("the key object cache could not be built")]
    Cache,
    #[error("the key invalidation writer could not be built")]
    Invalidation,
    #[error("the key source jitter could not be seeded: {0}")]
    Entropy(#[from] LockError),
    #[error("the identity store refused its ports: {0}")]
    Ports(#[from] IdentityStoreError),
}
