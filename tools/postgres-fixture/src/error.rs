use std::io;
use std::time::Duration;

use rustls::pki_types::pem::Error as PemError;
use tokio::task::JoinError;
use tokio::time::error::Elapsed;

use thiserror::Error;

use crate::credentials::SeedError;
use crate::daily_usage::DailyUsageError;
use crate::dashboard::DashboardFixtureError;
use crate::dashboard_governance::DashboardGovernanceError;
use crate::discovery_skills::DiscoveryError;
use crate::finops::FinOpsFixtureError;
use crate::pinned_schema::PinnedSchemaError;
use crate::scim::ScimFixtureError;
use crate::search_tools::SearchSeedError;

#[derive(Debug, Error)]
pub enum FixtureError {
    #[error("fixture provisioning task has already completed")]
    TaskCompleted,
    #[error("POSTGRES_TEST_URL is set but empty")]
    EmptyConfiguredUrl,
    #[error(
        "POSTGRES_TEST_URL is not set; CI sets it, and cargo nextest starts a local server for it through .config/nextest.toml"
    )]
    MissingConfiguredUrl,
    #[error("POSTGRES_TEST_URL is not a PostgreSQL URL: {source}")]
    InvalidConfiguredUrl {
        #[source]
        source: tokio_postgres::Error,
    },
    #[error("configured PostgreSQL URL is invalid: {source}")]
    InvalidUrl {
        #[source]
        source: url::ParseError,
    },
    #[error("configured PostgreSQL URL has unknown sslmode {value}")]
    UnknownTlsMode { value: String },
    #[error("configured PostgreSQL URL explicitly requests unsupported sslmode=prefer")]
    ExplicitPreferTls,
    #[error("fixture field jwt_mappings is not supported")]
    UnsupportedJwtMappings,
    #[error("configured PostgreSQL server is unreachable: {0}")]
    Connect(#[source] tokio_postgres::Error),
    #[error("fixture database operation failed: {0}")]
    Database(#[source] tokio_postgres::Error),
    #[error("fixture connection driver failed: {0}")]
    Driver(#[source] tokio_postgres::Error),
    #[error("fixture TLS certificate PEM failed: {0}")]
    TlsPem(#[source] PemError),
    #[error("fixture TLS certificate was rejected: {0}")]
    TlsCertificate(#[source] rustls::Error),
    #[error("fixture native TLS certificate store failed: {0}")]
    TlsNative(#[source] rustls_native_certs::Error),
    #[error("fixture TLS has no trusted root certificates")]
    TlsNoRoots,
    #[error("fixture {operation} timed out after {duration:?}")]
    Timeout {
        operation: &'static str,
        duration: Duration,
        #[source]
        source: Elapsed,
    },
    #[error("fixture runtime failed: {0}")]
    Runtime(#[source] io::Error),
    #[error("duplicate {kind} identity at row {index}")]
    DuplicateIdentity { kind: &'static str, index: usize },
    #[error("{relation} references missing {kind} {identity}")]
    MissingReference {
        relation: &'static str,
        kind: &'static str,
        identity: String,
    },
    #[error("fixture connection driver task failed: {0}")]
    DriverJoin(#[source] JoinError),
    #[error("fixture setup failed and cleanup failed: {setup}; {cleanup}")]
    SetupCleanup {
        #[source]
        setup: Box<Self>,
        cleanup: Box<Self>,
    },
    #[error("multiple fixture cleanups failed: {first}; {second}")]
    MultipleCleanup {
        #[source]
        first: Box<Self>,
        second: Box<Self>,
    },
    #[error("fixture metadata is not serializable: {source}")]
    MetadataNotSerializable {
        #[source]
        source: serde_json::Error,
    },
    #[error("fixture config override value is not serializable: {source}")]
    ConfigOverrideNotSerializable {
        #[source]
        source: serde_json::Error,
    },
    #[error("user {user_id} has conflicting roles")]
    ConflictingUserRole { user_id: String },
    #[error("pinned schema failed: {0}")]
    PinnedSchema(#[from] PinnedSchemaError),
    #[error("daily usage fixture seed failed: {0}")]
    DailyUsage(#[from] DailyUsageError),
    #[error("finops fixture seed failed: {0}")]
    FinOps(#[from] FinOpsFixtureError),
    #[error("scim fixture seed failed: {0}")]
    Scim(#[from] ScimFixtureError),
    #[error("discovery skills fixture seed failed: {0}")]
    DiscoverySkills(#[from] DiscoveryError),
    #[error("search tools fixture seed failed: {0}")]
    SearchTools(#[from] SearchSeedError),
    #[error("credential fixture seed failed: {0}")]
    Credentials(#[from] SeedError),
    #[error("dashboard fixture seed failed: {0}")]
    Dashboard(#[from] DashboardFixtureError),
    #[error("dashboard governance fixture seed failed: {0}")]
    DashboardGovernance(#[from] DashboardGovernanceError),
}
