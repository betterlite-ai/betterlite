use std::future::{Future, ready};

use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::ports::OrgCache;
use betterlite_auth::auth_prefetch::rows::CachedProject;
use betterlite_db::key_user_writes::retry::{FailureEvent, FailureFuture, FailureSink};
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_server_base::key_fields::decode::DecodeError;
use betterlite_server_base::team_access::access::OrgRoles;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::access_group_sync::cache::AccessGroupCache;
use betterlite_server_management::key_block::error::KeyBlockError;
use betterlite_server_management::key_limit_policy::error::KeyLimitError;
use betterlite_server_management::key_management::error::{CaughtFailure, DetailValue};
use betterlite_server_management::key_policy_fields::columns::ColumnError;
use betterlite_server_management::key_policy_fields::rotation::RotationError;
use betterlite_server_management::key_policy_fields::unique_alias::AliasUniquenessError;
use betterlite_server_management::team_parent_limits::error::RejectionDetail;

type OrgRead = Result<Option<OrganizationTable>, AuthCacheError>;
type ProjectRead = Result<Option<CachedProject>, AuthCacheError>;
type OrgWrite = Result<(), AuthCacheError>;

pub(super) const fn failure(message: String) -> CaughtFailure {
    CaughtFailure::Failure {
        class: "Exception",
        message,
    }
}

// the 500 _get_and_validate_existing_key raises: an update has no row to read without a database
pub(super) fn no_database() -> CaughtFailure {
    failure(String::from("Database not connected"))
}

pub(super) fn org_failure(error: OrgLookupError) -> CaughtFailure {
    match error.http() {
        Some(status) => CaughtFailure::Http {
            status,
            detail: DetailValue::Text(error.to_string()),
        },
        None => failure(error.to_string()),
    }
}

pub(super) fn limit_failure(error: KeyLimitError) -> CaughtFailure {
    match &error {
        KeyLimitError::Rejected(rejection) => {
            let detail = match rejection.detail() {
                RejectionDetail::Text(text) => DetailValue::Text(text),
                RejectionDetail::Error { error } => DetailValue::Error(error),
            };
            CaughtFailure::Http {
                status: rejection.status(),
                detail,
            }
        }
        KeyLimitError::ModelLimits { .. }
        | KeyLimitError::Duration { .. }
        | KeyLimitError::Read(_)
        | KeyLimitError::MissingOrganization => failure(error.to_string()),
    }
}

pub(super) fn block_failure(error: &KeyBlockError) -> CaughtFailure {
    if let Some(proxy) = error.proxy_exception() {
        return CaughtFailure::Proxy(Box::new(proxy));
    }
    match error.http() {
        Some((status, true)) => CaughtFailure::Http {
            status,
            detail: DetailValue::Error(error.to_string()),
        },
        Some((status, false)) => CaughtFailure::Http {
            status,
            detail: DetailValue::Text(error.to_string()),
        },
        None => failure(error.to_string()),
    }
}

pub(super) fn rotation_failure(error: RotationError) -> CaughtFailure {
    match error {
        RotationError::AliasRequired(proxy) => CaughtFailure::Proxy(proxy),
        RotationError::Clock(inner) => failure(inner.to_string()),
    }
}

pub(super) fn alias_uniqueness_failure(error: AliasUniquenessError) -> CaughtFailure {
    match error {
        AliasUniquenessError::Duplicate(proxy) => CaughtFailure::Proxy(proxy),
        AliasUniquenessError::Database(inner) => failure(inner.to_string()),
    }
}

// the custom_key_policy closure builds its request through the two JSON text columns
pub(super) fn column_decode(error: ColumnError) -> DecodeError {
    match error {
        ColumnError::Decode(inner) => inner,
        ColumnError::Json(_column, source) => DecodeError::Document(source),
        ColumnError::Utf8(_column, source) => DecodeError::Document(serde_json::Error::io(
            std::io::Error::other(source.to_string()),
        )),
    }
}

// no user lookup is installed without a database, so no organization role can be proven and the roster decides
pub(super) struct NoOrgRoles;

#[async_trait]
impl OrgRoles for NoOrgRoles {
    #[cfg_attr(test, mutants::skip)]
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

// the org reads here run against the writer with no cache in front of them, as get_org_object does for key updates
pub(super) struct NoOrgCache;

#[async_trait]
impl OrgCache for NoOrgCache {
    #[cfg_attr(test, mutants::skip)]
    async fn read_org(&self, _key: &str, _local_only: bool) -> OrgRead {
        Ok(None)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn write_org(&self, _key: &str, _org: &OrganizationTable, _ttl: f64) -> OrgWrite {
        Ok(())
    }

    #[cfg_attr(test, mutants::skip)]
    async fn read_project(&self, _key: &str) -> ProjectRead {
        Ok(None)
    }

    #[cfg_attr(test, mutants::skip)]
    async fn write_project(&self, _key: &str, _project: &CachedProject, _ttl: f64) -> OrgWrite {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0
    }
}

// the access-group rows the sync moves are evicted only when the live invalidation is installed
pub(super) struct NoGroupsCache;

pub(super) static NO_GROUPS_CACHE: NoGroupsCache = NoGroupsCache;

impl AccessGroupCache for NoGroupsCache {
    fn delete_access_group(
        &self,
        _access_group_id: &str,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        ready(Ok(()))
    }
}

// the write retry's failure_handler: a failed key write is logged and never retried past its budget
pub(super) struct LoggedFailure;

impl FailureSink for LoggedFailure {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(
            call_type = event.call_type.as_str(),
            traceback = %event.traceback,
            duration = ?event.duration,
            "LiteLLM Prisma Client Exception: {}",
            event.error
        );
        Box::pin(async {})
    }
}
